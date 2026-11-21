use crate::{
    AppState,
    auth::{self, ApiError, ApiResult, Identity},
};
use axum::{
    Json, Router,
    extract::{Query, State},
    http::{HeaderMap, header},
    response::{IntoResponse, Redirect, Response},
    routing::{get, post},
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use rand::RngCore;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::Row;
use uuid::Uuid;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/auth/google/start", get(google_start))
        .route("/auth/google/callback", get(google_callback))
        .route("/auth/logout", post(logout))
        .route("/api/v2/me", get(me))
        .route("/api/v2/auth/csrf", get(csrf))
        .route("/api/v2/auth/sessions", get(sessions))
        .route(
            "/api/v2/auth/sessions/{id}",
            axum::routing::delete(revoke_session),
        )
        .route(
            "/api/v2/auth/sessions/revoke-all",
            post(revoke_all_sessions),
        )
        .route("/api/v2/device/start", post(device_start))
        .route("/api/v2/device/poll", post(device_poll))
        .route("/api/v2/device/approve", post(device_approve))
        .layer(axum::middleware::map_response(auth::private_response))
}
pub fn random_token() -> String {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}
pub fn new_key() -> String {
    format!("sbe_{}", random_token())
}
fn cookie_value(state: &AppState, name: &str, value: &str, seconds: i64) -> String {
    format!(
        "{name}={value}; Path=/; HttpOnly; SameSite=Lax; Max-Age={seconds}{}",
        if state.config.secure_cookies {
            "; Secure"
        } else {
            ""
        }
    )
}
fn read_cookie(headers: &HeaderMap, name: &str) -> Option<String> {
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
fn configured(state: &AppState) -> ApiResult<(&str, &str)> {
    Ok((
        state
            .config
            .google_client_id
            .as_deref()
            .ok_or_else(|| ApiError::unavailable("GOOGLE_CLIENT_ID is not configured"))?,
        state
            .config
            .google_client_secret
            .as_deref()
            .ok_or_else(|| ApiError::unavailable("GOOGLE_CLIENT_SECRET is not configured"))?,
    ))
}
#[derive(Deserialize)]
struct LoginStart {
    return_to: Option<String>,
}
fn safe_return_path(input: &str) -> ApiResult<String> {
    if input.len() > 2048
        || !input.starts_with('/')
        || input.starts_with("//")
        || input.contains('\\')
        || input.chars().any(char::is_control)
    {
        return Err(ApiError::bad(
            "return_to must be a same-origin application path",
        ));
    }
    let base = reqwest::Url::parse("https://starkbot.invalid")
        .map_err(|_| ApiError::bad("invalid return path"))?;
    let url = base
        .join(input)
        .map_err(|_| ApiError::bad("invalid return path"))?;
    if url.origin() != base.origin() {
        return Err(ApiError::bad(
            "return_to must be a same-origin application path",
        ));
    }
    Ok(url
        .as_str()
        .strip_prefix("https://starkbot.invalid")
        .ok_or_else(|| ApiError::bad("invalid return path"))?
        .to_owned())
}
/// Starts Google authorization code login with browser-bound state, PKCE S256 and nonce.
#[utoipa::path(get,path="/auth/google/start",params(("return_to"=Option<String>,Query,description="Same-origin application path")),responses((status=307,description="Redirect to Google; HttpOnly SameSite=Lax OAuth cookie"),(status=503,description="Google configuration missing")),tag="Identity")]
async fn google_start(
    State(state): State<AppState>,
    Query(input): Query<LoginStart>,
) -> ApiResult<Response> {
    let (client, _) = configured(&state)?;
    let return_to = safe_return_path(input.return_to.as_deref().unwrap_or("/"))?;
    let state_token = random_token();
    let browser = random_token();
    let verifier = random_token();
    let nonce = random_token();
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    sqlx::query("INSERT INTO oauth_attempts(state_hash,browser_hash,verifier,nonce,return_to,expires_at) VALUES($1,$2,$3,$4,$5,now()+interval '10 minutes')").bind(auth::key_hash(&state_token)).bind(auth::key_hash(&browser)).bind(verifier).bind(nonce.clone()).bind(return_to).execute(state.pool()?).await?;
    let mut url = reqwest::Url::parse("https://accounts.google.com/o/oauth2/v2/auth")
        .map_err(|_| ApiError::unavailable("identity provider unavailable"))?;
    url.query_pairs_mut().extend_pairs([
        ("client_id", client),
        (
            "redirect_uri",
            &format!(
                "{}/auth/google/callback",
                state.config.public_url.trim_end_matches('/')
            ),
        ),
        ("response_type", "code"),
        ("scope", "openid email profile"),
        ("state", &state_token),
        ("nonce", &nonce),
        ("code_challenge", &challenge),
        ("code_challenge_method", "S256"),
        ("prompt", "select_account"),
    ]);
    let mut response = Redirect::temporary(url.as_str()).into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        cookie_value(&state, "starkbot_oauth", &browser, 600)
            .parse()
            .map_err(|_| ApiError::unavailable("cookie configuration invalid"))?,
    );
    Ok(response)
}
#[derive(Deserialize)]
struct Callback {
    state: Option<String>,
    code: Option<String>,
    error: Option<String>,
}
#[derive(Deserialize)]
struct GoogleClaims {
    sub: String,
    email: String,
    email_verified: bool,
    name: Option<String>,
    picture: Option<String>,
    nonce: String,
    exp: u64,
    iss: String,
    aud: Value,
    azp: Option<String>,
}

