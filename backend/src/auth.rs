//! Authentication and authorization for a single-tenant instance.
//!
//! - **Sign-in:** futureauth verifies an email with a one-time code or magic link. Its own
//!   session is revoked at once; the admission policy ([`admit`]) then decides whether the
//!   email may enter and with which role, and starkbot issues its own browser session
//!   (`starkbot_session` cookie, double-submit CSRF token plus Origin check).
//! - **Principal:** every request resolves to a [`Principal`]: the user, their role and the
//!   pinned user `version`, and the credential (browser session or API key, with scope).
//!   [`Principal::write`] / [`Principal::read`] re-check that authority inside the
//!   transaction, so a revocation or downgrade committed earlier refuses the request.
//! - **Capabilities:** viewers read; members contribute and control (`control`); admins
//!   manage (`admin`). API key scopes (`read`, `control`, `admin`) are capped by role.
use crate::{
    AppState,
    db::{self, RowExt, Tx},
    ratelimit::ClientIp,
};
use axum::{
    Json, Router,
    extract::{FromRequestParts, Path, State},
    http::{HeaderMap, StatusCode, header, request::Parts},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Duration, Utc};
use rand::RngCore;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{Row, SqliteConnection};
use uuid::Uuid;

pub const SESSION_COOKIE: &str = "starkbot_session";
const SESSION_DAYS: i64 = 30;
pub const KEY_DAYS: i64 = 90;
const DEVICE_MINUTES: i64 = 10;

#[derive(Debug)]
pub struct ApiError(pub StatusCode, pub &'static str, pub String, Option<Value>);
pub type ApiResult<T> = Result<T, ApiError>;
impl ApiError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self(status, code, message.into(), None)
    }
    pub fn bad(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "invalid_request", message)
    }
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::new(StatusCode::SERVICE_UNAVAILABLE, "dependency_unavailable", message)
    }
    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, "conflict", message)
    }
    /// 409 `precondition_failed`: the request is valid but the instance is not set up for
    /// it yet (for example no live provider or Buildr connection).
    pub fn precondition(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, "precondition_failed", message)
    }
    /// 429 `rate_limited` with `Retry-After: seconds` (and `retry_after` in the body).
    pub fn rate_limited(seconds: u64) -> Self {
        Self(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
            format!("too many requests; retry in {seconds} seconds"),
            Some(json!({"retry_after":seconds})),
        )
    }
    pub fn conflict_data(message: impl Into<String>, current: Value, draft: Value) -> Self {
        Self(
            StatusCode::CONFLICT,
            "conflict",
            message.into(),
            Some(json!({"current":current,"draft":draft})),
        )
    }
    pub fn not_found() -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", "resource not found")
    }
    pub fn forbidden() -> Self {
        Self::new(StatusCode::FORBIDDEN, "forbidden", "insufficient authority")
    }
    /// 403 `csrf_mismatch`: a browser write whose `X-CSRF-Token` is missing or belongs to
    /// another session (the cookie was replaced in another tab). The client refetches the
    /// token and retries once; `forbidden` stays reserved for real authority refusals.
    pub fn csrf_mismatch() -> Self {
        Self::new(StatusCode::FORBIDDEN, "csrf_mismatch", "the CSRF token does not match this browser session")
    }
    pub fn unauthorized() -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "unauthorized", "valid authentication required")
    }
    pub fn body(&self) -> Value {
        let mut error = json!({"code":self.1,"message":self.2});
        if let Some(extra) = self.3.as_ref().and_then(Value::as_object) {
            for (k, v) in extra {
                error[k] = v.clone();
            }
        }
        json!({"error":error})
    }
}
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let retry_after = (self.0 == StatusCode::TOO_MANY_REQUESTS)
            .then(|| self.3.as_ref().and_then(|extra| extra["retry_after"].as_u64()))
            .flatten();
        let mut response = (self.0, Json(self.body())).into_response();
        if let Some(seconds) = retry_after {
            response.headers_mut().insert(header::RETRY_AFTER, header::HeaderValue::from(seconds));
        }
        response
    }
}
impl From<sqlx::Error> for ApiError {
    fn from(error: sqlx::Error) -> Self {
        if let sqlx::Error::Database(db) = &error {
            if db.is_unique_violation() {
                return Self::conflict("resource already exists");
            }
            if db.is_foreign_key_violation() {
                return Self::bad("invalid resource reference");
            }
            if db.is_check_violation() {
                return Self::bad("invalid value");
            }
        }
        tracing::warn!(error=%error,"database operation failed");
        Self::unavailable("database operation unavailable")
    }
}
impl From<serde_json::Error> for ApiError {
    fn from(_: serde_json::Error) -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "stored_data_invalid",
            "stored data could not be decoded",
        )
    }
}

pub fn key_hash(key: &str) -> String {
    hex::encode(Sha256::digest(key.as_bytes()))
}
pub fn csrf_token(token: &str) -> String {
    key_hash(&format!("csrf:{token}"))
}
pub fn random_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}
/// A new API key secret (`sbe_…`), shown once.
pub fn new_key() -> String {
    format!("sbe_{}", random_token())
}
pub fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .find_map(|v| {
            v.trim()
                .split_once('=')
                .filter(|(k, _)| *k == name)
                .map(|(_, v)| v.to_owned())
        })
}
fn session_cookie(state: &AppState, value: &str, seconds: i64) -> ApiResult<header::HeaderValue> {
    format!(
        "{SESSION_COOKIE}={value}; Path=/; HttpOnly; SameSite=Lax; Max-Age={seconds}{}",
        if state.config.secure_cookies { "; Secure" } else { "" }
    )
    .parse()
    .map_err(|_| ApiError::unavailable("cookie configuration invalid"))
}
pub async fn private_response(mut response: Response) -> Response {
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, header::HeaderValue::from_static("no-store"));
    headers.insert(header::PRAGMA, header::HeaderValue::from_static("no-cache"));
    headers.insert(header::REFERRER_POLICY, header::HeaderValue::from_static("no-referrer"));
    response
}
/// The configured external origin; requests needing it fail with 503 until it is set.
pub fn public_url(state: &AppState) -> ApiResult<&str> {
    state
        .config
        .public_url
        .as_deref()
        .ok_or_else(|| ApiError::unavailable("PUBLIC_URL is not configured"))
}
/// A browser `Origin` header, when present, must be exactly the configured origin.
fn check_origin(state: &AppState, headers: &HeaderMap) -> ApiResult<()> {
    if let Some(origin) = headers.get(header::ORIGIN)
        && origin.to_str().ok() != Some(public_url(state)?)
    {
        return Err(ApiError::forbidden());
    }
    Ok(())
}
/// Trimmed, lowercased email with one `@`, a non-empty local part and a dotted domain.
pub fn normalize_email(input: &str) -> Option<String> {
    let email = input.trim().to_lowercase();
    let (local, domain) = email.split_once('@')?;
    let valid = (3..=320).contains(&email.len())
        && !local.is_empty()
        && !domain.contains('@')
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && !email.chars().any(|c| c.is_whitespace() || c.is_control());
    valid.then_some(email)
}
pub fn check_role(role: &str) -> ApiResult<()> {
    if matches!(role, "admin" | "member" | "viewer") {
        Ok(())
    } else {
        Err(ApiError::bad("role must be admin, member or viewer"))
    }
}
/// A key scope is valid for a role when the role could act with it: `admin` needs an
/// admin, `control` a member or admin, `read` anyone.
pub fn check_key_scope(role: &str, scope: &str) -> ApiResult<()> {
    if !matches!(scope, "read" | "control" | "admin") {
        return Err(ApiError::bad("scope must be read, control or admin"));
    }
    if !matches!(role, "admin" | "member" | "viewer")
        || scope == "admin" && role != "admin"
        || scope == "control" && !matches!(role, "admin" | "member")
    {
        return Err(ApiError::forbidden());
    }
    Ok(())
}

