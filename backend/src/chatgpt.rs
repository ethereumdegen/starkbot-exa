//! The ChatGPT plan connection: OpenAI's "Sign in with ChatGPT" plan usage for
//! open-source, self-hosted apps (<https://developers.openai.com/siwc>, reference
//! implementation `openai/sign-in-with-chatgpt-devkit`, `packages/local`).
//!
//! An admin connects the instance to their ChatGPT plan; every bot run that selects the
//! `chatgpt` provider then draws on that plan.
//!
//! - **Host:** the instance is one agent host. Its `ext_agent_host_id` (`urn:uuid:…`, a
//!   random UUIDv4) is generated once into `instance_meta` and sent with every sign-in.
//! - **Sign-in:** `POST /api/v3/integrations/chatgpt/start` records a 10-minute,
//!   single-use attempt bound to the admin's browser session (state and nonce hashed,
//!   PKCE verifier encrypted) and returns the authorize URL with the loopback redirect
//!   `http://127.0.0.1:1455/auth/callback`. Nothing listens there: the admin pastes the
//!   address the browser could not open into `POST …/chatgpt/complete`, which checks the
//!   state, saves the issued `client_id` before the code exchange, exchanges the code,
//!   verifies the ID token (OpenAI's JWKS, issuer, audience, expiry, nonce) and requires
//!   the granted `chatgpt.tokens.use.direct` scope.
//! - **Storage:** an `integrations` row of kind `chatgpt` (one live). Its ciphertext (AES-
//!   256-GCM, `Config::encryption_key`, AAD = id, kind, version) holds the access and
//!   refresh tokens; `metadata` holds the account (email, name, subject), the issued
//!   client id, granted scopes, expiry, status and the last model list. A new sign-in
//!   replaces the live row (the old one is revoked, which bumps its version, and its
//!   renewable session is revoked at OpenAI). Re-connection signs in with the live
//!   connection's registration; only "Use a different ChatGPT account" registers anew.
//! - **Tokens:** refreshed before expiry, one refresh at a time per process, in a
//!   detached task so a cancelled caller never loses the rotated refresh token; rotated
//!   tokens are re-encrypted in place at the unchanged version, so runs pinned to the
//!   connection keep going. A refresh refused for good (`invalid_grant`, …) marks the
//!   connection `needs_reconnect` (tokens cleared, row kept); a still-valid session
//!   being discarded is revoked at OpenAI first. Disconnecting revokes the renewable
//!   session at OpenAI first. Tokens never reach the model, logs or API output.
use crate::{
    AppState,
    auth::{ApiError, ApiResult, Principal},
    db::{self, RowExt},
    integrations,
    model_catalog::{ModelChoice, PlanModels},
};
use axum::{
    Json, Router,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Duration as Span, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{Row, SqliteConnection, sqlite::SqliteRow};
use std::{
    sync::{Arc, LazyLock},
    time::{Duration, Instant},
};
use uuid::Uuid;

/// Connection kind and session provider id of the ChatGPT plan.
pub const KIND: &str = "chatgpt";
/// OpenAI's production OAuth issuer.
pub const ISSUER: &str = "https://auth.openai.com";
/// The resource indicator of every authorization, exchange and refresh, and the public
/// Responses API base plan usage is defined for.
pub const RESOURCE: &str = "https://api.openai.com/v1";
/// Identity scopes plus the plan usage scopes.
pub const SCOPES: &str = "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct";
/// The granted scope that authorizes plan usage.
pub const PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";
/// The first-registration client id; never saved or used for an exchange.
const DYNAMIC_CLIENT: &str = "dynamic_agent_client";
/// `agent_name_hint` on new registrations: the app's name, the same on every instance.
pub const AGENT_NAME: &str = "starkbot";
/// The loopback callback (HTTP, `127.0.0.1`, path `/auth/callback`; only the port may
/// vary between sign-ins). Nothing listens: the admin pastes the address back.
pub const REDIRECT_URI: &str = "http://127.0.0.1:1455/auth/callback";
const CALLBACK_PORT: u16 = 1455;
const CALLBACK_PATH: &str = "/auth/callback";
const ATTEMPT_MINUTES: i64 = 10;
/// `instance_meta` key of this instance's `ext_agent_host_id`.
pub const HOST_ID_META: &str = "chatgpt.ext_agent_host_id";
/// Refresh when the access token expires within this margin.
const REFRESH_MARGIN: Span = Span::seconds(120);
const CLOCK_SKEW_SECS: i64 = 5;
const MODELS_TTL: Duration = Duration::from_secs(300);
/// Error codes after which a refresh token can never be used again (re-connect).
const REAUTH_CODES: [&str; 6] = [
    "invalid_grant",
    "invalid_refresh_token",
    "token_expired",
    "refresh_token_expired",
    "refresh_token_invalidated",
    "refresh_token_reused",
];

/// One refresh (or disconnect, or replacement) at a time: a rotating refresh token is
/// never raced.
static REFRESH: LazyLock<tokio::sync::Mutex<()>> = LazyLock::new(|| tokio::sync::Mutex::new(()));
/// Attempts to store rotated tokens (each waits up to the writer's acquire timeout).
const STORE_ATTEMPTS: u32 = 3;
/// The last plan model list per `(connection id, version)`.
static MODELS: LazyLock<std::sync::Mutex<Option<(Uuid, i64, Instant, Vec<ModelChoice>)>>> =
    LazyLock::new(|| std::sync::Mutex::new(None));

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/v3/integrations/chatgpt/start", post(start))
        .route("/api/v3/integrations/chatgpt/complete", post(complete))
        .layer(axum::middleware::map_response(crate::auth::private_response))
}

#[derive(utoipa::OpenApi)]
#[openapi(paths(start, complete), components(schemas(StartInput, CompleteInput)))]
pub struct ChatgptDoc;

#[derive(Default, Deserialize, utoipa::ToSchema)]
#[serde(default, deny_unknown_fields)]
pub struct StartInput {
    /// Register another ChatGPT account or workspace (`client_id=dynamic_agent_client`)
    /// instead of signing in again with the saved registration.
    new_account: bool,
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CompleteInput {
    /// The full address the browser shows after approval (it cannot open it):
    /// `http://127.0.0.1:1455/auth/callback?code=…&state=…&client_id=…`.
    callback_url: String,
}

/// The encrypted part of a connection: never in HTTP output, logs or model input.
#[derive(Default, Deserialize, Serialize)]
#[serde(default)]
struct Tokens {
    access_token: String,
    refresh_token: String,
    /// A refreshed ID token whose verification could not finish (JWKS unavailable); the
    /// access token is not used until it verifies against the connection's subject.
    #[serde(skip_serializing_if = "Option::is_none")]
    pending_id_token: Option<String>,
}

fn error(status: StatusCode, code: &'static str, message: impl Into<String>) -> ApiError {
    ApiError::new(status, code, message)
}
fn unavailable(message: &str) -> ApiError {
    error(StatusCode::BAD_GATEWAY, "chatgpt_unavailable", message)
}
fn needs_reconnect() -> ApiError {
    ApiError::precondition(
        "the ChatGPT plan connection needs re-connection: an admin must use Continue with ChatGPT again in Admin › Connections",
    )
}
fn hash(value: &str) -> String {
    crate::auth::key_hash(value)
}
fn attempt_aad(id: Uuid) -> String {
    format!("starkbot:chatgpt-attempt:v1:{id}")
}

fn client() -> ApiResult<reqwest::Client> {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .no_proxy()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|_| ApiError::unavailable("ChatGPT HTTP client unavailable"))
}