// The callback and security tests use this same verifier. Trust roots and algorithms
// are fixed here; callers cannot override issuer, disable signature checks, or relax claims.
fn verify_google_id_token(
    jwt: &str,
    jwks: &jsonwebtoken::jwk::JwkSet,
    client: &str,
    nonce: &str,
) -> ApiResult<GoogleClaims> {
    let header =
        jsonwebtoken::decode_header(jwt).map_err(|_| ApiError::bad("invalid identity token"))?;
    if header.alg != jsonwebtoken::Algorithm::RS256 {
        return Err(ApiError::bad("invalid identity signature"));
    }
    let jwk = header
        .kid
        .as_deref()
        .and_then(|kid| jwks.find(kid))
        .ok_or_else(|| ApiError::bad("unknown identity signing key"))?;
    let key = jsonwebtoken::DecodingKey::from_jwk(jwk)
        .map_err(|_| ApiError::bad("invalid identity signing key"))?;
    let mut validation = jsonwebtoken::Validation::new(jsonwebtoken::Algorithm::RS256);
    validation.set_audience(&[client]);
    validation.set_issuer(&["https://accounts.google.com", "accounts.google.com"]);
    validation.leeway = 30;
    let claims = jsonwebtoken::decode::<GoogleClaims>(jwt, &key, &validation)
        .map_err(|_| ApiError::bad("identity token verification failed"))?
        .claims;
    if !claims.email_verified
        || claims.sub.is_empty()
        || claims.sub.len() > 255
        || claims.email.is_empty()
        || claims.email.len() > 320
        || claims.nonce != nonce
        || claims.azp.as_deref().is_some_and(|party| party != client)
        || claims
            .aud
            .as_array()
            .is_some_and(|aud| aud.len() > 1 && claims.azp.is_none())
    {
        return Err(ApiError::bad("identity claims could not be verified"));
    }
    let _ = (&claims.exp, &claims.iss);
    Ok(claims)
}
/// Consumes a one-use login attempt and verifies Google's RS256 ID token issuer, audience, expiry and nonce.
#[utoipa::path(get,path="/auth/google/callback",params(("state"=String,Query),("code"=String,Query)),responses((status=303,description="Opaque HttpOnly session cookie; redirect home"),(status=400,description="Authorization not verified")),tag="Identity")]
async fn google_callback(
    State(state): State<AppState>,
    headers: HeaderMap,
    Query(input): Query<Callback>,
) -> ApiResult<Response> {
    let (client, secret) = configured(&state)?;
    let browser = read_cookie(&headers, "starkbot_oauth")
        .ok_or_else(|| ApiError::bad("login attempt expired; start again"))?;
    let state_token = input
        .state
        .as_deref()
        .filter(|s| s.len() <= 256)
        .ok_or_else(|| ApiError::bad("invalid login response"))?;
    let attempt=sqlx::query("DELETE FROM oauth_attempts WHERE state_hash=$1 AND browser_hash=$2 AND expires_at>now() RETURNING verifier,nonce,return_to").bind(auth::key_hash(state_token)).bind(auth::key_hash(&browser)).fetch_optional(state.pool()?).await?.ok_or_else(||ApiError::bad("login attempt expired; start again"))?;
    let return_to = safe_return_path(&attempt.try_get::<String, _>("return_to")?)?;
    if input.error.is_some() {
        return Err(ApiError::bad("Google authorization was not completed"));
    }
    let code = input
        .code
        .filter(|v| v.len() <= 8192)
        .ok_or_else(|| ApiError::bad("invalid login response"))?;
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| ApiError::unavailable("identity provider unavailable"))?;
    let token: Value = http
        .post("https://oauth2.googleapis.com/token")
        .form(&[
            ("client_id", client.to_owned()),
            ("client_secret", secret.to_owned()),
            ("code", code),
            ("code_verifier", attempt.try_get::<String, _>("verifier")?),
            ("grant_type", "authorization_code".into()),
            (
                "redirect_uri",
                format!(
                    "{}/auth/google/callback",
                    state.config.public_url.trim_end_matches('/')
                ),
            ),
        ])
        .send()
        .await
        .map_err(|_| ApiError::unavailable("identity provider unavailable"))?
        .error_for_status()
        .map_err(|_| ApiError::bad("Google authorization could not be verified"))?
        .json()
        .await
        .map_err(|_| ApiError::bad("invalid identity response"))?;
    let jwt = token
        .get("id_token")
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::bad("identity token missing"))?;
    let jwks: jsonwebtoken::jwk::JwkSet = http
        .get("https://www.googleapis.com/oauth2/v3/certs")
        .send()
        .await
        .map_err(|_| ApiError::unavailable("identity verification unavailable"))?
        .error_for_status()
        .map_err(|_| ApiError::unavailable("identity verification unavailable"))?
        .json()
        .await
        .map_err(|_| ApiError::unavailable("identity verification unavailable"))?;
    let claims =
        verify_google_id_token(jwt, &jwks, client, &attempt.try_get::<String, _>("nonce")?)?;
    let mut tx = state.pool()?.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
        .bind(&claims.sub)
        .execute(&mut *tx)
        .await?;
    let existing=sqlx::query("SELECT u.id,u.disabled_at FROM external_identities e JOIN users u ON u.id=e.user_id WHERE e.issuer='https://accounts.google.com' AND e.subject=$1").bind(&claims.sub).fetch_optional(&mut *tx).await?;
    let user_id = if let Some(row) = existing {
        if row
            .try_get::<Option<chrono::DateTime<chrono::Utc>>, _>("disabled_at")?
            .is_some()
        {
            return Err(ApiError::forbidden());
        }
        row.try_get("id")?
    } else {
        let id = Uuid::new_v4();
        sqlx::query("INSERT INTO users(id,email,display_name,picture) VALUES($1,$2,$3,$4)")
            .bind(id)
            .bind(claims.email.to_lowercase())
            .bind(claims.name.as_deref().unwrap_or(&claims.email))
            .bind(&claims.picture)
            .execute(&mut *tx)
            .await?;
        sqlx::query("INSERT INTO external_identities(user_id,issuer,subject) VALUES($1,'https://accounts.google.com',$2)").bind(id).bind(&claims.sub).execute(&mut *tx).await?;
        id
    };
    sqlx::query("UPDATE users SET email=$2,display_name=$3,picture=$4 WHERE id=$1")
        .bind(user_id)
        .bind(claims.email.to_lowercase())
        .bind(claims.name.as_deref().unwrap_or(&claims.email))
        .bind(claims.picture)
        .execute(&mut *tx)
        .await?;
    let session = random_token();
    sqlx::query("INSERT INTO auth_sessions(id,user_id,token_hash,csrf_hash,expires_at) VALUES($1,$2,$3,$4,now()+interval '30 days')").bind(Uuid::new_v4()).bind(user_id).bind(auth::key_hash(&session)).bind(auth::key_hash(&auth::csrf_token(&session))).execute(&mut *tx).await?;
    tx.commit().await?;
    let mut response = Redirect::to(&return_to).into_response();
    response.headers_mut().append(
        header::SET_COOKIE,
        cookie_value(&state, "starkbot_session", &session, 30 * 86400)
            .parse()
            .map_err(|_| ApiError::unavailable("cookie configuration invalid"))?,
    );
    response.headers_mut().append(
        header::SET_COOKIE,
        cookie_value(&state, "starkbot_oauth", "", 0)
            .parse()
            .map_err(|_| ApiError::unavailable("cookie configuration invalid"))?,
    );
    Ok(response)
}
/// Revokes the current browser session. Requires starkbot_session cookie and x-csrf-token.
#[utoipa::path(post,path="/auth/logout",responses((status=200,body=Value),(status=403,description="Cookie session and CSRF required")),tag="Identity")]
async fn logout(State(state): State<AppState>, identity: Identity) -> ApiResult<Response> {
    identity.browser()?;
    sqlx::query("UPDATE auth_sessions SET revoked_at=now() WHERE id=$1 AND user_id=$2")
        .bind(identity.credential_id)
        .bind(identity.user_id)
        .execute(state.pool()?)
        .await?;
    let mut response = Json(json!({"logged_out":true})).into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        cookie_value(&state, "starkbot_session", "", 0)
            .parse()
            .map_err(|_| ApiError::unavailable("cookie configuration invalid"))?,
    );
    Ok(response)
}
/// Current Google-linked account and only its active memberships. Bound keys see only their bound organization.
#[utoipa::path(get,path="/api/v2/me",responses((status=200,body=Value),(status=401,description="Session cookie or bound bearer key required")),tag="Identity")]
async fn me(
    State(state): State<AppState>,
    identity: Identity,
    headers: HeaderMap,
) -> ApiResult<Json<Value>> {
    let user = sqlx::query(
        "SELECT id,email,display_name,picture FROM users WHERE id=$1 AND disabled_at IS NULL",
    )
    .bind(identity.user_id)
    .fetch_one(state.pool()?)
    .await?;
    let organizations = crate::orgs::list_for_identity(&state, &identity).await?;
    let mut value = json!({"user":{"id":user.try_get::<Uuid,_>("id")?,"email":user.try_get::<String,_>("email")?,"display_name":user.try_get::<String,_>("display_name")?,"picture":user.try_get::<Option<String>,_>("picture")?},"organizations":organizations});
    if identity.credential_kind == "session" {
        let token = read_cookie(&headers, "starkbot_session").ok_or_else(ApiError::unauthorized)?;
        value["csrf_token"] = json!(auth::csrf_token(&token));
    } else {
        let row = sqlx::query("SELECT org_id FROM starkbot_identity_refresh($1,'api_key')")
            .bind(identity.credential_id)
            .fetch_one(state.pool()?)
            .await?;
        value["org_id"] = json!(row.try_get::<Uuid, _>("org_id")?);
    }
    Ok(Json(value))
}
/// Bootstrap CSRF token for the current browser session. Native bearer requests do not use CSRF.
#[utoipa::path(get,path="/api/v2/auth/csrf",responses((status=200,body=Value)),tag="Identity")]
async fn csrf(identity: Identity, headers: HeaderMap) -> ApiResult<Json<Value>> {
    identity.browser()?;
    let token = read_cookie(&headers, "starkbot_session").ok_or_else(ApiError::unauthorized)?;
    Ok(Json(json!({"csrf_token":auth::csrf_token(&token)})))
}
#[utoipa::path(post,path="/api/v2/device/start",responses((status=200,description="device_code, user_code, verification_uri, expires_in=600 and interval=5",body=Value)),tag="Identity")]
async fn device_start(State(state): State<AppState>) -> ApiResult<Json<Value>> {
    let code = random_token();
    let user_code = random_token()[..12].to_uppercase();
    sqlx::query("INSERT INTO device_authorizations(id,device_hash,user_code_hash,expires_at) VALUES($1,$2,$3,now()+interval '10 minutes')").bind(Uuid::new_v4()).bind(auth::key_hash(&code)).bind(auth::key_hash(&user_code)).execute(state.pool()?).await?;
    Ok(Json(
        json!({"device_code":code,"user_code":user_code,"verification_uri":format!("{}/device",state.config.public_url.trim_end_matches('/')),"expires_in":600,"interval":5}),
    ))
}
#[derive(Deserialize)]
struct DevicePoll {
    device_code: String,
}
#[utoipa::path(post,path="/api/v2/device/poll",request_body=Value,responses((status=200,description="pending, or one-use approved key and org_id",body=Value),(status=429,description="Poll interval exceeded")),tag="Identity")]
async fn device_poll(
    State(state): State<AppState>,
    Json(input): Json<DevicePoll>,
) -> ApiResult<Json<Value>> {
    if input.device_code.len() > 256 {
        return Err(ApiError::bad("invalid device code"));
    }
    let mut tx = state.pool()?.begin().await?;
    let row=sqlx::query("SELECT * FROM device_authorizations WHERE device_hash=$1 AND expires_at>now() AND consumed_at IS NULL FOR UPDATE").bind(auth::key_hash(&input.device_code)).fetch_optional(&mut *tx).await?.ok_or_else(||ApiError::bad("device authorization expired or consumed"))?;
    let id: Uuid = row.try_get("id")?;
    let last: Option<chrono::DateTime<chrono::Utc>> = row.try_get("last_polled_at")?;
    if last.is_some_and(|last| chrono::Utc::now() - last < chrono::Duration::seconds(4)) {
        return Err(ApiError::new(
            axum::http::StatusCode::TOO_MANY_REQUESTS,
            "slow_down",
            "poll no more than every five seconds",
        ));
    }
    sqlx::query("UPDATE device_authorizations SET last_polled_at=now() WHERE id=$1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    let user: Option<Uuid> = row.try_get("approved_by")?;
    let Some(user) = user else {
        tx.commit().await?;
        return Ok(Json(json!({"status":"pending"})));
    };
    let org: Uuid = row.try_get("org_id")?;
    sqlx::query(
        "SELECT set_config('starkbot.org_id',$1,true),set_config('starkbot.user_id',$2,true)",
    )
    .bind(org.to_string())
    .bind(user.to_string())
    .execute(&mut *tx)
    .await?;
    let membership=sqlx::query("SELECT m.id,m.version,m.role FROM memberships m JOIN users u ON u.id=m.user_id WHERE m.org_id=$1 AND m.user_id=$2 AND m.status='active' AND u.disabled_at IS NULL FOR SHARE OF m,u").bind(org).bind(user).fetch_optional(&mut *tx).await?.ok_or_else(ApiError::forbidden)?;
    if membership.try_get::<i64, _>("version")? != row.try_get::<i64, _>("membership_version")? {
        return Err(ApiError::forbidden());
    }
    let scope: String = row.try_get("scope")?;
    crate::orgs::check_key_scope(&membership.try_get::<String, _>("role")?, &scope)?;
    let key = new_key();
    let key_id = Uuid::new_v4();
    sqlx::query("INSERT INTO api_keys(id,name,key_hash,scope,org_id,user_id,membership_id,membership_version,expires_at) VALUES($1,$2,$3,$4,$5,$6,$7,$8,now()+interval '90 days')").bind(key_id).bind(row.try_get::<String,_>("name")?).bind(auth::key_hash(&key)).bind(&scope).bind(org).bind(user).bind(membership.try_get::<Uuid,_>("id")?).bind(membership.try_get::<i64,_>("version")?).execute(&mut *tx).await?;
    sqlx::query("UPDATE device_authorizations SET consumed_at=now(),key_id=$2 WHERE id=$1")
        .bind(id)
        .bind(key_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Json(json!({"status":"approved","key":key,"org_id":org})))
}
#[derive(Deserialize)]
struct DeviceApprove {
    user_code: String,
    org_id: Uuid,
    name: Option<String>,
    scope: Option<String>,
}
/// Browser session and CSRF required. Approves a real organization-bound key for the requesting device.
#[utoipa::path(post,path="/api/v2/device/approve",request_body=Value,responses((status=200,body=Value),(status=403,description="Role or CSRF denied")),tag="Identity")]
async fn device_approve(
    State(state): State<AppState>,
    identity: Identity,
    Json(input): Json<DeviceApprove>,
) -> ApiResult<Json<Value>> {
    identity.browser()?;
    let mut tx = identity.transaction(&state).await?;
    sqlx::query("SELECT set_config('starkbot.org_id',$1,true)")
        .bind(input.org_id.to_string())
        .execute(&mut *tx)
        .await?;
    let membership=sqlx::query("SELECT id,version,role FROM memberships WHERE org_id=$1 AND user_id=$2 AND status='active' FOR SHARE").bind(input.org_id).bind(identity.user_id).fetch_optional(&mut *tx).await?.ok_or_else(ApiError::forbidden)?;
    let scope = input.scope.unwrap_or_else(|| "control".into());
    crate::orgs::check_key_scope(&membership.try_get::<String, _>("role")?, &scope)?;
    let name = input.name.unwrap_or_else(|| "Native device".into());
    if name.trim().is_empty() || name.len() > 100 || input.user_code.len() > 64 {
        return Err(ApiError::bad("invalid device approval"));
    }
    let result=sqlx::query("UPDATE device_authorizations SET approved_by=$2,org_id=$3,membership_version=$4,scope=$5,name=$6 WHERE user_code_hash=$1 AND approved_by IS NULL AND expires_at>now() AND consumed_at IS NULL").bind(auth::key_hash(&input.user_code.trim().to_uppercase())).bind(identity.user_id).bind(input.org_id).bind(membership.try_get::<i64,_>("version")?).bind(scope).bind(name).execute(&mut *tx).await?;
    if result.rows_affected() != 1 {
        return Err(ApiError::bad(
            "device authorization expired or already approved",
        ));
    }
    tx.commit().await?;
    Ok(Json(json!({"approved":true})))
}

#[utoipa::path(get,path="/api/v2/auth/sessions",responses((status=200,body=Value)),tag="Identity")]
async fn sessions(State(state): State<AppState>, identity: Identity) -> ApiResult<Json<Value>> {
    identity.browser()?;
    let mut tx = identity.transaction(&state).await?;
    let rows=sqlx::query("SELECT id,created_at,expires_at,revoked_at FROM auth_sessions WHERE user_id=$1 ORDER BY created_at DESC LIMIT 200").bind(identity.user_id).fetch_all(&mut *tx).await?;
    let values:Result<Vec<_>,sqlx::Error>=rows.into_iter().map(|r|{let id:Uuid=r.try_get("id")?;Ok(json!({"id":id,"created_at":r.try_get::<chrono::DateTime<chrono::Utc>,_>("created_at")?,"expires_at":r.try_get::<chrono::DateTime<chrono::Utc>,_>("expires_at")?,"revoked_at":r.try_get::<Option<chrono::DateTime<chrono::Utc>>,_>("revoked_at")?,"current":id==identity.credential_id}))}).collect();
    tx.commit().await?;
    Ok(Json(json!(values?)))
}
/// Revokes one of the account's browser sessions; requires cookie and CSRF.
#[utoipa::path(delete,path="/api/v2/auth/sessions/{id}",params(("id"=Uuid,Path)),responses((status=200,body=Value)),tag="Identity")]
async fn revoke_session(
    State(state): State<AppState>,
    identity: Identity,
    axum::extract::Path(id): axum::extract::Path<Uuid>,
) -> ApiResult<Json<Value>> {
    identity.browser()?;
    let mut tx = identity.transaction(&state).await?;
    let changed = sqlx::query(
        "UPDATE auth_sessions SET revoked_at=COALESCE(revoked_at,now()) WHERE id=$1 AND user_id=$2",
    )
    .bind(id)
    .bind(identity.user_id)
    .execute(&mut *tx)
    .await?;
    if changed.rows_affected() != 1 {
        return Err(ApiError::not_found());
    }
    tx.commit().await?;
    Ok(Json(json!({"revoked":true})))
}
/// Revokes all browser sessions, including the requesting session; cookie and CSRF required.
#[utoipa::path(post,path="/api/v2/auth/sessions/revoke-all",responses((status=200,body=Value)),tag="Identity")]
async fn revoke_all_sessions(
    State(state): State<AppState>,
    identity: Identity,
) -> ApiResult<Response> {
    identity.browser()?;
    let mut tx = identity.transaction(&state).await?;
    sqlx::query("UPDATE auth_sessions SET revoked_at=COALESCE(revoked_at,now()) WHERE user_id=$1")
        .bind(identity.user_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let mut response = Json(json!({"revoked":true})).into_response();
    response.headers_mut().insert(
        header::SET_COOKIE,
        cookie_value(&state, "starkbot_session", "", 0)
            .parse()
            .map_err(|_| ApiError::unavailable("cookie configuration invalid"))?,
    );
    Ok(response)
}

#[derive(utoipa::OpenApi)]
#[openapi(paths(
    google_start,
    google_callback,
    logout,
    me,
    csrf,
    device_start,
    device_poll,
    device_approve,
    sessions,
    revoke_session,
    revoke_all_sessions
))]
pub struct IdentityDoc;

