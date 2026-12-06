//! Instance-level connections (OpenAI, Anthropic, Buildr, and the ChatGPT plan of
//! `chatgpt.rs`; one live connection per kind) and the instance settings (token budget,
//! effect policy). Secrets are authenticated encrypted values (`Config::encryption_key`)
//! and never HTTP data. Every connection is verified upstream before it is stored, and a
//! run pins the exact connections (id and version) it was queued with: revoking or
//! replacing one stops the run instead of switching its funding.
use crate::{
    AppState,
    auth::{ApiError, ApiResult, Principal},
    db::{self, RowExt},
    store,
};
use aes_gcm::{
    Aes256Gcm, KeyInit, Nonce,
    aead::{Aead, Payload},
};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{delete, get},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::Utc;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{Row, SqliteConnection, sqlite::SqliteRow};
use starkbot_buildr::{BuildrClient, ToolExecutor};
use starkbot_core::{Policy, Session};
use std::{sync::Arc, time::Duration};
use uuid::Uuid;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/v3/integrations", get(list_integrations).post(create_integration))
        .route("/api/v3/integrations/{id}", delete(revoke_integration))
        .route("/api/v3/settings", get(settings))
        .route("/api/v3/models", get(models))
        .route("/api/v3/budget", get(get_budget).put(put_budget))
        .route("/api/v3/policy", get(get_policy).put(put_policy))
        .route("/api/v3/usage", get(usage))
        .layer(axum::middleware::map_response(crate::auth::private_response))
}

#[derive(utoipa::OpenApi)]
#[openapi(
    paths(
        list_integrations,
        create_integration,
        revoke_integration,
        settings,
        models,
        get_budget,
        put_budget,
        get_policy,
        put_policy,
        usage
    ),
    components(schemas(
        ConnectionInput,
        Budget,
        Policy,
        crate::model_catalog::ModelCatalog,
        crate::model_catalog::ModelProvider,
        crate::model_catalog::ModelChoice
    ))
)]
pub struct IntegrationDoc;

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct ConnectionInput {
    /// Supported connection kind: buildr, openai or anthropic.
    kind: String,
    name: Option<String>,
    /// Write-only credential, verified with the upstream provider before encrypted storage.
    #[schema(write_only)]
    secret: String,
}

#[derive(Clone, Default, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Budget {
    /// UTC calendar-month reported input plus output token limit; null disables the limit.
    /// In-flight requests may exceed the limit. This is not an upstream billing or cost cap.
    pub monthly_token_limit: Option<u64>,
}

pub(crate) const CONNECTION_COLUMNS: &str = "id,kind,name,metadata,version,created_at";

pub(crate) fn connection_view(row: &SqliteRow) -> ApiResult<Value> {
    Ok(json!({
        "id": row.uuid("id")?,
        "kind": row.try_get::<String,_>("kind")?,
        "name": row.try_get::<String,_>("name")?,
        "metadata": row.try_get::<Value,_>("metadata")?,
        "version": row.try_get::<i64,_>("version")?,
        "created_at": row.time("created_at")?,
    }))
}

fn encryption_cipher(state: &AppState) -> ApiResult<Aes256Gcm> {
    let invalid = || ApiError::unavailable("INTEGRATION_ENCRYPTION_KEY must contain a base64-encoded 32-byte key");
    let key = STANDARD.decode(&state.config.encryption_key).map_err(|_| invalid())?;
    Aes256Gcm::new_from_slice(&key).map_err(|_| invalid())
}

/// Binds a ciphertext to its connection row: a ciphertext copied to another row (or kind
/// or version) does not decrypt.
pub(crate) fn associated_data(id: Uuid, kind: &str, version: i64) -> String {
    format!("starkbot:integration:v1:{id}:{kind}:{version}")
}