/// The authority behind one request, or pinned on a run, steering message or approval.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Principal {
    pub user_id: Uuid,
    /// The user's `version` when the credential was resolved.
    pub user_version: i64,
    pub role: String,
    pub credential_id: Uuid,
    /// `session` (browser) or `api_key`.
    pub credential_kind: String,
    /// `admin` for browser sessions (the role decides); the key's scope for API keys.
    pub scope: String,
}
impl Principal {
    /// Contribute and control: members and admins with a control or admin credential.
    pub fn control(&self) -> ApiResult<()> {
        if matches!(self.role.as_str(), "admin" | "member")
            && matches!(self.scope.as_str(), "control" | "admin")
        {
            Ok(())
        } else {
            Err(ApiError::forbidden())
        }
    }
    /// Manage the instance: admins with an admin credential.
    pub fn admin(&self) -> ApiResult<()> {
        if self.role == "admin" && self.scope == "admin" {
            Ok(())
        } else {
            Err(ApiError::forbidden())
        }
    }
    /// Browser-only actions (minting credentials, managing the team).
    pub fn browser(&self) -> ApiResult<()> {
        if self.credential_kind == "session" {
            Ok(())
        } else {
            Err(ApiError::forbidden())
        }
    }
    /// The current authority of a credential, or `None` when it is revoked, expired, its
    /// user disabled, or (for keys) the user's version moved on.
    pub async fn resolve(
        connection: &mut SqliteConnection,
        credential_id: Uuid,
        credential_kind: &str,
    ) -> sqlx::Result<Option<Self>> {
        let row = sqlx::query(
            "SELECT u.id AS user_id,u.version,u.role,'admin' AS scope FROM auth_sessions s JOIN users u ON u.id=s.user_id
              WHERE $2='session' AND s.id=$1 AND s.revoked_at IS NULL AND s.expires_at>$3 AND u.disabled_at IS NULL
             UNION ALL
             SELECT u.id,u.version,u.role,k.scope FROM api_keys k JOIN users u ON u.id=k.user_id
              WHERE $2='api_key' AND k.id=$1 AND k.revoked_at IS NULL AND k.expires_at>$3
              AND k.user_version=u.version AND u.disabled_at IS NULL",
        )
        .bind(db::id(credential_id))
        .bind(credential_kind)
        .bind(db::ts(db::now()))
        .fetch_optional(&mut *connection)
        .await?;
        row.map(|row| {
            Ok(Self {
                user_id: row.uuid("user_id")?,
                user_version: row.try_get("version")?,
                role: row.try_get("role")?,
                credential_id,
                credential_kind: credential_kind.into(),
                scope: row.try_get("scope")?,
            })
        })
        .transpose()
    }
    /// Re-checks this pinned authority on `connection`: same user, version, role and scope.
    pub async fn verify(&self, connection: &mut SqliteConnection) -> ApiResult<()> {
        match Self::resolve(connection, self.credential_id, &self.credential_kind).await? {
            Some(current) if current == *self => Ok(()),
            Some(_) => Err(ApiError::forbidden()),
            None => Err(ApiError::unauthorized()),
        }
    }
    /// The current authority of this credential (for long-lived streams).
    pub async fn refresh(&self, state: &AppState) -> ApiResult<Self> {
        let mut connection = state.db.reader.acquire().await?;
        Self::resolve(&mut connection, self.credential_id, &self.credential_kind)
            .await?
            .ok_or_else(ApiError::unauthorized)
    }
    /// A write transaction (`BEGIN IMMEDIATE`) in which this authority still holds.
    pub async fn write(&self, state: &AppState) -> ApiResult<Tx> {
        let mut tx = state.db.write().await?;
        self.verify(&mut tx).await?;
        Ok(tx)
    }
    /// A read snapshot in which this authority still holds.
    pub async fn read(&self, state: &AppState) -> ApiResult<Tx> {
        let mut tx = state.db.read().await?;
        self.verify(&mut tx).await?;
        Ok(tx)
    }
}
impl FromRequestParts<AppState> for Principal {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> ApiResult<Self> {
        let (token, kind) = if let Some(header) = parts.headers.get(header::AUTHORIZATION) {
            let token = header
                .to_str()
                .ok()
                .and_then(|v| v.strip_prefix("Bearer "))
                .filter(|v| v.starts_with("sbe_") && v.len() <= 256)
                .ok_or_else(ApiError::unauthorized)?;
            (token.to_owned(), "api_key")
        } else {
            let token = cookie(&parts.headers, SESSION_COOKIE)
                .filter(|v| !v.is_empty() && v.len() <= 256)
                .ok_or_else(ApiError::unauthorized)?;
            (token, "session")
        };
        let unsafe_method = !matches!(parts.method.as_str(), "GET" | "HEAD" | "OPTIONS");
        if kind == "session" && unsafe_method {
            let supplied = parts
                .headers
                .get("x-csrf-token")
                .and_then(|v| v.to_str().ok())
                .ok_or_else(ApiError::csrf_mismatch)?;
            if key_hash(supplied) != key_hash(&csrf_token(&token)) {
                return Err(ApiError::csrf_mismatch());
            }
            check_origin(state, &parts.headers)?;
        }
        let mut connection = state.db.reader.acquire().await?;
        let found = if kind == "session" {
            sqlx::query("SELECT id,csrf_hash FROM auth_sessions WHERE token_hash=$1")
        } else {
            sqlx::query("SELECT id,'' AS csrf_hash FROM api_keys WHERE key_hash=$1")
        }
        .bind(key_hash(&token))
        .fetch_optional(&mut *connection)
        .await?
        .ok_or_else(ApiError::unauthorized)?;
        if kind == "session" && unsafe_method {
            let supplied = parts.headers.get("x-csrf-token").and_then(|v| v.to_str().ok()).unwrap_or("");
            if found.try_get::<String, _>("csrf_hash")? != key_hash(supplied) {
                return Err(ApiError::csrf_mismatch());
            }
        }
        Principal::resolve(&mut connection, found.uuid("id")?, kind)
            .await?
            .ok_or_else(ApiError::unauthorized)
    }
}