/// A JSON body of at most 1 MiB (`Null` when empty or not JSON).
async fn json_body(mut response: reqwest::Response) -> Result<Value, ()> {
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| ())? {
        if bytes.len() + chunk.len() > 1024 * 1024 {
            return Err(());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

/// A short machine-readable code from an OpenAI error body (never free text, which can
/// echo input).
fn error_code(body: &Value) -> Option<String> {
    let mut detail = body;
    for _ in 0..4 {
        if detail["error"].is_object() {
            detail = &detail["error"];
        } else {
            break;
        }
    }
    let code = detail["error"].as_str().or(detail["code"].as_str())?;
    (!code.is_empty() && code.len() <= 100 && code.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')))
        .then(|| code.to_owned())
}

struct Discovery {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    jwks_uri: String,
    revocation_endpoint: Option<String>,
}

/// The issuer's OpenID configuration; every endpoint must be on the issuer's origin.
async fn discovery(state: &AppState) -> ApiResult<Discovery> {
    let issuer = state.config.openai_auth_base_url.as_str();
    let failed = || unavailable("ChatGPT sign-in configuration could not be loaded or verified; try again shortly");
    let response = client()?.get(format!("{issuer}/.well-known/openid-configuration")).send().await.map_err(|_| failed())?;
    if !response.status().is_success() {
        return Err(failed());
    }
    let value = json_body(response).await.map_err(|_| failed())?;
    if value["issuer"].as_str() != Some(issuer) {
        return Err(failed());
    }
    let origin = reqwest::Url::parse(issuer).map_err(|_| failed())?.origin();
    let endpoint = |name: &str| -> Option<String> {
        let value = value[name].as_str()?;
        (reqwest::Url::parse(value).ok()?.origin() == origin).then(|| value.to_owned())
    };
    Ok(Discovery {
        issuer: issuer.to_owned(),
        authorization_endpoint: endpoint("authorization_endpoint").ok_or_else(failed)?,
        token_endpoint: endpoint("token_endpoint").ok_or_else(failed)?,
        jwks_uri: endpoint("jwks_uri").ok_or_else(failed)?,
        revocation_endpoint: match value.get("revocation_endpoint") {
            None | Some(Value::Null) => None,
            Some(_) => Some(endpoint("revocation_endpoint").ok_or_else(failed)?),
        },
    })
}

/// This instance's stable `ext_agent_host_id`, created on first use.
pub async fn host_id(tx: &mut SqliteConnection) -> ApiResult<String> {
    sqlx::query("INSERT INTO instance_meta(name,value,updated_at) VALUES($1,$2,$3) ON CONFLICT(name) DO NOTHING")
        .bind(HOST_ID_META)
        .bind(format!("urn:uuid:{}", Uuid::new_v4()))
        .bind(db::ts(db::now()))
        .execute(&mut *tx)
        .await?;
    Ok(sqlx::query_scalar("SELECT value FROM instance_meta WHERE name=$1").bind(HOST_ID_META).fetch_one(&mut *tx).await?)
}

/// Begin connecting the ChatGPT plan: a pending sign-in bound to this browser session and
/// the authorize URL to open. After approval the browser lands on
/// `http://127.0.0.1:1455/auth/callback?…`, which it cannot open; the admin pastes that
/// address into `POST /api/v3/integrations/chatgpt/complete` within 10 minutes.
#[utoipa::path(
    post, path="/api/v3/integrations/chatgpt/start", request_body=StartInput,
    responses(
        (status=200,description="`{authorize_url, redirect_uri, expires_at, registration: new|saved}`",body=Value),
        (status=403,description="Administrator browser session required"),
        (status=502,description="OpenAI's sign-in configuration is unavailable")
    ),
    tag="Integrations"
)]
async fn start(State(state): State<AppState>, principal: Principal, Json(input): Json<StartInput>) -> ApiResult<Json<Value>> {
    principal.admin()?;
    principal.browser()?;
    let provider = discovery(&state).await?;
    let attempt = Uuid::new_v4();
    let (state_value, nonce, verifier) =
        (crate::auth::random_token(), crate::auth::random_token(), crate::auth::random_token());
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let sealed = integrations::seal(&state, &attempt_aad(attempt), &verifier)?;
    let now = db::now();
    let expires_at = now + Span::minutes(ATTEMPT_MINUTES);
    let mut tx = principal.write(&state).await?;
    let host = host_id(&mut tx).await?;
    sqlx::query("DELETE FROM chatgpt_attempts WHERE expires_at<$1")
        .bind(db::ts(now - Span::days(1)))
        .execute(&mut *tx)
        .await?;
    // A returning sign-in reuses the live (or needs-reconnect) connection's registration,
    // so a declined or failed "different account" attempt never redirects re-connection
    // to another account. Without a connection: the latest registration (one whose
    // exchange failed after its client id was issued included).
    let registration = if input.new_account {
        None
    } else {
        sqlx::query(
            "SELECT client_id,email,plan_declined FROM chatgpt_registrations
             ORDER BY client_id IS (SELECT json_extract(metadata,'$.client_id') FROM integrations WHERE kind='chatgpt' AND revoked_at IS NULL) DESC,
                      updated_at DESC,client_id
             LIMIT 1",
        )
        .fetch_optional(&mut *tx)
        .await?
    };
    let client_id: Option<String> = registration.as_ref().map(|row| row.try_get("client_id")).transpose()?;
    sqlx::query(
        "INSERT INTO chatgpt_attempts(id,state_hash,nonce_hash,verifier_ciphertext,redirect_uri,client_id,user_id,credential_id,created_at,expires_at)
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)",
    )
    .bind(db::id(attempt))
    .bind(hash(&state_value))
    .bind(hash(&nonce))
    .bind(sealed)
    .bind(REDIRECT_URI)
    .bind(&client_id)
    .bind(db::id(principal.user_id))
    .bind(db::id(principal.credential_id))
    .bind(db::ts(now))
    .bind(db::ts(expires_at))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    let mut url = reqwest::Url::parse(&provider.authorization_endpoint)
        .map_err(|_| unavailable("ChatGPT sign-in configuration is invalid"))?;
    {
        let mut query = url.query_pairs_mut();
        query
            .append_pair("client_id", client_id.as_deref().unwrap_or(DYNAMIC_CLIENT))
            .append_pair("response_type", "code")
            .append_pair("redirect_uri", REDIRECT_URI)
            .append_pair("scope", SCOPES)
            .append_pair("resource", RESOURCE)
            .append_pair("state", &state_value)
            .append_pair("nonce", &nonce)
            .append_pair("code_challenge_method", "S256")
            .append_pair("code_challenge", &challenge)
            .append_pair("ext_agent_host_id", &host);
        match &registration {
            None => {
                query.append_pair("agent_name_hint", AGENT_NAME);
            }
            Some(row) => {
                if let Some(email) = row.try_get::<Option<String>, _>("email")? {
                    query.append_pair("login_hint", &email);
                }
                // Asking again after plan usage was declined (before `force_reconsent`
                // is confirmed for this integration, OpenAI supports `prompt=consent`).
                if row.try_get::<bool, _>("plan_declined")? {
                    query.append_pair("prompt", "consent");
                }
            }
        }
    }
    Ok(Json(json!({
        "authorize_url": url.as_str(),
        "redirect_uri": REDIRECT_URI,
        "expires_at": expires_at,
        "registration": if client_id.is_some() { "saved" } else { "new" },
    })))
}