/// AES-256-GCM under `Config::encryption_key`, bound to `aad`: `v1:base64(nonce‖ciphertext)`.
pub(crate) fn seal(state: &AppState, aad: &str, plaintext: &str) -> ApiResult<String> {
    let cipher = encryption_cipher(state)?;
    let mut nonce = [0u8; 12];
    rand::rngs::OsRng.fill_bytes(&mut nonce);
    let encrypted = cipher
        .encrypt(Nonce::from_slice(&nonce), Payload { msg: plaintext.as_bytes(), aad: aad.as_bytes() })
        .map_err(|_| ApiError::unavailable("integration encryption failed"))?;
    let mut bytes = Vec::with_capacity(nonce.len() + encrypted.len());
    bytes.extend_from_slice(&nonce);
    bytes.extend_from_slice(&encrypted);
    Ok(format!("v1:{}", STANDARD.encode(bytes)))
}

/// Decrypts a [`seal`]ed value bound to `aad`.
pub(crate) fn open(state: &AppState, aad: &str, ciphertext: &str) -> ApiResult<String> {
    let invalid = || ApiError::unavailable("stored integration credential is invalid; reconnect the integration");
    let encoded = ciphertext
        .strip_prefix("v1:")
        .ok_or_else(|| ApiError::unavailable("unsupported integration encryption version; reconnect the integration"))?;
    let bytes = STANDARD.decode(encoded).map_err(|_| invalid())?;
    if bytes.len() < 28 {
        return Err(invalid());
    }
    let decrypted = encryption_cipher(state)?
        .decrypt(Nonce::from_slice(&bytes[..12]), Payload { msg: &bytes[12..], aad: aad.as_bytes() })
        .map_err(|_| ApiError::unavailable("integration credential could not be decrypted; check the encryption key"))?;
    String::from_utf8(decrypted).map_err(|_| ApiError::unavailable("stored integration credential is invalid"))
}

/// A new connection's ciphertext (its first version).
pub fn encrypt_secret(state: &AppState, id: Uuid, kind: &str, secret: &str) -> ApiResult<String> {
    encrypt_secret_at(state, id, kind, 1, secret)
}

/// The ciphertext of connection `id` at `version` (a ChatGPT plan connection re-encrypts
/// its rotated tokens at its unchanged version).
pub(crate) fn encrypt_secret_at(state: &AppState, id: Uuid, kind: &str, version: i64, secret: &str) -> ApiResult<String> {
    seal(state, &associated_data(id, kind, version), secret)
}

pub(crate) fn decrypt_secret(state: &AppState, row: &SqliteRow) -> ApiResult<String> {
    let ciphertext: String = row.try_get("secret_ciphertext")?;
    let aad = associated_data(row.uuid("id")?, &row.try_get::<String, _>("kind")?, row.try_get("version")?);
    open(state, &aad, &ciphertext)
}

/// The operator fixes the Buildr destination; callers cannot supply a credential destination.
fn buildr_origin(state: &AppState) -> ApiResult<String> {
    let url = reqwest::Url::parse(&state.config.buildr_base_url)
        .map_err(|_| ApiError::unavailable("configured Buildr origin is invalid"))?;
    let loopback = matches!(url.host_str(), Some("localhost" | "127.0.0.1" | "[::1]" | "::1"));
    if !(url.scheme() == "https" || (url.scheme() == "http" && loopback))
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        return Err(ApiError::unavailable(
            "configured Buildr URL must be a fixed HTTPS origin (HTTP loopback allowed for isolated testing)",
        ));
    }
    Ok(url.origin().ascii_serialization())
}

fn buildr_client(state: &AppState, secret: &str) -> ApiResult<BuildrClient> {
    BuildrClient::new(&buildr_origin(state)?, secret)
        .map_err(|_| ApiError::unavailable("Buildr integration client configuration is invalid"))
}

fn verification_failed(message: &str) -> ApiError {
    ApiError::new(StatusCode::BAD_GATEWAY, "integration_verification_failed", message)
}

async fn buildr_identity(client: &BuildrClient) -> ApiResult<String> {
    let identity = client
        .whoami()
        .await
        .map_err(|_| verification_failed("Buildr could not verify the credential; check the key and upstream availability"))?;
    identity["sub"]
        .as_str()
        .filter(|sub| !sub.is_empty() && sub.len() <= 512)
        .map(str::to_owned)
        .ok_or_else(|| verification_failed("Buildr did not return a valid owner identity"))
}