// ── admission ────────────────────────────────────────────────────────────────

/// A user admitted by [`admit`], with a fresh browser session.
#[derive(Debug)]
pub struct Admitted {
    pub user_id: Uuid,
    pub email: String,
    pub display_name: String,
    pub role: String,
    pub session_token: String,
}
fn not_admitted(message: &str) -> ApiError {
    ApiError::new(StatusCode::FORBIDDEN, "not_admitted", message)
}
const NOT_INVITED: &str = "This email address is not invited to this starkbot instance. Ask an administrator for an invitation, then sign in again.";
const DISABLED: &str = "This account is disabled. Ask an administrator for a new invitation.";

/// `email` lowercased with any `+tag` removed from its local part, so `Bob+x@example.com`
/// and `bob@example.com` name the same mailbox for admission.
fn canonical_email(email: &str) -> String {
    let email = email.to_lowercase();
    match email.rsplit_once('@') {
        Some((local, domain)) => format!("{}@{domain}", local.split('+').next().unwrap_or(local)),
        None => email,
    }
}

/// The admission policy, applied after futureauth verified `email`:
/// 1. an email in `ADMIN_EMAILS` is an admin (restored to an enabled admin if it was not);
/// 2. an existing enabled user keeps their role;
/// 3. a valid unexpired invitation for the email (single use) grants its role, and
///    re-enables a disabled user;
/// 4. a new user whose domain is in `ALLOWED_EMAIL_DOMAINS` joins as a member, unless
///    the canonical address (lowercase, `+tag` removed) is a disabled user's;
/// 5. anyone else is refused (403 `not_admitted`).
///
/// Every admission settles the email's outstanding invitations (the used one accepted,
/// the rest revoked), so an old invitation cannot later restore access an admin removed.
pub async fn admit(state: &AppState, futureauth_user_id: &str, email: &str) -> ApiResult<Admitted> {
    let email = normalize_email(email).ok_or_else(|| ApiError::bad("a valid email address is required"))?;
    let listed_admin = state.config.admin_emails.contains(&email);
    let domain = email.rsplit_once('@').map(|(_, d)| d).unwrap_or_default();
    let allowed_domain = state.config.allowed_email_domains.iter().any(|d| d == domain);
    let now = db::now();
    let stamp = db::ts(now);
    let mut tx = state.db.write().await?;
    let existing = sqlx::query("SELECT id,role,display_name,disabled_at FROM users WHERE email=$1")
        .bind(&email)
        .fetch_optional(&mut *tx)
        .await?;
    let invitation = sqlx::query(
        "SELECT id,role FROM invitations WHERE email=$1 AND accepted_at IS NULL AND revoked_at IS NULL AND expires_at>$2",
    )
    .bind(&email)
    .bind(&stamp)
    .fetch_optional(&mut *tx)
    .await?;
    let invited_role: Option<String> = invitation.as_ref().map(|r| r.try_get("role")).transpose()?;
    let mut used_invitation = None;
    let (user_id, role, display_name) = match existing {
        Some(user) => {
            let id = user.uuid("id")?;
            let current: String = user.try_get("role")?;
            let disabled = user.opt_time("disabled_at")?.is_some();
            let role = if listed_admin {
                "admin".to_owned()
            } else if !disabled {
                current.clone()
            } else if let Some(role) = &invited_role {
                used_invitation = invitation.as_ref().map(|r| r.uuid("id")).transpose()?;
                role.clone()
            } else {
                return Err(not_admitted(DISABLED));
            };
            if disabled || role != current {
                change_authority(&mut tx, id, Some(&role), Some(false), &stamp).await?;
            }
            sqlx::query("UPDATE users SET futureauth_user_id=$2 WHERE id=$1 AND futureauth_user_id<>$2")
                .bind(db::id(id))
                .bind(futureauth_user_id)
                .execute(&mut *tx)
                .await?;
            (id, role, user.try_get::<String, _>("display_name")?)
        }
        None => {
            let role = if listed_admin {
                "admin".to_owned()
            } else if let Some(role) = &invited_role {
                used_invitation = invitation.as_ref().map(|r| r.uuid("id")).transpose()?;
                role.clone()
            } else if allowed_domain {
                // A disabled user cannot rejoin under an alias of their address: compare
                // canonical forms (lowercase, `+tag` stripped from the local part).
                let canonical = canonical_email(&email);
                let disabled: Vec<String> = sqlx::query_scalar("SELECT email FROM users WHERE disabled_at IS NOT NULL AND email LIKE $1")
                    .bind(format!("%@{domain}"))
                    .fetch_all(&mut *tx)
                    .await?;
                if disabled.iter().any(|other| canonical_email(other) == canonical) {
                    return Err(not_admitted(DISABLED));
                }
                "member".to_owned()
            } else {
                return Err(not_admitted(NOT_INVITED));
            };
            let id = Uuid::new_v4();
            let display_name = email.split('@').next().unwrap_or(&email).chars().take(200).collect::<String>();
            sqlx::query("INSERT INTO users(id,futureauth_user_id,email,display_name,role,created_at) VALUES($1,$2,$3,$4,$5,$6)")
                .bind(db::id(id))
                .bind(futureauth_user_id)
                .bind(&email)
                .bind(&display_name)
                .bind(&role)
                .bind(&stamp)
                .execute(&mut *tx)
                .await?;
            crate::outbox::emit(&mut tx, "instance", db::INSTANCE, "membership.joined", json!({"user_id":id,"role":role}))
                .await
                .map_err(|_| ApiError::unavailable("activity could not be persisted"))?;
            (id, role, display_name)
        }
    };
    if let Some(invitation) = used_invitation {
        sqlx::query("UPDATE invitations SET accepted_at=$2,accepted_by=$3 WHERE id=$1")
            .bind(db::id(invitation))
            .bind(&stamp)
            .bind(db::id(user_id))
            .execute(&mut *tx)
            .await?;
    }
    sqlx::query("UPDATE invitations SET revoked_at=$2 WHERE email=$1 AND accepted_at IS NULL AND revoked_at IS NULL")
        .bind(&email)
        .bind(&stamp)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE users SET last_sign_in_at=$2 WHERE id=$1")
        .bind(db::id(user_id))
        .bind(&stamp)
        .execute(&mut *tx)
        .await?;
    let session_token = random_token();
    sqlx::query("INSERT INTO auth_sessions(id,user_id,token_hash,csrf_hash,expires_at,created_at) VALUES($1,$2,$3,$4,$5,$6)")
        .bind(db::id(Uuid::new_v4()))
        .bind(db::id(user_id))
        .bind(key_hash(&session_token))
        .bind(key_hash(&csrf_token(&session_token)))
        .bind(db::ts(now + Duration::days(SESSION_DAYS)))
        .bind(&stamp)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Admitted { user_id, email, display_name, role, session_token })
}