struct Callback {
    state: String,
    code: Option<String>,
    client_id: Option<String>,
    error: Option<String>,
}

fn parse_callback(input: &str) -> ApiResult<Callback> {
    let invalid = || {
        error(
            StatusCode::BAD_REQUEST,
            "chatgpt_callback_invalid",
            format!("paste the full address from the browser's address bar; it starts with {REDIRECT_URI}?"),
        )
    };
    let text = input.trim();
    if text.len() > 16_384 {
        return Err(invalid());
    }
    let url = reqwest::Url::parse(text).map_err(|_| invalid())?;
    if url.scheme() != "http"
        || url.host_str() != Some("127.0.0.1")
        || url.port() != Some(CALLBACK_PORT)
        || url.path() != CALLBACK_PATH
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err(invalid());
    }
    let single = |name: &str| -> ApiResult<Option<String>> {
        let mut values = url.query_pairs().filter(|(key, _)| key == name).map(|(_, value)| value.into_owned());
        let first = values.next();
        if values.next().is_some() {
            return Err(invalid());
        }
        Ok(first.filter(|value| !value.is_empty()))
    };
    Ok(Callback {
        state: single("state")?.filter(|value| value.len() <= 512).ok_or_else(invalid)?,
        code: single("code")?,
        client_id: single("client_id")?,
        error: single("error")?,
    })
}

fn valid_client_id(value: &str) -> bool {
    value != DYNAMIC_CLIENT
        && (1..=200).contains(&value.len())
        && value.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
}

struct Grant {
    access_token: String,
    refresh_token: String,
    id_token: Option<String>,
    scopes: Vec<String>,
    expires_at: DateTime<Utc>,
    earliest_refresh_at: Option<DateTime<Utc>>,
}

/// The credentials of a token response (`previous_scopes`: a refresh may omit `scope`).
fn grant(value: &Value, previous_scopes: Option<&[String]>) -> Option<Grant> {
    let scopes: Vec<String> = match (value["scope"].as_str(), previous_scopes) {
        (Some(scope), _) => scope.split_whitespace().map(str::to_owned).collect(),
        (None, Some(previous)) => previous.to_vec(),
        (None, None) => return None,
    };
    let nonempty = |field: &str| value[field].as_str().filter(|v| !v.is_empty() && v.len() <= 16_384).map(str::to_owned);
    let expires_in = value["expires_in"].as_f64().filter(|seconds| seconds.is_finite() && *seconds > 0.0 && *seconds < 1e9)?;
    if !value["token_type"].as_str().is_some_and(|kind| kind.eq_ignore_ascii_case("bearer")) {
        return None;
    }
    let earliest_refresh_at = match &value["earliest_refresh_at"] {
        Value::Number(seconds) => seconds.as_i64().and_then(|s| DateTime::from_timestamp(s, 0)),
        Value::String(text) => DateTime::parse_from_rfc3339(text).ok().map(|time| time.with_timezone(&Utc)),
        _ => None,
    };
    Some(Grant {
        access_token: nonempty("access_token")?,
        refresh_token: nonempty("refresh_token")?,
        id_token: match value.get("id_token") {
            None | Some(Value::Null) => None,
            Some(_) => Some(nonempty("id_token")?),
        },
        scopes,
        expires_at: db::now() + Span::milliseconds((expires_in * 1000.0) as i64),
        earliest_refresh_at,
    })
}

enum TokenFailure {
    /// The token endpoint refused the grant with this OAuth error code.
    Refused(String),
    /// Network failure, 5xx or an unreadable response: credentials are kept.
    Unavailable,
}

async fn token_request(endpoint: &str, form: &[(&str, &str)]) -> Result<Value, TokenFailure> {
    let client = client().map_err(|_| TokenFailure::Unavailable)?;
    let response = client
        .post(endpoint)
        .header("accept", "application/json")
        .form(form)
        .send()
        .await
        .map_err(|_| TokenFailure::Unavailable)?;
    let status = response.status();
    let body = json_body(response).await.map_err(|_| TokenFailure::Unavailable)?;
    if status.is_success() {
        return if body.is_object() { Ok(body) } else { Err(TokenFailure::Unavailable) };
    }
    match error_code(&body) {
        Some(code) => Err(TokenFailure::Refused(code)),
        None if status.is_server_error() => Err(TokenFailure::Unavailable),
        None => Err(TokenFailure::Refused(format!("http_{}", status.as_u16()))),
    }
}