/// A read-only authenticated provider operation verifies the key against a fixed public origin.
async fn provider_metadata(kind: &str, secret: &str) -> ApiResult<Value> {
    let (origin, endpoint) = match kind {
        "openai" => ("https://api.openai.com", "https://api.openai.com/v1/models"),
        "anthropic" => ("https://api.anthropic.com", "https://api.anthropic.com/v1/models?limit=1"),
        _ => return Err(ApiError::bad("kind must be buildr, openai or anthropic")),
    };
    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .no_proxy()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|_| ApiError::unavailable("provider validation client unavailable"))?;
    let request = client.get(endpoint);
    let request = if kind == "openai" {
        request.bearer_auth(secret)
    } else {
        request.header("x-api-key", secret).header("anthropic-version", "2023-06-01")
    };
    let mut response = request
        .send()
        .await
        .map_err(|_| verification_failed("provider credential verification could not reach the provider"))?;
    if !response.status().is_success() {
        return Err(ApiError::bad(
            "provider rejected credential verification; the key must permit the provider models API",
        ));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| verification_failed("provider verification response was interrupted"))?
    {
        if bytes.len() + chunk.len() > 1024 * 1024 {
            return Err(verification_failed("provider verification response exceeded its limit"));
        }
        bytes.extend_from_slice(&chunk);
    }
    let value: Value =
        serde_json::from_slice(&bytes).map_err(|_| verification_failed("provider verification returned invalid JSON"))?;
    if !value["data"].is_array() {
        return Err(verification_failed("provider verification returned an invalid model list"));
    }
    Ok(json!({"origin":origin,"verified_at":Utc::now(),"verification":"authenticated_models_list"}))
}

/// Curated model choices are available without connections; access depends on the provider
/// account. A ChatGPT plan connection adds its account's own model list.
#[utoipa::path(
    get, path="/api/v3/models",
    responses(
        (status=200,description="Curated tool-capable models, plus the ChatGPT plan (`chatgpt`, always listed first; its models come from OpenAI's models endpoint for the connected account). Configured means a usable live instance connection, not model entitlement; the ChatGPT plan is not configured when it is not connected, needs re-connection or offers no models, and `notice` says why. The default is the ChatGPT plan while it is connected, usable and offers a model.",body=crate::model_catalog::ModelCatalog),
        (status=401,description="Authentication required")
    ),
    tag="Integrations"
)]
async fn models(State(state): State<AppState>, principal: Principal) -> ApiResult<Json<crate::model_catalog::ModelCatalog>> {
    let mut tx = principal.read(&state).await?;
    let configured = sqlx::query(
        "SELECT EXISTS(SELECT 1 FROM integrations WHERE kind='openai' AND revoked_at IS NULL) AS openai,
                EXISTS(SELECT 1 FROM integrations WHERE kind='anthropic' AND revoked_at IS NULL) AS anthropic",
    )
    .fetch_one(&mut *tx)
    .await?;
    let (openai, anthropic) = (configured.try_get("openai")?, configured.try_get("anthropic")?);
    tx.commit().await?;
    // The plan's model list is fetched with no transaction held.
    let chatgpt = crate::chatgpt::catalog_entry(&state).await?;
    Ok(Json(crate::model_catalog::catalog(openai, anthropic, chatgpt)))
}

/// List live instance connections. Credentials and encrypted ciphertext are never returned.
#[utoipa::path(
    get, path="/api/v3/integrations",
    responses(
        (status=200,description="Array of metadata objects: id, kind, name, metadata, version, created_at. Buildr metadata includes verified owner_subject and origin; provider metadata includes origin and verification time.",body=[Value]),
        (status=401,description="Authentication required")
    ),
    tag="Integrations"
)]
async fn list_integrations(State(state): State<AppState>, principal: Principal) -> ApiResult<Json<Vec<Value>>> {
    let mut tx = principal.read(&state).await?;
    let rows = sqlx::query(&format!("SELECT {CONNECTION_COLUMNS} FROM integrations WHERE revoked_at IS NULL ORDER BY created_at,id"))
        .fetch_all(&mut *tx)
        .await?;
    let result = rows.iter().map(connection_view).collect::<ApiResult<Vec<_>>>()?;
    tx.commit().await?;
    Ok(Json(result))
}