/// Changes a user's role and/or enabled state: bumps `version` (invalidating every
/// credential and run pinned to the old one) and revokes the user's API keys; disabling
/// also revokes their browser sessions.
pub async fn change_authority(
    tx: &mut SqliteConnection,
    user_id: Uuid,
    role: Option<&str>,
    disabled: Option<bool>,
    stamp: &str,
) -> ApiResult<i64> {
    let version: i64 = sqlx::query_scalar(
        "UPDATE users SET role=COALESCE($2,role),
          disabled_at=CASE WHEN $3 IS NULL THEN disabled_at WHEN $3 THEN COALESCE(disabled_at,$4) ELSE NULL END,
          version=version+1 WHERE id=$1 RETURNING version",
    )
    .bind(db::id(user_id))
    .bind(role)
    .bind(disabled)
    .bind(stamp)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(ApiError::not_found)?;
    sqlx::query("UPDATE api_keys SET revoked_at=$2 WHERE user_id=$1 AND revoked_at IS NULL")
        .bind(db::id(user_id))
        .bind(stamp)
        .execute(&mut *tx)
        .await?;
    if disabled == Some(true) {
        sqlx::query("UPDATE auth_sessions SET revoked_at=$2 WHERE user_id=$1 AND revoked_at IS NULL")
            .bind(db::id(user_id))
            .bind(stamp)
            .execute(&mut *tx)
            .await?;
    }
    Ok(version)
}

// ── routes ───────────────────────────────────────────────────────────────────

/// Sign-in, session, and device-login routes (all under `/api/v3`).
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/v3/auth/code", post(send_code))
        .route("/api/v3/auth/code/verify", post(verify_code))
        .route("/api/v3/auth/magic-link", post(send_magic_link))
        .route("/api/v3/auth/magic-link/verify", post(verify_magic_link))
        .route("/api/v3/auth/magic-link/preview", post(preview_magic_link))
        .route("/api/v3/auth/session", get(session))
        .route("/api/v3/auth/sign-out", post(sign_out))
        .route("/api/v3/auth/csrf", get(csrf))
        .route("/api/v3/auth/sessions", get(sessions))
        .route("/api/v3/auth/sessions/{id}", delete(revoke_session))
        .route("/api/v3/auth/sessions/revoke-all", post(revoke_all_sessions))
        .route("/api/v3/me", get(me))
        .route("/api/v3/device/start", post(device_start))
        .route("/api/v3/device/poll", post(device_poll))
        .route("/api/v3/device/approve", post(device_approve))
        .layer(axum::middleware::map_response(private_response))
}

#[derive(utoipa::OpenApi)]
#[openapi(
    paths(
        send_code,
        verify_code,
        send_magic_link,
        verify_magic_link,
        preview_magic_link,
        session,
        sign_out,
        csrf,
        sessions,
        revoke_session,
        revoke_all_sessions,
        me,
        device_start,
        device_poll,
        device_approve
    ),
    components(schemas(EmailInput, VerifyCode, VerifyMagicLink, DevicePoll, DeviceApprove))
)]
pub struct AuthDoc;

fn configured_futureauth(state: &AppState) -> ApiResult<()> {
    if state.config.futureauth_secret_key.is_none() {
        return Err(ApiError::unavailable("FUTUREAUTH_SECRET_KEY is not configured"));
    }
    public_url(state)?;
    Ok(())
}
fn client_hints(headers: &HeaderMap) -> (Option<String>, Option<String>) {
    let ip = headers
        .get("x-forwarded-for")
        .or_else(|| headers.get("x-real-ip"))
        .and_then(|v| v.to_str().ok())
        .map(|s| s.split(',').next().unwrap_or(s).trim().chars().take(64).collect());
    let agent = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.chars().take(512).collect());
    (ip, agent)
}