#[cfg(test)]
mod security_tests {
    use super::*;
    // Explicitly test-only RSA signing material generated for deterministic verifier
    // tests. Never deploy this as a Google trust key or use it for production signing.
    const TEST_ONLY_RSA_PRIVATE_KEY: &str = r#"-----BEGIN PRIVATE KEY-----
MIIEvAIBADANBgkqhkiG9w0BAQEFAASCBKYwggSiAgEAAoIBAQC+gDq+R38IolcM
vveYPRumg3qF2eD+nSilbT/aFaIG6UztCmt48Z3LtwlgPFpY53GCOAhExzD2x/jm
99phmwiGhb4778rQuUDz+cTpq3Zldv8JGdwyjhMeYAtMPDxXypPirfckNNoXXJHc
QV/7J01p8CQDvC7OisCXM0LpCk/fNQVoHbXSs3nlrDnu/f6Q6vsdSxbvn+phjzVp
1OUw07Wub6G9UNg7VJd6zLyDiSuFn2Vs8/CDVXDu2k9mP+bFEvZrjTfQ/JpXKI7w
FVzaSz1lOG82esww8wyisz/gSc7c93UlhMaVmvu18WuH9bCZXipzESjBUg0sBvIM
Zx/BtjM7AgMBAAECggEAXZYZRclR+yflo/ldIYlDwDXvRzqWcf87LKnTKIxgIQ0U
IY9w5OWuI5o0HPcJW4u4E8T7Ku7AezwaZz10J2dGdO/XWRKgjJG1+yXFOxZk/8vJ
1urBZoStl8qPQlCFRIvcwwu70im0yq1Lau0i/ft86IJ07vDP/d/kZWNlh57tRjWn
eR0nLiMD02yJyr4G9lxBTInmlbCoC1fmzuBytwRGqSpa7VWA4PNqAvxr4rMKEucg
BLn1TyEJia8hkwKhJ6OwsG1gywvqYLGmiBG9uORRTVIOD/ZvnbIg6ljSjwkt9VKj
ro1FdiVUByqzgxyDhYi3MhP+suPHRH/ZiREvcktSAQKBgQD5Dv3+7GhnGVdOCGvu
9Q1ZDqQigUU/soJC1/mqpslvc/w0aPCFHraek2TajcRUaFb9Mh0NszcQUb1hZqOL
OUTakLCMWG73VuThaa3YweaB0h/83M5ZpTUshZHz9MUoSigQE44JoVApzK5HLne0
yUdHlUq05mYBl+eG0wE9774LewKBgQDDz28pVx7hYqPiVUEKIqFtsxdkpJ6vKxdc
zw4zIgNsQYDpZ3S52tdz1/4jrTKwdKRldsbGwIwZmlcz46cC0smfJVVUOdPqNUBo
dlcviUD/f1l+Qt2GtZVd3iRXuIlZlcNlcT6eI8FXM+tOeh/Bd0FvjN6F3aM52lsJ
kzG3rrULQQKBgAUx6dxiY/8aiTaoeE/grqmX45aQqbgdahgo1x1XI0Z+3djeA35T
WK3QFz9zy4+TKZVYcUCy50gg3FlmwayKwkPo1rXmtlHUbyvAf47Q5JT6pA4rMOav
yn8mPhgfl+kyOsmzDrhms/xbN5tmfbq4pBL7KzbAw4nu+DZYumLnWEh3AoGAI71m
8sq+DjFs7FDXUDxF7rnzmSEa/aoF16DLXLXmngnOt8t0WMAC91gDQQvJ5r9DimmF
mp1mdP3g0M3KnA9RUcUEsBzl+yfBG9AN1dVdkcTy1sLpoD7ghoOXapN6LmnRgmCL
J14rWflWB7rutOdJgEzcCN8Nfe/HEhZVyssOrIECgYBsiYMScUhBkNW5v9YQ0GA3
L72PPDsnxzOkuHL5jMw5UWIrA7vi9r0v4C298V00dv52T5p3QmoAEu0OBeec12Ou
soAV56CN1YXSm6kPohhHE3ZaTVjHxwlzeUFru+c+Rg5XSUPdaip+/n5qOBKktm+h
mzmR3Z6YgSkQOorLRivdtg==
-----END PRIVATE KEY-----"#;
    const TEST_ONLY_RSA_MODULUS: &str = "voA6vkd_CKJXDL73mD0bpoN6hdng_p0opW0_2hWiBulM7QprePGdy7cJYDxaWOdxgjgIRMcw9sf45vfaYZsIhoW-O-_K0LlA8_nE6at2ZXb_CRncMo4THmALTDw8V8qT4q33JDTaF1yR3EFf-ydNafAkA7wuzorAlzNC6QpP3zUFaB210rN55aw57v3-kOr7HUsW75_qYY81adTlMNO1rm-hvVDYO1SXesy8g4krhZ9lbPPwg1Vw7tpPZj_mxRL2a4030PyaVyiO8BVc2ks9ZThvNnrMMPMMorM_4EnO3Pd1JYTGlZr7tfFrh_WwmV4qcxEowVINLAbyDGcfwbYzOw";
    fn test_jwks() -> jsonwebtoken::jwk::JwkSet {
        serde_json::from_value(json!({"keys":[{"kty":"RSA","kid":"explicit-test-only-key","use":"sig","alg":"RS256","n":TEST_ONLY_RSA_MODULUS,"e":"AQAB"}]})).expect("valid test-only JWK")
    }
    fn test_claims() -> Value {
        json!({"sub":"stable-google-subject-for-unit-test","email":"fixture@example.test","email_verified":true,"name":"Verifier fixture","nonce":"expected-browser-nonce","exp":4102444800u64,"iss":"https://accounts.google.com","aud":"test-google-client"})
    }
    fn sign_test_token(claims: &Value, kid: &str) -> String {
        let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::RS256);
        header.kid = Some(kid.to_owned());
        let key = jsonwebtoken::EncodingKey::from_rsa_pem(TEST_ONLY_RSA_PRIVATE_KEY.as_bytes())
            .expect("valid test-only RSA private key");
        jsonwebtoken::encode(&header, claims, &key).expect("sign test fixture")
    }
    fn verify_test_token(token: &str) -> ApiResult<GoogleClaims> {
        verify_google_id_token(
            token,
            &test_jwks(),
            "test-google-client",
            "expected-browser-nonce",
        )
    }
    #[test]
    fn google_verifier_accepts_signed_claims_and_preserves_stable_subject() {
        let token = sign_test_token(&test_claims(), "explicit-test-only-key");
        let verified =
            verify_test_token(&token).unwrap_or_else(|_| panic!("valid signed fixture rejected"));
        assert_eq!(verified.sub, "stable-google-subject-for-unit-test");
        // Google documents both canonical issuer spellings; both map to the same stored issuer.
        let mut claims = test_claims();
        claims["iss"] = json!("accounts.google.com");
        assert!(verify_test_token(&sign_test_token(&claims, "explicit-test-only-key")).is_ok());
    }
    #[test]
    fn google_verifier_rejects_wrong_signature_unknown_kid_and_algorithm_confusion() {
        let token = sign_test_token(&test_claims(), "explicit-test-only-key");
        let mut segments: Vec<String> = token.split('.').map(str::to_owned).collect();
        let mut signature = URL_SAFE_NO_PAD
            .decode(&segments[2])
            .expect("fixture signature base64");
        signature[0] ^= 1;
        segments[2] = URL_SAFE_NO_PAD.encode(signature);
        assert!(
            verify_test_token(&segments.join(".")).is_err(),
            "altered RSA signature accepted"
        );
        assert!(
            verify_test_token(&sign_test_token(&test_claims(), "unknown-key")).is_err(),
            "unknown key id accepted"
        );
        let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256);
        header.kid = Some("explicit-test-only-key".into());
        let token = jsonwebtoken::encode(
            &header,
            &test_claims(),
            &jsonwebtoken::EncodingKey::from_secret(TEST_ONLY_RSA_MODULUS.as_bytes()),
        )
        .expect("sign confusion fixture");
        assert!(
            verify_test_token(&token).is_err(),
            "HS256 algorithm confusion accepted"
        );
    }
    #[test]
    fn google_verifier_rejects_wrong_audience_issuer_nonce_expiry_and_unverified_email() {
        for (field, value) in [
            ("aud", json!("another-google-client")),
            ("iss", json!("https://attacker.example")),
            ("nonce", json!("another-browser-attempt")),
            ("exp", json!(1)),
            ("email_verified", json!(false)),
            ("sub", json!("")),
        ] {
            let mut claims = test_claims();
            claims[field] = value;
            assert!(
                verify_test_token(&sign_test_token(&claims, "explicit-test-only-key")).is_err(),
                "invalid {field} accepted"
            );
        }
        for missing in ["exp", "aud", "iss", "sub", "nonce"] {
            let mut claims = test_claims();
            claims
                .as_object_mut()
                .expect("object claims")
                .remove(missing);
            assert!(
                verify_test_token(&sign_test_token(&claims, "explicit-test-only-key")).is_err(),
                "missing {missing} accepted"
            );
        }
    }
    #[test]
    fn google_verifier_requires_matching_authorized_party_for_multiple_audiences() {
        let mut claims = test_claims();
        claims["aud"] = json!(["test-google-client", "secondary-client"]);
        assert!(
            verify_test_token(&sign_test_token(&claims, "explicit-test-only-key")).is_err(),
            "multiple audiences without azp accepted"
        );
        claims["azp"] = json!("secondary-client");
        assert!(
            verify_test_token(&sign_test_token(&claims, "explicit-test-only-key")).is_err(),
            "wrong authorized party accepted"
        );
        claims["azp"] = json!("test-google-client");
        assert!(
            verify_test_token(&sign_test_token(&claims, "explicit-test-only-key")).is_ok(),
            "matching authorized party rejected"
        );
        claims["aud"] = json!("test-google-client");
        claims["azp"] = json!("secondary-client");
        assert!(
            verify_test_token(&sign_test_token(&claims, "explicit-test-only-key")).is_err(),
            "single audience with wrong azp accepted"
        );
    }
    #[test]
    fn oauth_return_paths_cannot_escape_origin() {
        for invalid in [
            "https://evil.example",
            "//evil.example",
            "/\\evil.example",
            "/\r\nLocation: https://evil.example",
            "",
            "javascript:alert(1)",
        ] {
            assert!(
                safe_return_path(invalid).is_err(),
                "accepted unsafe return path: {invalid:?}"
            );
        }
        assert!(safe_return_path(&format!("/{}", "x".repeat(2048))).is_err());
        assert_eq!(
            safe_return_path("/invites/real-token").ok().as_deref(),
            Some("/invites/real-token")
        );
        assert_eq!(
            safe_return_path("/device?user_code=ABC123").ok().as_deref(),
            Some("/device?user_code=ABC123")
        );
    }
    #[test]
    fn key_scope_is_intersected_with_membership_role() {
        for role in ["owner", "admin", "member", "viewer"] {
            assert!(crate::orgs::check_key_scope(role, "read").is_ok());
            assert_eq!(
                crate::orgs::check_key_scope(role, "control").is_ok(),
                role != "viewer"
            );
            assert_eq!(
                crate::orgs::check_key_scope(role, "admin").is_ok(),
                matches!(role, "owner" | "admin")
            );
            assert!(crate::orgs::check_key_scope(role, "owner").is_err());
        }
    }
    #[test]
    fn browser_csrf_is_bound_to_the_session_secret() {
        let first = "a-known-test-session-secret";
        let second = "a-different-test-session-secret";
        assert_ne!(auth::csrf_token(first), auth::csrf_token(second));
        assert_ne!(auth::csrf_token(first), auth::key_hash(first));
        assert_eq!(auth::csrf_token(first).len(), 64);
    }
}