/// Administrators connect a credential after real upstream verification. One live connection per kind.
/// Browser cookie requests require CSRF. Revoke an existing connection before replacing it.
#[utoipa::path(
    post, path="/api/v3/integrations", request_body=ConnectionInput,
    responses(
        (status=201,description="Metadata only: id, kind, name, metadata, version, created_at. Never includes the supplied secret.",body=Value),
        (status=400,description="Invalid input or provider rejected credential verification"),
        (status=403,description="Current administrator authority from a signed-in browser required (API keys get 403)"),
        (status=409,description="A live connection of this kind already exists"),
        (status=502,description="Upstream verification failed"),
        (status=503,description="Approved origin or encryption configuration unavailable")
    ),
    tag="Integrations"
)]
async fn create_integration(
    State(state): State<AppState>,
    principal: Principal,
    Json(input): Json<ConnectionInput>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    principal.admin()?;
    principal.browser()?;
    if input.kind == crate::chatgpt::KIND {
        return Err(ApiError::bad(
            "connect a ChatGPT plan with Continue with ChatGPT (POST /api/v3/integrations/chatgpt/start), not a pasted secret",
        ));
    }
    if !matches!(input.kind.as_str(), "buildr" | "openai" | "anthropic") {
        return Err(ApiError::bad("kind must be buildr, openai or anthropic"));
    }
    if input.secret.trim().is_empty() || input.secret.len() > 16_384 || input.secret.chars().any(char::is_control) {
        return Err(ApiError::bad(
            "secret must be a nonempty credential without control characters, at most 16384 bytes",
        ));
    }
    let name = input.name.as_deref().unwrap_or(&input.kind).trim();
    if name.is_empty() || name.len() > 100 {
        return Err(ApiError::bad("integration name must contain 1..100 bytes"));
    }
    let id = Uuid::new_v4();
    let encrypted = encrypt_secret(&state, id, &input.kind, &input.secret)?;
    // No database transaction is held while an upstream credential is verified.
    let metadata = if input.kind == "buildr" {
        let client = buildr_client(&state, &input.secret)?;
        let subject = buildr_identity(&client).await?;
        json!({"origin":buildr_origin(&state)?,"owner_subject":subject,"verified_at":Utc::now(),"authorization":"delegated_personal_account"})
    } else {
        provider_metadata(&input.kind, &input.secret).await?
    };
    // The administrator's authority is re-checked inside the write transaction.
    let mut tx = principal.write(&state).await?;
    let row = sqlx::query(&format!(
        "INSERT INTO integrations(id,kind,name,secret_ciphertext,metadata,created_by,created_at) VALUES($1,$2,$3,$4,$5,$6,$7) RETURNING {CONNECTION_COLUMNS}"
    ))
    .bind(db::id(id))
    .bind(&input.kind)
    .bind(name)
    .bind(encrypted)
    .bind(metadata)
    .bind(db::id(principal.user_id))
    .bind(db::ts(db::now()))
    .fetch_one(&mut *tx)
    .await?;
    let result = connection_view(&row)?;
    emit_instance(&mut tx, "integration.created", result.clone()).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(result)))
}