#[derive(Deserialize, utoipa::ToSchema)]
struct EmailInput {
    email: String,
}
/// Rate limits one sign-in send (code or link) to `email` from `ip`. Checked first: 200 per
/// hour overall and 20 per hour per client IP; then per canonical email (`Bob+x@` and
/// `bob@` share) one per 30 s and ten per hour, and per (canonical email, IP) five per
/// hour, so one sender alone cannot use up an address's hourly quota. The 30 s bucket also
/// bounds how often a resend can replace a still-valid code. Residual risk: senders on
/// several IPs can still use up an address's quota or the global one (docs/security.md).
fn limit_sign_in(state: &AppState, ip: &str, email: &str) -> ApiResult<()> {
    use crate::ratelimit::{EMAIL_BURST, EMAIL_HOURLY, EMAIL_IP_HOURLY, SIGN_IN_GLOBAL, SIGN_IN_IP};
    let email = canonical_email(email);
    state.limits.check(&[
        ("sign-in:global".to_owned(), SIGN_IN_GLOBAL),
        (format!("sign-in:ip:{ip}"), SIGN_IN_IP),
        (format!("sign-in:email-burst:{email}"), EMAIL_BURST),
        (format!("sign-in:email-hour:{email}"), EMAIL_HOURLY),
        (format!("sign-in:email-ip:{ip}:{email}"), EMAIL_IP_HOURLY),
    ])
}
/// Refuses replacing a valid browser session of a different user unless `replace` is
/// true: 409 `session_exists` naming the current and the new email. `email` is the
/// address being verified, or `None` when it is unknown (then nothing is refused here).
async fn guard_session_swap(state: &AppState, headers: &HeaderMap, email: Option<&str>, replace: bool) -> ApiResult<()> {
    let (Some(email), false) = (email, replace) else {
        return Ok(());
    };
    let current = current_session_email(state, headers).await?;
    let email = normalize_email(email).unwrap_or_else(|| email.to_owned());
    match current {
        Some(current) if current != email => Err(ApiError(
            StatusCode::CONFLICT,
            "session_exists",
            format!("this browser is signed in as {current}; confirm to sign in as {email} instead"),
            Some(json!({"current_email":current,"email":email})),
        )),
        _ => Ok(()),
    }
}
/// The email of this browser's valid session, if any.
async fn current_session_email(state: &AppState, headers: &HeaderMap) -> ApiResult<Option<String>> {
    let Some(token) = cookie(headers, SESSION_COOKIE) else {
        return Ok(None);
    };
    Ok(sqlx::query_scalar(
        "SELECT u.email FROM auth_sessions s JOIN users u ON u.id=s.user_id
          WHERE s.token_hash=$1 AND s.revoked_at IS NULL AND s.expires_at>$2 AND u.disabled_at IS NULL",
    )
    .bind(key_hash(&token))
    .bind(db::ts(db::now()))
    .fetch_optional(&state.db.reader)
    .await?)
}
/// The address of an unexpired sign-in link, read without consuming it.
async fn link_email(state: &AppState, token: &str) -> ApiResult<Option<String>> {
    if token.is_empty() || token.len() > 256 {
        return Ok(None);
    }
    Ok(sqlx::query_scalar("SELECT identifier FROM verification WHERE code_hash=$1 AND kind='magic_link' AND julianday(expires_at)>julianday($2)")
        .bind(futureauth::hashing::hash_secret(token))
        .bind(chrono::Utc::now())
        .fetch_optional(&state.db.reader)
        .await?)
}
#[derive(Deserialize, utoipa::ToSchema)]
struct PreviewMagicLink {
    token: String,
}
/// The address a sign-in link signs in as, and this browser's current session email, so
/// the page can ask before switching accounts. Does not use the link up.
#[utoipa::path(
    post, path="/api/v3/auth/magic-link/preview", request_body=PreviewMagicLink,
    responses(
        (status=200,description="{email, current_email (null when not signed in)}",body=Value),
        (status=400,description="Invalid or expired sign-in link"),
        (status=403,description="Origin does not match PUBLIC_URL")
    ),
    tag="Auth"
)]
async fn preview_magic_link(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(input): Json<PreviewMagicLink>,
) -> ApiResult<Json<Value>> {
    check_origin(&state, &headers)?;
    let email = link_email(&state, &input.token).await?.ok_or_else(|| ApiError::bad("invalid or expired sign-in link"))?;
    let current = current_session_email(&state, &headers).await?;
    Ok(Json(json!({"email":email,"current_email":current})))
}
/// Sends a one-time sign-in code to the email. Every syntactically valid address gets a
/// code; admission is decided after verification.
#[utoipa::path(
    post, path="/api/v3/auth/code", request_body=EmailInput,
    responses(
        (status=200,description="{\"sent\":true}",body=Value),
        (status=400,description="A valid email address is required"),
        (status=403,description="Origin does not match PUBLIC_URL"),
        (status=503,description="Sign-in not configured or delivery failed")
    ),
    tag="Auth"
)]
async fn send_code(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    headers: HeaderMap,
    Json(input): Json<EmailInput>,
) -> ApiResult<Json<Value>> {
    configured_futureauth(&state)?;
    check_origin(&state, &headers)?;
    let email = normalize_email(&input.email).ok_or_else(|| ApiError::bad("a valid email address is required"))?;
    limit_sign_in(&state, &ip, &email)?;
    state
        .futureauth
        .send_otp(futureauth::OtpChannel::Email, &email)
        .await
        .map_err(|error| {
            tracing::warn!(error=%error,"sign-in code delivery failed");
            ApiError::unavailable("the sign-in code could not be sent")
        })?;
    Ok(Json(json!({"sent":true})))
}
#[derive(Deserialize, utoipa::ToSchema)]
struct VerifyCode {
    email: String,
    code: String,
    /// Replace this browser's session of a different user (otherwise 409 `session_exists`).
    #[serde(default)]
    replace_session: bool,
}
/// Verifies a sign-in code, applies the admission policy and sets the `starkbot_session` cookie.
#[utoipa::path(
    post, path="/api/v3/auth/code/verify", request_body=VerifyCode,
    responses(
        (status=200,description="{user: {id, email, display_name, role}, csrf_token}; sets the session cookie",body=Value),
        (status=400,description="Invalid or expired code"),
        (status=403,description="Not admitted, or Origin does not match PUBLIC_URL"),
        (status=409,description="session_exists: the browser is signed in as a different user; retry with replace_session"),
        (status=429,description="Too many failed attempts"),
        (status=503,description="Sign-in verification unavailable")
    ),
    tag="Auth"
)]
async fn verify_code(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(input): Json<VerifyCode>,
) -> ApiResult<Response> {
    configured_futureauth(&state)?;
    check_origin(&state, &headers)?;
    let email = normalize_email(&input.email).ok_or_else(|| ApiError::bad("a valid email address is required"))?;
    if input.code.len() > 64 {
        return Err(ApiError::bad("invalid or expired code"));
    }
    guard_session_swap(&state, &headers, Some(&email), input.replace_session).await?;
    let (ip, agent) = client_hints(&headers);
    let verified = state
        .futureauth
        .verify_otp(&email, input.code.trim(), ip.as_deref(), agent.as_deref())
        .await;
    signed_in(&state, verified).await
}
/// Sends a sign-in link to the email.
#[utoipa::path(
    post, path="/api/v3/auth/magic-link", request_body=EmailInput,
    responses(
        (status=200,description="{\"sent\":true}",body=Value),
        (status=400,description="A valid email address is required"),
        (status=403,description="Origin does not match PUBLIC_URL"),
        (status=429,description="rate_limited, with Retry-After"),
        (status=503,description="Sign-in not configured or delivery failed")
    ),
    tag="Auth"
)]
async fn send_magic_link(
    State(state): State<AppState>,
    ClientIp(ip): ClientIp,
    headers: HeaderMap,
    Json(input): Json<EmailInput>,
) -> ApiResult<Json<Value>> {
    configured_futureauth(&state)?;
    check_origin(&state, &headers)?;
    let email = normalize_email(&input.email).ok_or_else(|| ApiError::bad("a valid email address is required"))?;
    limit_sign_in(&state, &ip, &email)?;
    state.futureauth.send_magic_link(&email).await.map_err(|error| {
        tracing::warn!(error=%error,"magic link delivery failed");
        ApiError::unavailable("the sign-in link could not be sent")
    })?;
    Ok(Json(json!({"sent":true})))
}
#[derive(Deserialize, utoipa::ToSchema)]
struct VerifyMagicLink {
    token: String,
    /// Replace this browser's session of a different user (otherwise 409 `session_exists`).
    #[serde(default)]
    replace_session: bool,
}
/// Verifies a sign-in link token, applies the admission policy and sets the session cookie.
#[utoipa::path(
    post, path="/api/v3/auth/magic-link/verify", request_body=VerifyMagicLink,
    responses(
        (status=200,description="{user: {id, email, display_name, role}, csrf_token}; sets the session cookie",body=Value),
        (status=400,description="Invalid or expired sign-in link"),
        (status=403,description="Not admitted, or Origin does not match PUBLIC_URL"),
        (status=409,description="session_exists: the browser is signed in as a different user; the link is not used up, retry with replace_session"),
        (status=503,description="Sign-in verification unavailable")
    ),
    tag="Auth"
)]
async fn verify_magic_link(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(input): Json<VerifyMagicLink>,
) -> ApiResult<Response> {
    configured_futureauth(&state)?;
    check_origin(&state, &headers)?;
    if input.token.is_empty() || input.token.len() > 256 {
        return Err(ApiError::bad("invalid or expired sign-in link"));
    }
    // The link's address, read without consuming it, so a refused swap leaves it usable.
    let link_email = link_email(&state, &input.token).await?;
    guard_session_swap(&state, &headers, link_email.as_deref(), input.replace_session).await?;
    let (ip, agent) = client_hints(&headers);
    let verified = state
        .futureauth
        .verify_magic_link(&input.token, ip.as_deref(), agent.as_deref())
        .await;
    signed_in(&state, verified).await
}
/// Finishes a futureauth verification: revokes the SDK's session (starkbot issues its
/// own), applies the admission policy and sets the browser session cookie.
async fn signed_in(
    state: &AppState,
    verified: futureauth::Result<(futureauth::User, futureauth::Session)>,
) -> ApiResult<Response> {
    let (user, session) = verified.map_err(|error| match error {
        futureauth::FutureAuthError::OtpMaxAttempts => ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_attempts",
            "too many failed attempts; request a new code",
        ),
        futureauth::FutureAuthError::InvalidOtp | futureauth::FutureAuthError::OtpExpired => {
            ApiError::bad("invalid or expired code")
        }
        futureauth::FutureAuthError::InvalidMagicLink | futureauth::FutureAuthError::MagicLinkExpired => {
            ApiError::bad("invalid or expired sign-in link")
        }
        other => {
            tracing::warn!(error=%other,"sign-in verification failed");
            ApiError::unavailable("sign-in verification unavailable")
        }
    })?;
    state.futureauth.revoke_session(&session.token).await.map_err(|error| {
        tracing::warn!(error=%error,"futureauth session revocation failed");
        ApiError::unavailable("sign-in verification unavailable")
    })?;
    let email = user.email.as_deref().ok_or_else(|| ApiError::bad("an email sign-in is required"))?;
    let admitted = admit(state, &user.id, email).await?;
    let mut response = Json(json!({
        "user":{"id":admitted.user_id,"email":admitted.email,"display_name":admitted.display_name,"role":admitted.role},
        "csrf_token":csrf_token(&admitted.session_token),
    }))
    .into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        session_cookie(state, &admitted.session_token, SESSION_DAYS * 86_400)?,
    );
    Ok(response)
}