/// Ends the renewable session (`token_type_hint=refresh_token`) at the discovered
/// revocation endpoint; an empty 200 is success, also for an already-invalid token.
/// Network failures and 5xx are retried once. `false` when not confirmed.
async fn revoke_remote(state: &AppState, client_id: &str, refresh_token: &str) -> bool {
    let Ok(provider) = discovery(state).await else { return false };
    let Some(endpoint) = provider.revocation_endpoint else { return false };
    let Ok(client) = client() else { return false };
    for attempt in 0..2 {
        let sent = client
            .post(&endpoint)
            .form(&[("token", refresh_token), ("token_type_hint", "refresh_token"), ("client_id", client_id)])
            .send()
            .await;
        let retry = match sent {
            Ok(response) if response.status() == StatusCode::OK => return true,
            Ok(response) => response.status().is_server_error(),
            Err(_) => true,
        };
        if !retry || attempt == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    false
}

/// Revokes discarded refresh tokens `(client_id, refresh_token)` in a detached task, so a
/// cancelled request still ends them at OpenAI.
async fn revoke_discarded(state: &AppState, discarded: Vec<(String, String)>) {
    let state = state.clone();
    let revoked = tokio::spawn(async move {
        for (client_id, refresh_token) in discarded {
            if !revoke_remote(&state, &client_id, &refresh_token).await {
                tracing::warn!("a discarded ChatGPT plan session was not confirmed revoked at OpenAI");
            }
        }
    });
    let _ = revoked.await;
}

struct Identity {
    subject: String,
    email: Option<String>,
    name: Option<String>,
}

enum IdentityFailure {
    /// The token is not a valid ID token for this client (signature, claims, nonce).
    Invalid,
    /// The signing keys could not be retrieved, or none matches: not proof of anything.
    Unavailable,
}

/// Verifies an ID token: RS256 under the key of the issuer's JWKS named by `kid` (never
/// a key URL from the token), issuer, audience = `client_id` (and `azp`), expiry at `at`
/// (5 s skew), and, for a sign-in, the attempt's nonce (`nonce_hash`).
async fn verify_id_token(
    provider: &Discovery,
    token: &str,
    client_id: &str,
    nonce_hash: Option<&str>,
    at: DateTime<Utc>,
) -> Result<Identity, IdentityFailure> {
    use IdentityFailure::{Invalid, Unavailable};
    let parts: Vec<&str> = token.split('.').collect();
    let [header, payload, signature] = parts.as_slice() else { return Err(Invalid) };
    let decode = |part: &str| URL_SAFE_NO_PAD.decode(part).map_err(|_| Invalid);
    let header: Value = serde_json::from_slice(&decode(header)?).map_err(|_| Invalid)?;
    let kid = header["kid"].as_str().filter(|kid| !kid.trim().is_empty()).ok_or(Invalid)?;
    if header["alg"] != "RS256" {
        return Err(Invalid);
    }
    let response = client()
        .map_err(|_| Unavailable)?
        .get(&provider.jwks_uri)
        .header("accept", "application/json")
        .send()
        .await
        .map_err(|_| Unavailable)?;
    if response.status() != StatusCode::OK {
        return Err(Unavailable);
    }
    let jwks = json_body(response).await.map_err(|_| Unavailable)?;
    let keys: Vec<&Value> = jwks["keys"].as_array().ok_or(Unavailable)?.iter().filter(|key| key["kid"] == kid).collect();
    let [key] = keys.as_slice() else { return Err(Unavailable) };
    let usable = key["kty"] == "RSA"
        && key.get("alg").is_none_or(|alg| alg == "RS256")
        && key.get("use").is_none_or(|usage| usage == "sig");
    if !usable {
        return Err(Unavailable);
    }
    let component = |name: &str| key[name].as_str().and_then(|value| URL_SAFE_NO_PAD.decode(value).ok()).ok_or(Unavailable);
    let (n, e) = (component("n")?, component("e")?);
    let signing_input = &token[..header_len(token)];
    ring::signature::RsaPublicKeyComponents { n: &n, e: &e }
        .verify(&ring::signature::RSA_PKCS1_2048_8192_SHA256, signing_input.as_bytes(), &decode(signature)?)
        .map_err(|_| Invalid)?;
    let claims: Value = serde_json::from_slice(&decode(payload)?).map_err(|_| Invalid)?;
    if claims["iss"].as_str() != Some(provider.issuer.as_str()) {
        return Err(Invalid);
    }
    let audience: Vec<&str> = match &claims["aud"] {
        Value::String(single) => vec![single.as_str()],
        Value::Array(many) => many.iter().filter_map(Value::as_str).collect(),
        _ => return Err(Invalid),
    };
    let azp = claims.get("azp").map(|azp| azp.as_str() == Some(client_id));
    if !audience.contains(&client_id) || azp == Some(false) || (audience.len() > 1 && azp != Some(true)) {
        return Err(Invalid);
    }
    let seconds = |name: &str| claims[name].as_i64().ok_or(Invalid);
    if seconds("exp")? + CLOCK_SKEW_SECS <= at.timestamp() || seconds("iat")? > at.timestamp() + CLOCK_SKEW_SECS {
        return Err(Invalid);
    }
    if let Some(expected) = nonce_hash {
        let nonce = claims["nonce"].as_str().ok_or(Invalid)?;
        if hash(nonce) != expected {
            return Err(Invalid);
        }
    }
    let subject = claims["sub"].as_str().filter(|sub| !sub.is_empty() && sub.len() <= 512).ok_or(Invalid)?;
    let text = |name: &str| claims[name].as_str().filter(|v| !v.trim().is_empty() && v.len() <= 320).map(str::to_owned);
    Ok(Identity { subject: subject.to_owned(), email: text("email"), name: text("name") })
}

/// Length of `header.payload` (the JWS signing input).
fn header_len(token: &str) -> usize {
    token.rfind('.').unwrap_or(0)
}

/// The account's model list: `GET {api}/models` with its access token, `visibility:
/// "list"` entries in the server's order.
async fn fetch_models(state: &AppState, access_token: &str) -> Result<Vec<ModelChoice>, String> {
    let failed = |detail: String| format!("ChatGPT plan models could not be listed ({detail}); try again shortly");
    let response = client()
        .map_err(|_| failed("client unavailable".into()))?
        .get(format!("{}/models", state.config.chatgpt_api_base_url))
        .bearer_auth(access_token)
        .header("accept", "application/json")
        .send()
        .await
        .map_err(|_| failed("network error".into()))?;
    let status = response.status();
    let body = json_body(response).await.map_err(|_| failed("unreadable response".into()))?;
    if !status.is_success() {
        let code = error_code(&body).map(|code| format!(", {code}")).unwrap_or_default();
        return Err(failed(format!("HTTP {}{code}", status.as_u16())));
    }
    let models = body["models"].as_array().ok_or_else(|| failed("unexpected catalog".into()))?;
    let mut list = Vec::new();
    for model in models.iter().filter(|model| model["visibility"] == "list") {
        let field = |name: &str| model[name].as_str().map(str::trim).filter(|v| !v.is_empty() && v.len() <= 200);
        match (field("slug"), field("display_name")) {
            (Some(slug), Some(name)) => list.push(ModelChoice { id: slug.into(), name: name.into() }),
            _ => return Err(failed("incomplete model listing".into())),
        }
    }
    Ok(list)
}

/// Complete connecting the ChatGPT plan with the pasted callback address. The issued
/// client id is saved before the code exchange; the connection is stored only after the
/// ID token verifies and plan usage (`chatgpt.tokens.use.direct`) was granted. Replaces
/// a previous ChatGPT plan connection.
#[utoipa::path(
    post, path="/api/v3/integrations/chatgpt/complete", request_body=CompleteInput,
    responses(
        (status=201,description="The new connection's metadata (`{id, kind: chatgpt, name, metadata, version, created_at}`); never tokens",body=Value),
        (status=400,description="Invalid address, unknown or expired attempt, declined consent (`chatgpt_access_denied`), plan usage not granted (`chatgpt_plan_not_allowed`), rejected code or unverifiable identity"),
        (status=403,description="Administrator browser session required, or the attempt belongs to another admin or session"),
        (status=409,description="The attempt was already used, or a different ChatGPT account signed in to a saved registration"),
        (status=502,description="OpenAI could not be reached or verified")
    ),
    tag="Integrations"
)]
async fn complete(
    State(state): State<AppState>,
    principal: Principal,
    Json(input): Json<CompleteInput>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    principal.admin()?;
    principal.browser()?;
    let callback = parse_callback(&input.callback_url)?;
    let now = db::now();
    // Validate the state first; the attempt is consumed (single use) whatever follows.
    let mut tx = principal.write(&state).await?;
    let attempt = sqlx::query("SELECT * FROM chatgpt_attempts WHERE state_hash=$1")
        .bind(hash(&callback.state))
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| {
            error(
                StatusCode::BAD_REQUEST,
                "chatgpt_attempt_unknown",
                "this address does not belong to a pending ChatGPT sign-in; start again with Continue with ChatGPT",
            )
        })?;
    if attempt.uuid("user_id")? != principal.user_id || attempt.uuid("credential_id")? != principal.credential_id {
        return Err(error(
            StatusCode::FORBIDDEN,
            "chatgpt_attempt_forbidden",
            "this ChatGPT sign-in was started by another admin or in another browser session; start your own with Continue with ChatGPT",
        ));
    }
    if attempt.opt_time("consumed_at")?.is_some() {
        return Err(error(StatusCode::CONFLICT, "chatgpt_attempt_used", "this ChatGPT sign-in was already used; start again"));
    }
    if attempt.time("expires_at")? <= now {
        return Err(error(
            StatusCode::BAD_REQUEST,
            "chatgpt_attempt_expired",
            "this ChatGPT sign-in expired (10 minutes); start again with Continue with ChatGPT",
        ));
    }
    let attempt_id = attempt.uuid("id")?;
    sqlx::query("UPDATE chatgpt_attempts SET consumed_at=$2 WHERE id=$1 AND consumed_at IS NULL")
        .bind(db::id(attempt_id))
        .bind(db::ts(now))
        .execute(&mut *tx)
        .await?;
    let saved: Option<String> = attempt.try_get("client_id")?;
    let resolved = resolve_callback(&callback, saved.as_deref());
    match &resolved {
        Ok((_, client_id)) => {
            // Saved before the one-time code is spent: a failed exchange must not
            // register another client on the next attempt.
            sqlx::query(
                "INSERT INTO chatgpt_registrations(client_id,created_at,updated_at) VALUES($1,$2,$2)
                 ON CONFLICT(client_id) DO UPDATE SET updated_at=excluded.updated_at",
            )
            .bind(client_id)
            .bind(db::ts(now))
            .execute(&mut *tx)
            .await?;
        }
        Err(_) if callback.error.as_deref() == Some("access_denied") => {
            if let Some(saved) = &saved {
                sqlx::query("UPDATE chatgpt_registrations SET plan_declined=1,updated_at=$2 WHERE client_id=$1")
                    .bind(saved)
                    .bind(db::ts(now))
                    .execute(&mut *tx)
                    .await?;
            }
        }
        Err(_) => {}
    }
    tx.commit().await?;
    let (code, client_id) = resolved?;
    let verifier = integrations::open(&state, &attempt_aad(attempt_id), &attempt.try_get::<String, _>("verifier_ciphertext")?)?;
    let redirect_uri: String = attempt.try_get("redirect_uri")?;
    let nonce_hash: String = attempt.try_get("nonce_hash")?;

    // No transaction is held during the exchange and verification.
    let provider = discovery(&state).await?;
    let response = token_request(
        &provider.token_endpoint,
        &[
            ("grant_type", "authorization_code"),
            ("client_id", &client_id),
            ("code", &code),
            ("code_verifier", &verifier),
            ("redirect_uri", &redirect_uri),
            ("resource", RESOURCE),
        ],
    )
    .await
    .map_err(|failure| match failure {
        TokenFailure::Refused(code) if code == "invalid_grant" => error(
            StatusCode::BAD_REQUEST,
            "chatgpt_code_rejected",
            "ChatGPT did not accept this sign-in code (expired or already used); start again with Continue with ChatGPT",
        ),
        TokenFailure::Refused(code) if code == "invalid_client" => error(
            StatusCode::BAD_REQUEST,
            "chatgpt_client_rejected",
            "ChatGPT rejected the saved app registration; start again and choose Use a different ChatGPT account",
        ),
        TokenFailure::Refused(code) => error(
            StatusCode::BAD_GATEWAY,
            "chatgpt_exchange_failed",
            format!("ChatGPT refused the sign-in ({code}); start again"),
        ),
        TokenFailure::Unavailable => unavailable("ChatGPT could not be reached to finish signing in; start again shortly"),
    })?;
    let invalid_response = || unavailable("ChatGPT returned incomplete credentials; start again");
    let Some((grant, id_token)) = grant(&response, None).and_then(|grant| grant.id_token.clone().map(|id_token| (grant, id_token)))
    else {
        // Nothing is kept: end whatever renewable session was issued.
        if let Some(refresh_token) = response["refresh_token"].as_str().filter(|token| !token.is_empty()) {
            revoke_remote(&state, &client_id, refresh_token).await;
        }
        return Err(invalid_response());
    };
    let identity = match verify_id_token(&provider, &id_token, &client_id, Some(&nonce_hash), db::now()).await {
        Ok(identity) => identity,
        Err(failure) => {
            revoke_remote(&state, &client_id, &grant.refresh_token).await;
            return Err(match failure {
                IdentityFailure::Invalid => error(
                    StatusCode::BAD_REQUEST,
                    "chatgpt_identity_invalid",
                    "the ChatGPT identity could not be verified, so nothing was connected; start again",
                ),
                IdentityFailure::Unavailable => {
                    unavailable("ChatGPT identity verification is temporarily unavailable; nothing was connected, start again shortly")
                }
            });
        }
    };
    let registered_subject: Option<String> =
        sqlx::query_scalar("SELECT subject FROM chatgpt_registrations WHERE client_id=$1").bind(&client_id).fetch_one(&state.db.reader).await?;
    if registered_subject.as_deref().is_some_and(|subject| subject != identity.subject) {
        revoke_remote(&state, &client_id, &grant.refresh_token).await;
        return Err(error(
            StatusCode::CONFLICT,
            "chatgpt_account_mismatch",
            "a different ChatGPT account signed in than the one this registration belongs to; sign in with that account, or start again with Use a different ChatGPT account",
        ));
    }
    if !grant.scopes.iter().any(|scope| scope == PLAN_SCOPE) {
        // The sign-in is valid but plan usage was not allowed: keep the registration (the
        // next sign-in asks for consent again), store no connection.
        let mut tx = principal.write(&state).await?;
        record_identity(&mut tx, &client_id, &identity, true).await?;
        tx.commit().await?;
        revoke_remote(&state, &client_id, &grant.refresh_token).await;
        return Err(error(
            StatusCode::BAD_REQUEST,
            "chatgpt_plan_not_allowed",
            "ChatGPT plan usage wasn't allowed for this sign-in, so nothing was connected. Continue with ChatGPT again and allow plan usage, or connect an OpenAI API key instead.",
        ));
    }
    let models = fetch_models(&state, &grant.access_token).await.unwrap_or_default();
    let id = Uuid::new_v4();
    let tokens = Tokens { access_token: grant.access_token, refresh_token: grant.refresh_token, pending_id_token: None };
    let ciphertext = integrations::encrypt_secret(&state, id, KIND, &serde_json::to_string(&tokens)?)?;
    let metadata = json!({
        "funding": "chatgpt_plan",
        "status": "connected",
        "issuer": provider.issuer,
        "client_id": client_id,
        "subject": identity.subject,
        "email": identity.email,
        "name": identity.name,
        "scopes": grant.scopes,
        "expires_at": grant.expires_at,
        "earliest_refresh_at": grant.earliest_refresh_at,
        "connected_at": now,
        "refreshed_at": null,
        "models": models,
        "manage_usage_url": starkbot_agent::CHATGPT_MANAGE_USAGE_URL,
    });
    // The administrator's authority is re-checked inside the write transaction. The
    // refresh lock keeps a refresh from rotating the replaced connection's tokens.
    let single_flight = REFRESH.lock().await;
    let mut tx = principal.write(&state).await?;
    record_identity(&mut tx, &client_id, &identity, false).await?;
    let replaced = sqlx::query("SELECT * FROM integrations WHERE kind='chatgpt' AND revoked_at IS NULL").fetch_all(&mut *tx).await?;
    let mut discarded = Vec::new();
    for previous in &replaced {
        let client_id = previous.try_get::<Value, _>("metadata")?["client_id"].as_str().unwrap_or_default().to_owned();
        let tokens: Tokens = integrations::decrypt_secret(&state, previous)
            .ok()
            .and_then(|secret| serde_json::from_str(&secret).ok())
            .unwrap_or_default();
        if !client_id.is_empty() && !tokens.refresh_token.is_empty() {
            discarded.push((client_id, tokens.refresh_token));
        }
    }
    sqlx::query("UPDATE integrations SET revoked_at=$1,version=version+1,secret_ciphertext='' WHERE kind='chatgpt' AND revoked_at IS NULL")
        .bind(db::ts(db::now()))
        .execute(&mut *tx)
        .await?;
    for previous in &replaced {
        integrations::emit_instance(&mut tx, "integration.revoked", json!({"id":previous.try_get::<String, _>("id")?})).await?;
    }
    let row = sqlx::query(&format!(
        "INSERT INTO integrations(id,kind,name,secret_ciphertext,metadata,created_by,created_at) VALUES($1,$2,'ChatGPT plan',$3,$4,$5,$6) RETURNING {}",
        integrations::CONNECTION_COLUMNS
    ))
    .bind(db::id(id))
    .bind(KIND)
    .bind(ciphertext)
    .bind(metadata)
    .bind(db::id(principal.user_id))
    .bind(db::ts(db::now()))
    .fetch_one(&mut *tx)
    .await?;
    let view = integrations::connection_view(&row)?;
    integrations::emit_instance(&mut tx, "integration.created", view.clone()).await?;
    tx.commit().await?;
    drop(single_flight);
    // The replaced connection's renewable session is ended at OpenAI as well.
    revoke_discarded(&state, discarded).await;
    Ok((StatusCode::CREATED, Json(view)))
}