/// Administrators revoke a connection without deleting credential history. Disconnecting a
/// ChatGPT plan first revokes its renewable session at OpenAI and clears its tokens; when
/// OpenAI does not confirm the revocation the connection is still removed and the 200
/// body says so (disconnect the app in ChatGPT Settings).
#[utoipa::path(
    delete, path="/api/v3/integrations/{id}",
    params(("id"=Uuid,Path)),
    responses(
        (status=200,description="ChatGPT plan disconnected locally, remote revocation unconfirmed: `{remote_revocation:\"unconfirmed\", message}`",body=Value),
        (status=204,description="Connection revoked"),
        (status=403,description="Current administrator authority from a signed-in browser required (API keys get 403)"),
        (status=404,description="Live connection not found")
    ),
    tag="Integrations"
)]
async fn revoke_integration(State(state): State<AppState>, principal: Principal, Path(id): Path<Uuid>) -> ApiResult<axum::response::Response> {
    use axum::response::IntoResponse;
    principal.admin()?;
    principal.browser()?;
    let kind: Option<String> = sqlx::query_scalar("SELECT kind FROM integrations WHERE id=$1 AND revoked_at IS NULL")
        .bind(db::id(id))
        .fetch_optional(&state.db.reader)
        .await?;
    if kind.as_deref() == Some(crate::chatgpt::KIND) {
        return crate::chatgpt::disconnect(&state, &principal, id).await;
    }
    let mut tx = principal.write(&state).await?;
    let changed = sqlx::query("UPDATE integrations SET revoked_at=$2,version=version+1 WHERE id=$1 AND revoked_at IS NULL AND kind<>'chatgpt'")
        .bind(db::id(id))
        .bind(db::ts(db::now()))
        .execute(&mut *tx)
        .await?;
    if changed.rows_affected() == 0 {
        return Err(ApiError::not_found());
    }
    emit_instance(&mut tx, "integration.revoked", json!({"id":id})).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

pub(crate) async fn emit_instance(tx: &mut SqliteConnection, kind: &str, data: Value) -> ApiResult<()> {
    crate::outbox::emit(tx, "instance", db::INSTANCE, kind, data)
        .await
        .map_err(|_| ApiError::unavailable("instance event could not be persisted"))?;
    Ok(())
}

pub async fn budget_in_tx(tx: &mut SqliteConnection) -> ApiResult<Budget> {
    let value: Value = sqlx::query_scalar("SELECT budget FROM settings WHERE singleton=1").fetch_one(&mut *tx).await?;
    Ok(serde_json::from_value(value)?)
}

/// The instance effect policy; a session's policy is intersected with it.
pub async fn policy_in_tx(tx: &mut SqliteConnection) -> ApiResult<Policy> {
    let value: Value = sqlx::query_scalar("SELECT policy FROM settings WHERE singleton=1").fetch_one(&mut *tx).await?;
    Ok(serde_json::from_value(value)?)
}

async fn usage_in_tx(tx: &mut SqliteConnection) -> ApiResult<Value> {
    let budget = budget_in_tx(tx).await?;
    let start = store::month_start();
    let (input, output) = store::month_usage(tx).await.map_err(|_| ApiError::unavailable("usage could not be read"))?;
    let cache = sqlx::query(
        "SELECT COALESCE(SUM(CAST(json_extract(usage,'$.cache_read_tokens') AS INTEGER)),0) AS cache_read_tokens,
                COALESCE(SUM(CAST(json_extract(usage,'$.cache_write_tokens') AS INTEGER)),0) AS cache_write_tokens
           FROM runs WHERE created_at>=$1",
    )
    .bind(db::ts(start))
    .fetch_one(&mut *tx)
    .await?;
    let total = input.saturating_add(output).max(0) as u64;
    Ok(json!({
        "period_start":start,
        "input_tokens":input,"output_tokens":output,
        "cache_read_tokens":cache.try_get::<i64,_>("cache_read_tokens")?,
        "cache_write_tokens":cache.try_get::<i64,_>("cache_write_tokens")?,
        "total_tokens":total,"monthly_token_limit":budget.monthly_token_limit,
        "limit_reached":budget.monthly_token_limit.is_some_and(|limit| total >= limit),
        "accounting":"reported_input_plus_output_tokens; not a provider invoice or guaranteed spend cap"
    }))
}

#[utoipa::path(
    get, path="/api/v3/settings",
    responses(
        (status=200,description="Object containing budget (Budget) and policy (Policy). Defaults: no token limit and all effect permissions false.",body=Value),
        (status=401,description="Authentication required")
    ),
    tag="Instance settings"
)]
async fn settings(State(state): State<AppState>, principal: Principal) -> ApiResult<Json<Value>> {
    let mut tx = principal.read(&state).await?;
    let budget = budget_in_tx(&mut tx).await?;
    let policy = policy_in_tx(&mut tx).await?;
    tx.commit().await?;
    Ok(Json(json!({"budget":budget,"policy":policy})))
}