async fn user_view(connection: &mut SqliteConnection, principal: &Principal) -> ApiResult<Value> {
    let user = sqlx::query("SELECT id,email,display_name,role,created_at FROM users WHERE id=$1")
        .bind(db::id(principal.user_id))
        .fetch_one(&mut *connection)
        .await?;
    Ok(json!({
        "id":user.uuid("id")?,"email":user.try_get::<String,_>("email")?,
        "display_name":user.try_get::<String,_>("display_name")?,"role":user.try_get::<String,_>("role")?,
        "created_at":user.time("created_at")?,
    }))
}
/// The signed-in user, the credential in use and (browser sessions) the CSRF token.
#[utoipa::path(
    get, path="/api/v3/me",
    responses(
        (status=200,description="{user: {id, email, display_name, role, created_at}, credential: {kind, scope}, csrf_token}",body=Value),
        (status=401,description="Authentication required")
    ),
    security(("cookie"=[]),("bearer"=[])),
    tag="Auth"
)]
async fn me(State(state): State<AppState>, principal: Principal, headers: HeaderMap) -> ApiResult<Json<Value>> {
    let mut tx = principal.read(&state).await?;
    let user = user_view(&mut tx, &principal).await?;
    tx.commit().await?;
    let csrf = (principal.credential_kind == "session")
        .then(|| cookie(&headers, SESSION_COOKIE).map(|token| csrf_token(&token)))
        .flatten();
    Ok(Json(json!({
        "user":user,
        "credential":{"kind":principal.credential_kind,"scope":principal.scope},
        "csrf_token":csrf,
    })))
}
/// The current browser session.
#[utoipa::path(
    get, path="/api/v3/auth/session",
    responses(
        (status=200,description="{user, session: {id, expires_at}, csrf_token}",body=Value),
        (status=401,description="Authentication required"),
        (status=403,description="Browser session required")
    ),
    security(("cookie"=[])),
    tag="Auth"
)]
async fn session(State(state): State<AppState>, principal: Principal, headers: HeaderMap) -> ApiResult<Json<Value>> {
    principal.browser()?;
    let mut tx = principal.read(&state).await?;
    let user = user_view(&mut tx, &principal).await?;
    let expires_at: DateTime<Utc> = sqlx::query_scalar("SELECT expires_at FROM auth_sessions WHERE id=$1")
        .bind(db::id(principal.credential_id))
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    let token = cookie(&headers, SESSION_COOKIE).ok_or_else(ApiError::unauthorized)?;
    Ok(Json(json!({
        "user":user,
        "session":{"id":principal.credential_id,"expires_at":expires_at},
        "csrf_token":csrf_token(&token),
    })))
}
/// The CSRF token for the current browser session.
#[utoipa::path(
    get, path="/api/v3/auth/csrf",
    responses(
        (status=200,description="{csrf_token}",body=Value),
        (status=401,description="Authentication required"),
        (status=403,description="Browser session required")
    ),
    security(("cookie"=[])),
    tag="Auth"
)]
async fn csrf(principal: Principal, headers: HeaderMap) -> ApiResult<Json<Value>> {
    principal.browser()?;
    let token = cookie(&headers, SESSION_COOKIE).ok_or_else(ApiError::unauthorized)?;
    Ok(Json(json!({"csrf_token":csrf_token(&token)})))
}
/// Revokes the current browser session and clears its cookie.
#[utoipa::path(
    post, path="/api/v3/auth/sign-out",
    responses(
        (status=200,description="{\"signed_out\":true}; clears the session cookie",body=Value),
        (status=401,description="Authentication required"),
        (status=403,description="Browser session required")
    ),
    security(("cookie"=[])),
    tag="Auth"
)]
async fn sign_out(State(state): State<AppState>, principal: Principal) -> ApiResult<Response> {
    principal.browser()?;
    let mut tx = state.db.write().await?;
    sqlx::query("UPDATE auth_sessions SET revoked_at=COALESCE(revoked_at,$3) WHERE id=$1 AND user_id=$2")
        .bind(db::id(principal.credential_id))
        .bind(db::id(principal.user_id))
        .bind(db::ts(db::now()))
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let mut response = Json(json!({"signed_out":true})).into_response();
    response.headers_mut().insert(header::SET_COOKIE, session_cookie(&state, "", 0)?);
    Ok(response)
}
/// The caller's browser sessions, newest first (up to 200).
#[utoipa::path(
    get, path="/api/v3/auth/sessions",
    responses(
        (status=200,description="Sessions: [{id, created_at, expires_at, revoked_at, current}]",body=Value),
        (status=401,description="Authentication required"),
        (status=403,description="Browser session required")
    ),
    security(("cookie"=[])),
    tag="Auth"
)]
async fn sessions(State(state): State<AppState>, principal: Principal) -> ApiResult<Json<Value>> {
    principal.browser()?;
    let mut tx = principal.read(&state).await?;
    let rows = sqlx::query("SELECT id,created_at,expires_at,revoked_at FROM auth_sessions WHERE user_id=$1 ORDER BY created_at DESC LIMIT 200")
        .bind(db::id(principal.user_id))
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    let values = rows
        .iter()
        .map(|r| {
            let id = r.uuid("id")?;
            Ok(json!({"id":id,"created_at":r.time("created_at")?,"expires_at":r.time("expires_at")?,
                "revoked_at":r.opt_time("revoked_at")?,"current":id==principal.credential_id}))
        })
        .collect::<sqlx::Result<Vec<_>>>()?;
    Ok(Json(json!(values)))
}
/// Revokes one of the caller's browser sessions.
#[utoipa::path(
    delete, path="/api/v3/auth/sessions/{id}",
    params(("id"=Uuid, Path, description="Session id")),
    responses(
        (status=200,description="{\"revoked\":true}",body=Value),
        (status=401,description="Authentication required"),
        (status=403,description="Browser session required"),
        (status=404,description="Session not found")
    ),
    security(("cookie"=[])),
    tag="Auth"
)]
async fn revoke_session(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<Value>> {
    principal.browser()?;
    let mut tx = principal.write(&state).await?;
    let changed = sqlx::query("UPDATE auth_sessions SET revoked_at=COALESCE(revoked_at,$3) WHERE id=$1 AND user_id=$2")
        .bind(db::id(id))
        .bind(db::id(principal.user_id))
        .bind(db::ts(db::now()))
        .execute(&mut *tx)
        .await?;
    if changed.rows_affected() != 1 {
        return Err(ApiError::not_found());
    }
    tx.commit().await?;
    Ok(Json(json!({"revoked":true})))
}
/// Revokes every browser session of the caller and clears the cookie.
#[utoipa::path(
    post, path="/api/v3/auth/sessions/revoke-all",
    responses(
        (status=200,description="{\"revoked\":true}; clears the session cookie",body=Value),
        (status=401,description="Authentication required"),
        (status=403,description="Browser session required")
    ),
    security(("cookie"=[])),
    tag="Auth"
)]
async fn revoke_all_sessions(State(state): State<AppState>, principal: Principal) -> ApiResult<Response> {
    principal.browser()?;
    let mut tx = principal.write(&state).await?;
    sqlx::query("UPDATE auth_sessions SET revoked_at=COALESCE(revoked_at,$2) WHERE user_id=$1")
        .bind(db::id(principal.user_id))
        .bind(db::ts(db::now()))
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let mut response = Json(json!({"revoked":true})).into_response();
    response.headers_mut().insert(header::SET_COOKIE, session_cookie(&state, "", 0)?);
    Ok(response)
}