/// `(code, issued client id)` of a callback; OAuth errors (after the state checked out)
/// and incomplete registrations are refusals.
fn resolve_callback(callback: &Callback, saved: Option<&str>) -> ApiResult<(String, String)> {
    if let Some(code) = &callback.error {
        return Err(if code == "access_denied" {
            error(
                StatusCode::BAD_REQUEST,
                "chatgpt_access_denied",
                "ChatGPT sign-in was cancelled or permission was declined, so nothing was connected. Continue with ChatGPT again when ready, or connect an OpenAI API key instead.",
            )
        } else {
            let code = error_code(&json!({"error":code})).unwrap_or_else(|| "unknown_error".into());
            error(StatusCode::BAD_REQUEST, "chatgpt_authorization_failed", format!("ChatGPT sign-in failed ({code}); start again"))
        });
    }
    let incomplete = || {
        error(
            StatusCode::BAD_REQUEST,
            "chatgpt_registration_incomplete",
            "ChatGPT did not complete the app registration (the address has no code or issued client_id); start again",
        )
    };
    let code = callback.code.clone().filter(|code| code.len() <= 4096).ok_or_else(incomplete)?;
    let client_id = match (saved, callback.client_id.as_deref()) {
        (Some(saved), None) => saved.to_owned(),
        (Some(saved), Some(returned)) if returned == saved => saved.to_owned(),
        (Some(_), Some(_)) => {
            return Err(error(
                StatusCode::BAD_REQUEST,
                "chatgpt_registration_mismatch",
                "ChatGPT returned a different app registration than the saved one; nothing was changed, start again",
            ));
        }
        (None, Some(returned)) if valid_client_id(returned) => returned.to_owned(),
        (None, _) => return Err(incomplete()),
    };
    Ok((code, client_id))
}