#[utoipa::path(
    get, path="/api/v3/budget",
    responses((status=200,body=Budget),(status=401,description="Authentication required")),
    tag="Instance settings"
)]
async fn get_budget(State(state): State<AppState>, principal: Principal) -> ApiResult<Json<Budget>> {
    let mut tx = principal.read(&state).await?;
    let value = budget_in_tx(&mut tx).await?;
    tx.commit().await?;
    Ok(Json(value))
}

/// Administrators replace the UTC calendar-month token budget; null removes the limit.
#[utoipa::path(
    put, path="/api/v3/budget", request_body=Budget,
    responses(
        (status=200,body=Budget),
        (status=400,description="Limit must fit a signed 64-bit token counter"),
        (status=403,description="Current administrator authority required")
    ),
    tag="Instance settings"
)]
async fn put_budget(State(state): State<AppState>, principal: Principal, Json(budget): Json<Budget>) -> ApiResult<Json<Budget>> {
    principal.admin()?;
    if budget.monthly_token_limit.is_some_and(|limit| limit > i64::MAX as u64) {
        return Err(ApiError::bad("monthly_token_limit must fit a signed 64-bit token counter"));
    }
    let mut tx = principal.write(&state).await?;
    sqlx::query("UPDATE settings SET budget=$1,updated_by=$2,updated_at=$3 WHERE singleton=1")
        .bind(serde_json::to_value(&budget)?)
        .bind(db::id(principal.user_id))
        .bind(db::ts(db::now()))
        .execute(&mut *tx)
        .await?;
    emit_instance(&mut tx, "budget.updated", serde_json::to_value(&budget)?).await?;
    tx.commit().await?;
    Ok(Json(budget))
}

#[utoipa::path(
    get, path="/api/v3/policy",
    responses((status=200,body=Policy),(status=401,description="Authentication required")),
    tag="Instance settings"
)]
async fn get_policy(State(state): State<AppState>, principal: Principal) -> ApiResult<Json<Policy>> {
    let mut tx = principal.read(&state).await?;
    let value = policy_in_tx(&mut tx).await?;
    tx.commit().await?;
    Ok(Json(value))
}

/// Administrators replace the instance effect policy. Session policy cannot broaden it.
#[utoipa::path(
    put, path="/api/v3/policy", request_body=Policy,
    responses((status=200,body=Policy),(status=403,description="Current administrator authority required")),
    tag="Instance settings"
)]
async fn put_policy(State(state): State<AppState>, principal: Principal, Json(policy): Json<Policy>) -> ApiResult<Json<Policy>> {
    principal.admin()?;
    let mut tx = principal.write(&state).await?;
    sqlx::query("UPDATE settings SET policy=$1,updated_by=$2,updated_at=$3 WHERE singleton=1")
        .bind(serde_json::to_value(&policy)?)
        .bind(db::id(principal.user_id))
        .bind(db::ts(db::now()))
        .execute(&mut *tx)
        .await?;
    emit_instance(&mut tx, "policy.updated", serde_json::to_value(&policy)?).await?;
    tx.commit().await?;
    Ok(Json(policy))
}

/// Report persisted model usage for runs created in the current UTC calendar month, not an upstream invoice.
#[utoipa::path(
    get, path="/api/v3/usage",
    responses(
        (status=200,description="Object: period_start, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, total_tokens (input+output), nullable monthly_token_limit, limit_reached, accounting. In-flight calls may exceed the limit.",body=Value),
        (status=401,description="Authentication required")
    ),
    tag="Instance settings"
)]
async fn usage(State(state): State<AppState>, principal: Principal) -> ApiResult<Json<Value>> {
    let mut tx = principal.read(&state).await?;
    let value = usage_in_tx(&mut tx).await?;
    tx.commit().await?;
    Ok(Json(value))
}