// ── device login ─────────────────────────────────────────────────────────────

/// Starts a CLI device login: the user approves `user_code` in the browser at
/// `verification_uri`, and the device polls with `device_code` until a key is minted.
#[utoipa::path(
    post, path="/api/v3/device/start",
    responses(
        (status=200,description="{device_code, user_code, verification_uri, expires_in, interval}",body=Value),
        (status=429,description="rate_limited (10 per client IP per hour, or 500 pending authorizations), with Retry-After"),
        (status=503,description="PUBLIC_URL not configured")
    ),
    tag="Auth"
)]
async fn device_start(State(state): State<AppState>, ClientIp(ip): ClientIp) -> ApiResult<Json<Value>> {
    let verification_uri = format!("{}/device", public_url(&state)?);
    state.limits.check(&[(format!("device-start:ip:{ip}"), crate::ratelimit::DEVICE_IP)])?;
    let code = random_token();
    let user_code = random_token()[..12].to_uppercase();
    let now = db::now();
    let mut tx = state.db.write().await?;
    let pending: i64 = sqlx::query_scalar("SELECT count(*) FROM device_authorizations WHERE expires_at>$1 AND consumed_at IS NULL")
        .bind(db::ts(now))
        .fetch_one(&mut *tx)
        .await?;
    if pending >= crate::ratelimit::MAX_PENDING_DEVICES {
        return Err(ApiError::rate_limited(60));
    }
    sqlx::query("INSERT INTO device_authorizations(id,device_hash,user_code_hash,expires_at,created_at) VALUES($1,$2,$3,$4,$5)")
        .bind(db::id(Uuid::new_v4()))
        .bind(key_hash(&code))
        .bind(key_hash(&user_code))
        .bind(db::ts(now + Duration::minutes(DEVICE_MINUTES)))
        .bind(db::ts(now))
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Json(json!({"device_code":code,"user_code":user_code,"verification_uri":verification_uri,
        "expires_in":DEVICE_MINUTES*60,"interval":5})))
}
#[derive(Deserialize, utoipa::ToSchema)]
struct DevicePoll {
    device_code: String,
}
/// Pending until approved; then mints the approved key once (90 days), provided the
/// approver's authority is unchanged.
#[utoipa::path(
    post, path="/api/v3/device/poll", request_body=DevicePoll,
    responses(
        (status=200,description="{\"status\":\"pending\"} or {status: \"approved\", key (sbe_..., shown once), key_id, scope}",body=Value),
        (status=400,description="Invalid, expired or consumed device code"),
        (status=403,description="Approver's authority changed"),
        (status=429,description="Polled faster than every five seconds (slow_down)")
    ),
    tag="Auth"
)]
async fn device_poll(State(state): State<AppState>, Json(input): Json<DevicePoll>) -> ApiResult<Json<Value>> {
    if input.device_code.len() > 256 {
        return Err(ApiError::bad("invalid device code"));
    }
    let now = db::now();
    let stamp = db::ts(now);
    // An unknown or expired code is refused from a read, never queuing on the writer.
    let known: Option<i64> = sqlx::query_scalar("SELECT 1 FROM device_authorizations WHERE device_hash=$1 AND expires_at>$2 AND consumed_at IS NULL")
        .bind(key_hash(&input.device_code))
        .bind(&stamp)
        .fetch_optional(&state.db.reader)
        .await?;
    if known.is_none() {
        return Err(ApiError::bad("device authorization expired or consumed"));
    }
    let mut tx = state.db.write().await?;
    let row = sqlx::query("SELECT * FROM device_authorizations WHERE device_hash=$1 AND expires_at>$2 AND consumed_at IS NULL")
        .bind(key_hash(&input.device_code))
        .bind(&stamp)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| ApiError::bad("device authorization expired or consumed"))?;
    let id = row.uuid("id")?;
    if row.opt_time("last_polled_at")?.is_some_and(|last| now - last < Duration::seconds(4)) {
        return Err(ApiError::new(StatusCode::TOO_MANY_REQUESTS, "slow_down", "poll no more than every five seconds"));
    }
    sqlx::query("UPDATE device_authorizations SET last_polled_at=$2 WHERE id=$1")
        .bind(db::id(id))
        .bind(&stamp)
        .execute(&mut *tx)
        .await?;
    let Some(user) = row.opt_uuid("approved_by")? else {
        tx.commit().await?;
        return Ok(Json(json!({"status":"pending"})));
    };
    let approver = sqlx::query("SELECT version,role FROM users WHERE id=$1 AND disabled_at IS NULL")
        .bind(db::id(user))
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(ApiError::forbidden)?;
    let version: i64 = approver.try_get("version")?;
    if Some(version) != row.try_get::<Option<i64>, _>("user_version")? {
        return Err(ApiError::forbidden());
    }
    let scope: String = row.try_get("scope")?;
    check_key_scope(&approver.try_get::<String, _>("role")?, &scope)?;
    let key = new_key();
    let key_id = Uuid::new_v4();
    sqlx::query("INSERT INTO api_keys(id,user_id,user_version,name,key_hash,scope,expires_at,created_at) VALUES($1,$2,$3,$4,$5,$6,$7,$8)")
        .bind(db::id(key_id))
        .bind(db::id(user))
        .bind(version)
        .bind(row.try_get::<String, _>("name")?)
        .bind(key_hash(&key))
        .bind(&scope)
        .bind(db::ts(now + Duration::days(KEY_DAYS)))
        .bind(&stamp)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE device_authorizations SET consumed_at=$2,key_id=$3 WHERE id=$1")
        .bind(db::id(id))
        .bind(&stamp)
        .bind(db::id(key_id))
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Json(json!({"status":"approved","key":key,"key_id":key_id,"scope":scope})))
}
#[derive(Deserialize, utoipa::ToSchema)]
struct DeviceApprove {
    user_code: String,
    name: Option<String>,
    scope: Option<String>,
}
/// Browser session and CSRF required. Approves a key (scope capped by role) for the device.
#[utoipa::path(
    post, path="/api/v3/device/approve", request_body=DeviceApprove,
    responses(
        (status=200,description="{\"approved\":true}",body=Value),
        (status=400,description="Invalid, expired or already approved device authorization"),
        (status=401,description="Authentication required"),
        (status=403,description="Browser session required or scope exceeds role")
    ),
    security(("cookie"=[])),
    tag="Auth"
)]
async fn device_approve(
    State(state): State<AppState>,
    principal: Principal,
    Json(input): Json<DeviceApprove>,
) -> ApiResult<Json<Value>> {
    principal.browser()?;
    let scope = input.scope.unwrap_or_else(|| "control".into());
    check_key_scope(&principal.role, &scope)?;
    let name = input.name.unwrap_or_else(|| "Native device".into());
    let name = name.trim();
    if name.is_empty() || name.len() > 100 || input.user_code.len() > 64 {
        return Err(ApiError::bad("invalid device approval"));
    }
    let mut tx = principal.write(&state).await?;
    let result = sqlx::query("UPDATE device_authorizations SET approved_by=$2,user_version=$3,scope=$4,name=$5 WHERE user_code_hash=$1 AND approved_by IS NULL AND expires_at>$6 AND consumed_at IS NULL")
        .bind(key_hash(&input.user_code.trim().to_uppercase()))
        .bind(db::id(principal.user_id))
        .bind(principal.user_version)
        .bind(&scope)
        .bind(name)
        .bind(db::ts(db::now()))
        .execute(&mut *tx)
        .await?;
    if result.rows_affected() != 1 {
        return Err(ApiError::bad("device authorization expired or already approved"));
    }
    tx.commit().await?;
    Ok(Json(json!({"approved":true})))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_scope_is_capped_by_role() {
        for role in ["admin", "member", "viewer"] {
            assert!(check_key_scope(role, "read").is_ok());
            assert_eq!(check_key_scope(role, "control").is_ok(), role != "viewer");
            assert_eq!(check_key_scope(role, "admin").is_ok(), role == "admin");
            assert!(check_key_scope(role, "owner").is_err());
        }
        assert!(check_key_scope("owner", "read").is_err());
    }
    #[test]
    fn browser_csrf_is_bound_to_the_session_secret() {
        let first = "a-known-test-session-secret";
        let second = "a-different-test-session-secret";
        assert_ne!(csrf_token(first), csrf_token(second));
        assert_ne!(csrf_token(first), key_hash(first));
        assert_eq!(csrf_token(first).len(), 64);
    }
    #[test]
    fn emails_are_normalized_and_validated() {
        assert_eq!(normalize_email("  Ada@Example.COM ").as_deref(), Some("ada@example.com"));
        for bad in ["", "ada", "@example.com", "ada@", "ada@example", "a b@example.com", "ada@@example.com", "ada@.com", "ada@example.com."] {
            assert!(normalize_email(bad).is_none(), "{bad:?}");
        }
    }
    #[test]
    fn capabilities_follow_role_and_scope() {
        let principal = |role: &str, scope: &str, kind: &str| Principal {
            user_id: Uuid::nil(),
            user_version: 1,
            role: role.into(),
            credential_id: Uuid::nil(),
            credential_kind: kind.into(),
            scope: scope.into(),
        };
        assert!(principal("viewer", "admin", "session").control().is_err());
        assert!(principal("member", "admin", "session").control().is_ok());
        assert!(principal("member", "admin", "session").admin().is_err());
        assert!(principal("admin", "admin", "session").admin().is_ok());
        assert!(principal("admin", "control", "api_key").admin().is_err());
        assert!(principal("admin", "read", "api_key").control().is_err());
        assert!(principal("admin", "admin", "api_key").browser().is_err());
    }
}