async fn record_identity(tx: &mut SqliteConnection, client_id: &str, identity: &Identity, declined: bool) -> ApiResult<()> {
    sqlx::query("UPDATE chatgpt_registrations SET subject=$2,email=$3,plan_declined=$4,updated_at=$5 WHERE client_id=$1")
        .bind(client_id)
        .bind(&identity.subject)
        .bind(&identity.email)
        .bind(declined)
        .bind(db::ts(db::now()))
        .execute(&mut *tx)
        .await?;
    Ok(())
}

fn ensure_usable(metadata: &Value) -> ApiResult<()> {
    if metadata["status"] == "connected" { Ok(()) } else { Err(needs_reconnect()) }
}

/// The tokens a run on this connection row (`secret` = its decrypted ciphertext) may
/// see in transit, for the redaction set; refuses a connection waiting for re-connection.
pub(crate) fn usable_tokens(row: &SqliteRow, secret: &str) -> ApiResult<Vec<String>> {
    ensure_usable(&row.try_get::<Value, _>("metadata")?)?;
    let tokens: Tokens = serde_json::from_str(secret)?;
    Ok([tokens.access_token, tokens.refresh_token]
        .into_iter()
        .chain(tokens.pending_id_token)
        .filter(|token| !token.is_empty())
        .collect())
}

fn replaced() -> ApiError {
    ApiError::precondition("the ChatGPT plan connection was disconnected or replaced; runs never switch to another connection")
}

async fn live_row(state: &AppState, id: Uuid, version: i64) -> ApiResult<SqliteRow> {
    sqlx::query("SELECT * FROM integrations WHERE id=$1 AND version=$2 AND kind='chatgpt' AND revoked_at IS NULL")
        .bind(db::id(id))
        .bind(version)
        .fetch_optional(&state.db.reader)
        .await?
        .ok_or_else(replaced)
}