/// Resolve only live instance credentials for a new run. Never inherits deployment-global
/// funding or clients. Callers validate the initiating actor before execution boundaries.
pub async fn state_for_session(state: &AppState, session: &Session) -> ApiResult<AppState> {
    resolve_session_state(state, session, true, None).await
}

/// Recovered execution uses its exact persisted funding, including intentionally absent compute.
pub async fn state_for_run(state: &AppState, session: &Session, run_id: Uuid) -> ApiResult<AppState> {
    resolve_session_state(state, session, true, Some(run_id)).await
}

/// Reconcile a run using its exact persisted Buildr identity without requiring model funding.
/// Reconnection cannot substitute a different upstream account for an existing effect.
pub async fn state_for_remote_run(state: &AppState, session: &Session, run_id: Uuid) -> ApiResult<AppState> {
    resolve_session_state(state, session, false, Some(run_id)).await
}

/// Resolve only the current Buildr credential for observation and cleanup. Model keys and
/// token budgets are not prerequisites for workspace observations. This grants no
/// historical actor authority and must not be used to launch new model work.
pub async fn state_for_remote_session(state: &AppState, session: &Session) -> ApiResult<AppState> {
    resolve_session_state(state, session, false, None).await
}

/// The live Buildr connection `((id, version), client)` for observation only (for example
/// a bot workspace's status). Grants no actor authority or funding.
pub async fn instance_buildr(state: &AppState) -> ApiResult<Option<((Uuid, i64), BuildrClient)>> {
    let row = sqlx::query("SELECT * FROM integrations WHERE kind='buildr' AND revoked_at IS NULL")
        .fetch_optional(&state.db.reader)
        .await?;
    let Some(row) = row else { return Ok(None) };
    let connection = (row.uuid("id")?, row.try_get("version")?);
    Ok(scoped_connections(state, None, Some(&row), None)?.buildr.map(|client| (connection, client)))
}

async fn resolve_session_state(
    state: &AppState,
    session: &Session,
    require_provider: bool,
    run_id: Option<Uuid>,
) -> ApiResult<AppState> {
    if require_provider
        && (!matches!(session.provider.as_deref(), Some("openai" | "anthropic" | "chatgpt"))
            || session.model.as_deref().is_none_or(str::is_empty))
    {
        return Err(ApiError::bad("configure a provider and model in this session before sending"));
    }
    let mut tx = state.db.read().await?;
    let (buildr, provider) = if let Some(run_id) = run_id {
        let run = sqlx::query(
            "SELECT integration_id,integration_version,provider_integration_id,provider_integration_version FROM runs WHERE session_id=$1 AND id=$2",
        )
        .bind(db::id(session.id))
        .bind(db::id(run_id))
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(ApiError::not_found)?;
        let buildr_id = run.opt_uuid("integration_id")?;
        let buildr_version: Option<i64> = run.try_get("integration_version")?;
        if buildr_id.is_some() != buildr_version.is_some() {
            return Err(ApiError::conflict("run has incomplete Buildr funding"));
        }
        let buildr = match buildr_id {
            Some(id) => Some(
                sqlx::query("SELECT * FROM integrations WHERE id=$1 AND version=$2 AND kind='buildr' AND revoked_at IS NULL")
                    .bind(db::id(id))
                    .bind(buildr_version)
                    .fetch_optional(&mut *tx)
                    .await?
                    .ok_or_else(|| {
                        ApiError::precondition(
                            "run Buildr funding is revoked or changed; reconnecting cannot replace historical funding",
                        )
                    })?,
            ),
            None => None,
        };
        let provider = if require_provider {
            Some(
                sqlx::query("SELECT * FROM integrations WHERE id=$1 AND version=$2 AND kind=$3 AND revoked_at IS NULL")
                    .bind(db::opt_id(run.opt_uuid("provider_integration_id")?))
                    .bind(run.try_get::<Option<i64>, _>("provider_integration_version")?)
                    .bind(session.provider.as_deref())
                    .fetch_optional(&mut *tx)
                    .await?
                    .ok_or_else(|| ApiError::precondition("run provider funding is missing, revoked or changed"))?,
            )
        } else {
            None
        };
        (buildr, provider)
    } else {
        let buildr = sqlx::query("SELECT * FROM integrations WHERE kind='buildr' AND revoked_at IS NULL")
            .fetch_optional(&mut *tx)
            .await?;
        let provider = if require_provider {
            Some(
                sqlx::query("SELECT * FROM integrations WHERE kind=$1 AND revoked_at IS NULL")
                    .bind(session.provider.as_deref())
                    .fetch_optional(&mut *tx)
                    .await?
                    .ok_or_else(|| {
                        ApiError::precondition(if session.provider.as_deref() == Some(crate::chatgpt::KIND) {
                            "The ChatGPT plan isn't connected; an admin can connect it in Admin → Connections"
                        } else {
                            "provider connection is missing; an administrator must connect a provider key"
                        })
                    })?,
            )
        } else {
            None
        };
        (buildr, provider)
    };
    tx.commit().await?;
    if !require_provider && buildr.is_none() {
        return Err(ApiError::precondition(
            "connect a Buildr integration in Settings before using remote workspaces or coding tools",
        ));
    }
    let mut scoped = scoped_connections(state, session.provider.as_deref(), buildr.as_ref(), provider.as_ref())?;
    // Every Secrets Store value granted to the bot, or ever injected by one of its runs,
    // joins the redaction set: a value left in the workspace by an earlier run is scrubbed
    // from this run's results and from API output alike. Only the values this run itself
    // injected (a resumed run) also make a tool call naming them refused.
    let mut tx = state.db.read().await?;
    let values = crate::secret_use::bot_values(state, &mut tx, session.bot_id, run_id).await.map_err(|e| ApiError::unavailable(e.to_string()))?;
    tx.commit().await?;
    scoped.config = crate::secret_use::with_values(&scoped.config, values);
    Ok(scoped)
}