/// Re-encrypts the connection's tokens at its unchanged version (pinned runs continue).
/// Waits for the single writer with its own bounded retry: rotated tokens are the only
/// valid ones. `false` when the connection was disconnected or replaced meanwhile.
async fn store_tokens(state: &AppState, id: Uuid, version: i64, tokens: &Tokens, fields: &[(&str, Value)]) -> ApiResult<bool> {
    let ciphertext = integrations::encrypt_secret_at(state, id, KIND, version, &serde_json::to_string(tokens)?)?;
    let mut metadata = String::from("metadata");
    for (index, _) in fields.iter().enumerate() {
        metadata = format!("json_set({metadata},${},json(${}))", 4 + index * 2, 5 + index * 2);
    }
    let sql = format!("UPDATE integrations SET secret_ciphertext=$3,metadata={metadata} WHERE id=$1 AND version=$2 AND revoked_at IS NULL");
    let mut attempt = 1;
    loop {
        let stored = async {
            let mut query = sqlx::query(&sql).bind(db::id(id)).bind(version).bind(&ciphertext);
            for (field, value) in fields {
                query = query.bind(format!("$.{field}")).bind(value.to_string());
            }
            let mut tx = state.db.write().await?;
            let changed = query.execute(&mut *tx).await?.rows_affected();
            tx.commit().await?;
            Ok::<_, sqlx::Error>(changed > 0)
        }
        .await;
        match stored {
            Ok(stored) => return Ok(stored),
            Err(error) if attempt < STORE_ATTEMPTS => {
                tracing::warn!(connection = %id, attempt, %error, "storing ChatGPT plan tokens failed; retrying");
                tokio::time::sleep(Duration::from_millis(250 * u64::from(attempt))).await;
                attempt += 1;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

/// Marks the connection as needing re-connection: its unusable tokens are cleared, the
/// row (client id, account) stays, and admins see the status. A still-valid renewable
/// session being discarded (`(client_id, refresh_token)`) is revoked at OpenAI first.
async fn mark_needs_reconnect(state: &AppState, id: Uuid, version: i64, reason: &str, discarded: Option<(&str, &str)>) -> ApiResult<()> {
    if let Some((client_id, refresh_token)) = discarded.filter(|(_, token)| !token.is_empty())
        && !revoke_remote(state, client_id, refresh_token).await
    {
        tracing::warn!(connection = %id, "a discarded ChatGPT plan session was not confirmed revoked at OpenAI");
    }
    let marked = store_tokens(
        state,
        id,
        version,
        &Tokens::default(),
        &[("status", json!("needs_reconnect")), ("status_reason", json!(reason)), ("status_changed_at", json!(db::now()))],
    )
    .await?;
    if !marked {
        return Ok(());
    }
    let mut tx = state.db.write().await?;
    if let Some(row) = sqlx::query(&format!("SELECT {} FROM integrations WHERE id=$1", integrations::CONNECTION_COLUMNS))
        .bind(db::id(id))
        .fetch_optional(&mut *tx)
        .await?
    {
        integrations::emit_instance(&mut tx, "integration.updated", integrations::connection_view(&row)?).await?;
    }
    tx.commit().await?;
    tracing::warn!(connection = %id, reason, "ChatGPT plan connection needs re-connection");
    Ok(())
}

/// A current access token of connection `(id, version)`, refreshed when it expires within
/// two minutes. One refresh at a time; the rotated tokens are stored before use.
///
/// The work runs in a detached task: a refresh that started finishes and stores the
/// rotated tokens even when every caller is cancelled (a stopped run, a closed request),
/// since OpenAI has already spent the previous refresh token. Concurrent callers queue on
/// the refresh lock and then read the stored result, so they share one refresh.
pub async fn access_token(state: &AppState, id: Uuid, version: i64) -> ApiResult<String> {
    let state = state.clone();
    tokio::spawn(async move { current_token(&state, id, version).await })
        .await
        .map_err(|_| ApiError::unavailable("the ChatGPT plan connection could not be renewed; try again shortly"))?
}

async fn current_token(state: &AppState, id: Uuid, version: i64) -> ApiResult<String> {
    let _single_flight = REFRESH.lock().await;
    let row = live_row(state, id, version).await?;
    let metadata: Value = row.try_get("metadata")?;
    ensure_usable(&metadata)?;
    let mut tokens: Tokens = serde_json::from_str(&integrations::decrypt_secret(state, &row)?)?;
    let client_id = metadata["client_id"].as_str().unwrap_or_default().to_owned();
    let subject = metadata["subject"].as_str().unwrap_or_default().to_owned();
    if let Some(pending) = tokens.pending_id_token.clone() {
        let received = metadata["refreshed_at"].as_str().and_then(|t| DateTime::parse_from_rfc3339(t).ok()).map(|t| t.with_timezone(&Utc));
        let refresh_token = tokens.refresh_token.clone();
        check_refreshed_identity(state, id, version, &pending, &client_id, &subject, &refresh_token, received.unwrap_or_else(db::now)).await?;
        tokens.pending_id_token = None;
        if !store_tokens(state, id, version, &tokens, &[]).await? {
            return Err(replaced());
        }
    }
    let time = |field: &str| metadata[field].as_str().and_then(|t| DateTime::parse_from_rfc3339(t).ok()).map(|t| t.with_timezone(&Utc));
    let expires_at = time("expires_at").unwrap_or_else(db::now);
    let now = db::now();
    if expires_at > now + REFRESH_MARGIN {
        return Ok(tokens.access_token);
    }
    if time("earliest_refresh_at").is_some_and(|earliest| earliest > now) {
        return if expires_at > now {
            Ok(tokens.access_token)
        } else {
            Err(ApiError::unavailable("the ChatGPT plan connection cannot refresh yet; try again shortly"))
        };
    }
    let provider = discovery(state).await?;
    let previous: Vec<String> = serde_json::from_value(metadata["scopes"].clone()).unwrap_or_default();
    let response = token_request(
        &provider.token_endpoint,
        &[
            ("grant_type", "refresh_token"),
            ("client_id", &client_id),
            ("refresh_token", &tokens.refresh_token),
            ("resource", RESOURCE),
        ],
    )
    .await;
    let response = match response {
        Ok(response) => response,
        // The refresh token is already unusable: nothing to revoke.
        Err(TokenFailure::Refused(code)) if REAUTH_CODES.contains(&code.as_str()) || code == "invalid_client" => {
            mark_needs_reconnect(state, id, version, &format!("refresh refused ({code})"), None).await?;
            return Err(needs_reconnect());
        }
        Err(TokenFailure::Refused(code)) => {
            tracing::warn!(connection = %id, code, "ChatGPT plan token refresh refused");
            return Err(ApiError::unavailable(format!("ChatGPT refused to renew the plan connection ({code}); try again shortly")));
        }
        // Temporary failures keep the credentials.
        Err(TokenFailure::Unavailable) => return Err(ApiError::unavailable("ChatGPT could not be reached to renew the plan connection; try again shortly")),
    };
    let Some(grant) = grant(&response, Some(&previous)) else {
        // End the session: the returned refresh token when there is one, else the old.
        let discarded = response["refresh_token"].as_str().filter(|token| !token.is_empty()).unwrap_or(&tokens.refresh_token);
        mark_needs_reconnect(state, id, version, "refresh returned incomplete credentials", Some((&client_id, discarded))).await?;
        return Err(needs_reconnect());
    };
    let refreshed = Tokens {
        access_token: grant.access_token.clone(),
        refresh_token: grant.refresh_token,
        pending_id_token: grant.id_token.clone(),
    };
    let received = db::now();
    // Stored before anything else can fail: the old refresh token is now spent.
    let stored = store_tokens(
        state,
        id,
        version,
        &refreshed,
        &[
            ("expires_at", json!(grant.expires_at)),
            ("earliest_refresh_at", json!(grant.earliest_refresh_at)),
            ("scopes", json!(grant.scopes)),
            ("refreshed_at", json!(received)),
        ],
    )
    .await?;
    if !stored {
        // Disconnected or replaced meanwhile: the new tokens are never handed out.
        revoke_remote(state, &client_id, &refreshed.refresh_token).await;
        return Err(replaced());
    }
    if !grant.scopes.iter().any(|scope| scope == PLAN_SCOPE) {
        mark_needs_reconnect(state, id, version, "plan usage is no longer granted", Some((&client_id, &refreshed.refresh_token))).await?;
        return Err(needs_reconnect());
    }
    if let Some(id_token) = grant.id_token {
        check_refreshed_identity(state, id, version, &id_token, &client_id, &subject, &refreshed.refresh_token, received).await?;
        if !store_tokens(state, id, version, &Tokens { pending_id_token: None, ..refreshed }, &[]).await? {
            return Err(replaced());
        }
    }
    Ok(grant.access_token)
}

/// A refreshed ID token must verify and name the connection's account; otherwise the
/// connection's renewable session (`refresh_token`) is ended and it needs re-connection.
#[allow(clippy::too_many_arguments)]
async fn check_refreshed_identity(
    state: &AppState,
    id: Uuid,
    version: i64,
    id_token: &str,
    client_id: &str,
    subject: &str,
    refresh_token: &str,
    received: DateTime<Utc>,
) -> ApiResult<()> {
    let provider = discovery(state).await?;
    match verify_id_token(&provider, id_token, client_id, None, received).await {
        Ok(identity) if identity.subject == subject => Ok(()),
        Ok(_) => {
            mark_needs_reconnect(state, id, version, "the renewed identity is a different ChatGPT account", Some((client_id, refresh_token))).await?;
            Err(needs_reconnect())
        }
        Err(IdentityFailure::Invalid) => {
            mark_needs_reconnect(state, id, version, "the renewed identity could not be verified", Some((client_id, refresh_token))).await?;
            Err(needs_reconnect())
        }
        Err(IdentityFailure::Unavailable) => {
            Err(ApiError::unavailable("ChatGPT identity verification is temporarily unavailable; the connection was kept, try again shortly"))
        }
    }
}

/// Disconnect (sign out): revoke the renewable session at OpenAI, then revoke the
/// connection and clear its tokens. The registration (client id) and host id are kept
/// for a later sign-in. When OpenAI does not confirm, the local sign-out still happens
/// and the 200 body says to disconnect the app in ChatGPT Settings.
pub async fn disconnect(state: &AppState, principal: &Principal, id: Uuid) -> ApiResult<Response> {
    principal.admin()?;
    let _single_flight = REFRESH.lock().await;
    let row = sqlx::query("SELECT * FROM integrations WHERE id=$1 AND kind='chatgpt' AND revoked_at IS NULL")
        .bind(db::id(id))
        .fetch_optional(&state.db.reader)
        .await?
        .ok_or_else(ApiError::not_found)?;
    let version: i64 = row.try_get("version")?;
    let metadata: Value = row.try_get("metadata")?;
    let tokens: Tokens = integrations::decrypt_secret(state, &row)
        .ok()
        .and_then(|secret| serde_json::from_str(&secret).ok())
        .unwrap_or_default();
    let confirmed = tokens.refresh_token.is_empty()
        || revoke_remote(state, metadata["client_id"].as_str().unwrap_or_default(), &tokens.refresh_token).await;
    let mut tx = principal.write(state).await?;
    let changed = sqlx::query(
        "UPDATE integrations SET revoked_at=$3,version=version+1,secret_ciphertext='' WHERE id=$1 AND version=$2 AND revoked_at IS NULL",
    )
    .bind(db::id(id))
    .bind(version)
    .bind(db::ts(db::now()))
    .execute(&mut *tx)
    .await?;
    if changed.rows_affected() == 0 {
        return Err(ApiError::not_found());
    }
    integrations::emit_instance(&mut tx, "integration.revoked", json!({"id":id})).await?;
    tx.commit().await?;
    if confirmed {
        Ok(StatusCode::NO_CONTENT.into_response())
    } else {
        tracing::warn!(connection = %id, "ChatGPT plan disconnected locally; remote revocation not confirmed");
        Ok(Json(json!({
            "remote_revocation": "unconfirmed",
            "message": "Disconnected here, but OpenAI did not confirm ending the session. Disconnect starkbot in ChatGPT Settings to be sure.",
        }))
        .into_response())
    }
}

const NOT_CONNECTED: &str = "Not connected: an admin can use Continue with ChatGPT in Admin → Connections.";
const NEEDS_RECONNECT: &str = "The ChatGPT plan connection needs re-connection. An admin must use Continue with ChatGPT again.";
const NO_MODELS: &str = "Your ChatGPT plan offers no models to this app.";

/// The ChatGPT plan's catalog entry, always listed: its account's model list (cached five
/// minutes; the last list seen when it cannot be fetched). Not usable (`configured:
/// false`, with a notice) when not connected, waiting for re-connection, or offering no
/// models.
pub async fn catalog_entry(state: &AppState) -> ApiResult<PlanModels> {
    let unusable = |models: Vec<ModelChoice>, notice: &str| PlanModels { configured: false, models, notice: Some(notice.into()) };
    let Some(row) = sqlx::query("SELECT id,version,metadata FROM integrations WHERE kind='chatgpt' AND revoked_at IS NULL")
        .fetch_optional(&state.db.reader)
        .await?
    else {
        return Ok(unusable(Vec::new(), NOT_CONNECTED));
    };
    let (id, version): (Uuid, i64) = (row.uuid("id")?, row.try_get("version")?);
    let metadata: Value = row.try_get("metadata")?;
    let snapshot: Vec<ModelChoice> = metadata["models"]
        .as_array()
        .map(|models| {
            models
                .iter()
                .filter_map(|m| Some(ModelChoice { id: m["id"].as_str()?.into(), name: m["name"].as_str()?.into() }))
                .collect()
        })
        .unwrap_or_default();
    if ensure_usable(&metadata).is_err() {
        return Ok(unusable(snapshot, NEEDS_RECONNECT));
    }
    let listed = |models: Vec<ModelChoice>| {
        if models.is_empty() { unusable(models, NO_MODELS) } else { PlanModels { configured: true, models, notice: None } }
    };
    let cached = MODELS
        .lock()
        .expect("model cache lock")
        .as_ref()
        .filter(|(cid, cversion, at, _)| *cid == id && *cversion == version && at.elapsed() < MODELS_TTL)
        .map(|(_, _, _, models)| models.clone());
    if let Some(models) = cached {
        return Ok(listed(models));
    }
    let fetched = match access_token(state, id, version).await {
        Ok(token) => fetch_models(state, &token).await,
        Err(error) => Err(error.2),
    };
    match fetched {
        Ok(models) => {
            *MODELS.lock().expect("model cache lock") = Some((id, version, Instant::now(), models.clone()));
            if models != snapshot {
                let mut tx = state.db.write().await?;
                sqlx::query("UPDATE integrations SET metadata=json_set(metadata,'$.models',json($3)) WHERE id=$1 AND version=$2 AND revoked_at IS NULL")
                    .bind(db::id(id))
                    .bind(version)
                    .bind(serde_json::to_string(&models)?)
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await?;
            }
            Ok(listed(models))
        }
        Err(notice) => {
            let usable = sqlx::query_scalar::<_, Value>("SELECT metadata FROM integrations WHERE id=$1 AND version=$2 AND revoked_at IS NULL")
                .bind(db::id(id))
                .bind(version)
                .fetch_optional(&state.db.reader)
                .await?
                .is_some_and(|metadata| ensure_usable(&metadata).is_ok());
            Ok(PlanModels { configured: usable && !snapshot.is_empty(), models: snapshot, notice: Some(notice) })
        }
    }
}

/// The default model of a new session when the ChatGPT plan is connected and usable: the
/// first model of its last listed catalog. No network request.
pub async fn default_model(state: &AppState) -> ApiResult<Option<String>> {
    let metadata: Option<Value> = sqlx::query_scalar("SELECT metadata FROM integrations WHERE kind='chatgpt' AND revoked_at IS NULL")
        .fetch_optional(&state.db.reader)
        .await?;
    Ok(metadata
        .filter(|metadata| ensure_usable(metadata).is_ok())
        .and_then(|metadata| metadata["models"][0]["id"].as_str().map(str::to_owned)))
}

/// The provider configuration of a run on the pinned ChatGPT plan connection
/// (`Config::chatgpt_connection`, set by `integrations::state_for_run`).
pub fn provider(state: &AppState, model: &str) -> anyhow::Result<starkbot_agent::ProviderConfig> {
    let connection = state
        .config
        .chatgpt_connection
        .ok_or_else(|| anyhow::anyhow!("the ChatGPT plan connection is not configured for this run"))?;
    Ok(starkbot_agent::ProviderConfig {
        provider: KIND.into(),
        model: model.into(),
        api_key: String::new(),
        bearer: Some(Arc::new(RunToken { state: state.clone(), connection })),
        base_url: state.config.chatgpt_api_base_url.clone(),
        max_output_tokens: 8192,
    })
}

/// The pinned connection's access token, refreshed as needed, for each provider request.
struct RunToken {
    state: AppState,
    connection: (Uuid, i64),
}
#[async_trait::async_trait]
impl starkbot_agent::BearerSource for RunToken {
    async fn bearer(&self) -> anyhow::Result<String> {
        access_token(&self.state, self.connection.0, self.connection.1).await.map_err(|error| anyhow::anyhow!(error.2))
    }
    /// Reasoning is replayed only to the connection that produced it.
    fn account(&self) -> Option<String> {
        Some(self.connection.0.to_string())
    }
}