fn scoped_connections(
    state: &AppState,
    provider_kind: Option<&str>,
    buildr: Option<&SqliteRow>,
    provider: Option<&SqliteRow>,
) -> ApiResult<AppState> {
    let mut config = (*state.config).clone();
    // Redaction is not spending authority: retain existing secret masks while clearing every key.
    config.buildr_api_key = None;
    config.openai_key = None;
    config.anthropic_key = None;
    config.chatgpt_connection = None;
    // Buildr configuration is intentionally not required for provider-only conversation.
    config.openai_base_url = "https://api.openai.com/v1".into();
    config.anthropic_base_url = "https://api.anthropic.com/v1".into();
    let client = if let Some(buildr) = buildr {
        let metadata: Value = buildr.try_get("metadata")?;
        let origin = buildr_origin(state)?;
        if metadata["origin"].as_str() != Some(origin.as_str()) {
            return Err(ApiError::conflict("approved Buildr origin changed; reconnect the integration"));
        }
        let key = decrypt_secret(state, buildr)?;
        let client = buildr_client(state, &key)?;
        config.buildr_base_url = origin;
        config.secrets.push(key.clone());
        config.buildr_api_key = Some(key);
        Some(client)
    } else {
        None
    };
    if let Some(provider) = provider {
        let key = decrypt_secret(state, provider)?;
        match provider_kind {
            Some("openai") => {
                config.secrets.push(key.clone());
                config.openai_key = Some(key);
            }
            Some("anthropic") => {
                config.secrets.push(key.clone());
                config.anthropic_key = Some(key);
            }
            // The run reads (and refreshes) the plan's access token through the pinned
            // connection; every token currently held joins the redaction set.
            Some(crate::chatgpt::KIND) => {
                config.secrets.extend(crate::chatgpt::usable_tokens(provider, &key)?);
                config.chatgpt_connection = Some((provider.uuid("id")?, provider.try_get("version")?));
            }
            _ => return Err(ApiError::bad("unsupported session provider")),
        }
    }
    let mut scoped = state.clone();
    scoped.config = Arc::new(config);
    scoped.executor = client.clone().map(ToolExecutor::new);
    scoped.buildr = client;
    Ok(scoped)
}
