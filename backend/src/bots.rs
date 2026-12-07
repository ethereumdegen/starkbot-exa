//! Bots and the Personal Secrets Store. Bots are instance-wide: every user sees every bot
//! and its Agent Chat. Members and admins create bots; an admin, or the bot's creator while
//! they still hold control authority, renames, recolors and shares secrets with it. Each
//! user has one vault (`Config::secrets_encryption_key`); a vault reaches a bot only
//! through an explicit, revocable grant.
use crate::{
    AppState,
    auth::{ApiError, ApiResult, Principal},
    db::{self, RowExt},
    validate,
};
use aes_gcm::{
    Aes256Gcm, KeyInit, Nonce,
    aead::{Aead, Payload},
};
use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{get, put},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::{DateTime, Utc};
use rand::RngCore;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{Row, SqliteConnection, sqlite::SqliteRow};
use uuid::Uuid;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/v3/bots", get(list).post(create))
        .route("/api/v3/bots/{bot_id}", get(detail).patch(update))
        .route(
            "/api/v3/bots/{bot_id}/secrets/grant",
            get(secret_grant).put(set_secret_grant).delete(revoke_secret_grant),
        )
        .route("/api/v3/secrets", get(secrets).post(create_secret))
        .route("/api/v3/secrets/{id}", put(update_secret).delete(revoke_secret))
        .layer(axum::middleware::map_response(crate::auth::private_response))
}

#[derive(utoipa::OpenApi)]
#[openapi(
    paths(
        list,
        create,
        detail,
        update,
        secret_grant,
        set_secret_grant,
        revoke_secret_grant,
        secrets,
        create_secret,
        update_secret,
        revoke_secret
    ),
    components(schemas(BotInput, BotUpdate, SecretInput, GrantInput))
)]
pub struct BotDoc;

const BOT_COLUMNS: &str = "id,name,color,created_by,created_at,updated_at";

fn bot_view(row: &SqliteRow) -> ApiResult<Value> {
    Ok(json!({
        "id": row.uuid("id")?,
        "name": row.try_get::<String, _>("name")?,
        "color": row.try_get::<String, _>("color")?,
        "created_by": row.opt_uuid("created_by")?,
        "created_at": row.time("created_at")?,
        "updated_at": row.time("updated_at")?,
    }))
}

/// All bots, oldest first.
pub async fn list_bots(tx: &mut SqliteConnection) -> ApiResult<Vec<Value>> {
    let rows = sqlx::query(&format!("SELECT {BOT_COLUMNS} FROM bots ORDER BY created_at,id"))
        .fetch_all(&mut *tx)
        .await?;
    rows.iter().map(bot_view).collect()
}

/// All bots, oldest first.
#[utoipa::path(
    get, path="/api/v3/bots",
    responses(
        (status=200,description="{bots: [{id, name, color, created_by, created_at, updated_at}], has_more: false}",body=Value),
        (status=401,description="Authentication required")
    ),
    security(("cookie"=[]),("bearer"=[])),
    tag="Bots"
)]
async fn list(State(state): State<AppState>, principal: Principal) -> ApiResult<Json<Value>> {
    let mut tx = principal.read(&state).await?;
    let bots = list_bots(&mut tx).await?;
    tx.commit().await?;
    Ok(Json(json!({"bots":bots,"has_more":false})))
}

/// One bot.
#[utoipa::path(
    get, path="/api/v3/bots/{bot_id}",
    params(("bot_id"=Uuid, Path, description="Bot id")),
    responses(
        (status=200,description="{id, name, color, created_by, created_at, updated_at}",body=Value),
        (status=401,description="Authentication required"),
        (status=404,description="Bot not found")
    ),
    security(("cookie"=[]),("bearer"=[])),
    tag="Bots"
)]
async fn detail(State(state): State<AppState>, principal: Principal, Path(bot_id): Path<Uuid>) -> ApiResult<Json<Value>> {
    let mut tx = principal.read(&state).await?;
    let row = sqlx::query(&format!("SELECT {BOT_COLUMNS} FROM bots WHERE id=$1"))
        .bind(db::id(bot_id))
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(ApiError::not_found)?;
    tx.commit().await?;
    Ok(Json(bot_view(&row)?))
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct BotInput {
    name: String,
    color: String,
}

fn check_name(name: &str) -> ApiResult<()> {
    if name.is_empty() || name.len() > 100 {
        return Err(ApiError::bad("name must contain 1..100 bytes"));
    }
    Ok(())
}
fn check_color(color: &str) -> ApiResult<()> {
    if !validate::bot_color(color) {
        return Err(ApiError::bad("color must be a six-digit hex value"));
    }
    Ok(())
}

async fn emit_instance(tx: &mut SqliteConnection, kind: &str, data: Value) -> ApiResult<()> {
    crate::outbox::emit(tx, "instance", db::INSTANCE, kind, data)
        .await
        .map_err(|_| ApiError::unavailable("activity could not be persisted"))?;
    Ok(())
}

/// Members and admins create a bot, from a browser or with a control or admin API key.
#[utoipa::path(
    post, path="/api/v3/bots", request_body=BotInput,
    responses(
        (status=201,description="{id, name, color, created_by, created_at, updated_at}",body=Value),
        (status=400,description="Invalid name or color"),
        (status=401,description="Authentication required"),
        (status=403,description="Member or admin role with a control or admin credential required")
    ),
    security(("cookie"=[]),("bearer"=[])),
    tag="Bots"
)]
async fn create(State(state): State<AppState>, principal: Principal, Json(input): Json<BotInput>) -> ApiResult<(StatusCode, Json<Value>)> {
    principal.control()?;
    let name = input.name.trim();
    check_name(name)?;
    let color = input.color.trim();
    check_color(color)?;
    let mut tx = principal.write(&state).await?;
    let bot_id = Uuid::new_v4();
    let now = db::ts(db::now());
    let row = sqlx::query(&format!(
        "INSERT INTO bots(id,name,color,created_by,created_at,updated_at) VALUES($1,$2,$3,$4,$5,$5) RETURNING {BOT_COLUMNS}"
    ))
    .bind(db::id(bot_id))
    .bind(name)
    .bind(color)
    .bind(db::id(principal.user_id))
    .bind(&now)
    .fetch_one(&mut *tx)
    .await?;
    let result = bot_view(&row)?;
    emit_instance(&mut tx, "bot.created", result.clone()).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(result)))
}

/// Whether `principal` manages `bot_id`: an admin, or its creator while they hold control
/// authority. `not_found` when the bot does not exist.
async fn manages(tx: &mut SqliteConnection, principal: &Principal, bot_id: Uuid) -> ApiResult<bool> {
    let row = sqlx::query("SELECT created_by FROM bots WHERE id=$1")
        .bind(db::id(bot_id))
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(ApiError::not_found)?;
    Ok(principal.admin().is_ok() || (principal.control().is_ok() && row.opt_uuid("created_by")? == Some(principal.user_id)))
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct BotUpdate {
    name: Option<String>,
    color: Option<String>,
}

/// Admins, and the bot's creator while still a member or admin, rename or recolor it.
#[utoipa::path(
    patch, path="/api/v3/bots/{bot_id}", request_body=BotUpdate,
    params(("bot_id"=Uuid, Path, description="Bot id")),
    responses(
        (status=200,description="Updated bot",body=Value),
        (status=400,description="Invalid name or color"),
        (status=401,description="Authentication required"),
        (status=403,description="Not an admin or the bot's creator"),
        (status=404,description="Bot not found")
    ),
    security(("cookie"=[])),
    tag="Bots"
)]
async fn update(
    State(state): State<AppState>,
    principal: Principal,
    Path(bot_id): Path<Uuid>,
    Json(input): Json<BotUpdate>,
) -> ApiResult<Json<Value>> {
    principal.browser()?;
    let name = input.name.as_deref().map(str::trim);
    if let Some(name) = name {
        check_name(name)?;
    }
    let color = input.color.as_deref().map(str::trim);
    if let Some(color) = color {
        check_color(color)?;
    }
    let mut tx = principal.write(&state).await?;
    if !manages(&mut tx, &principal, bot_id).await? {
        return Err(ApiError::forbidden());
    }
    let row = sqlx::query(&format!(
        "UPDATE bots SET name=COALESCE($2,name),color=COALESCE($3,color),updated_at=$4 WHERE id=$1 RETURNING {BOT_COLUMNS}"
    ))
    .bind(db::id(bot_id))
    .bind(name)
    .bind(color)
    .bind(db::ts(db::now()))
    .fetch_one(&mut *tx)
    .await?;
    let result = bot_view(&row)?;
    emit_instance(&mut tx, "bot.updated", result.clone()).await?;
    tx.commit().await?;
    Ok(Json(result))
}

fn secret_view(row: &SqliteRow) -> ApiResult<Value> {
    Ok(json!({
        "id": row.uuid("id")?,
        "name": row.try_get::<String, _>("name")?,
        "metadata": row.try_get::<Value, _>("metadata")?,
        "key_version": row.try_get::<i64, _>("key_version")?,
        "created_at": row.time("created_at")?,
        "updated_at": row.time("updated_at")?,
    }))
}

pub(crate) fn secrets_cipher(state: &AppState) -> ApiResult<Aes256Gcm> {
    let invalid = || ApiError::unavailable("SECRET_STORE_ENCRYPTION_KEY must contain a base64-encoded 32-byte key");
    let key = STANDARD.decode(&state.config.secrets_encryption_key).map_err(|_| invalid())?;
    Aes256Gcm::new_from_slice(&key).map_err(|_| invalid())
}

/// Associated data binding a secret's ciphertext to its vault, id and name.
pub(crate) fn secret_aad(vault_id: Uuid, secret_id: Uuid, name: &str) -> String {
    format!("starkbot:secret:v1:{vault_id}:{secret_id}:{name}:1")
}

fn encrypt_secret(state: &AppState, vault_id: Uuid, secret_id: Uuid, name: &str, value: &str) -> ApiResult<String> {
    let cipher = secrets_cipher(state)?;
    let mut nonce = [0u8; 12];
    rand::rngs::OsRng.fill_bytes(&mut nonce);
    let aad = secret_aad(vault_id, secret_id, name);
    let encrypted = cipher
        .encrypt(Nonce::from_slice(&nonce), Payload { msg: value.as_bytes(), aad: aad.as_bytes() })
        .map_err(|_| ApiError::unavailable("secret encryption failed"))?;
    let mut bytes = Vec::with_capacity(nonce.len() + encrypted.len());
    bytes.extend_from_slice(&nonce);
    bytes.extend_from_slice(&encrypted);
    Ok(format!("v1:{}", STANDARD.encode(bytes)))
}

/// The caller's own vault inventory (metadata only, never values).
#[utoipa::path(
    get, path="/api/v3/secrets",
    responses(
        (status=200,description="Secrets: [{id, name, metadata, key_version, created_at, updated_at}]",body=Value),
        (status=401,description="Authentication required"),
        (status=403,description="Browser session required")
    ),
    security(("cookie"=[])),
    tag="Secrets"
)]
async fn secrets(State(state): State<AppState>, principal: Principal) -> ApiResult<Json<Value>> {
    principal.browser()?;
    let mut tx = principal.read(&state).await?;
    let rows = sqlx::query(
        "SELECT e.* FROM secret_entries e JOIN secret_vaults v ON v.id=e.vault_id WHERE v.owner_user_id=$1 AND e.revoked_at IS NULL ORDER BY e.name",
    )
    .bind(db::id(principal.user_id))
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Json(Value::Array(rows.iter().map(secret_view).collect::<ApiResult<Vec<_>>>()?)))
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct SecretInput {
    name: String,
    #[schema(write_only)]
    value: String,
}

fn check_secret(name: &str, value: &str) -> ApiResult<()> {
    if name.is_empty() || name.len() > 200 || value.is_empty() || value.len() > 200_000 {
        return Err(ApiError::bad("secret name or value is invalid"));
    }
    Ok(())
}

async fn vault_id(tx: &mut SqliteConnection, user_id: Uuid) -> ApiResult<Uuid> {
    let existing = sqlx::query("SELECT id FROM secret_vaults WHERE owner_user_id=$1")
        .bind(db::id(user_id))
        .fetch_optional(&mut *tx)
        .await?;
    if let Some(row) = existing {
        return Ok(row.uuid("id")?);
    }
    let id = Uuid::new_v4();
    let now = db::ts(db::now());
    sqlx::query("INSERT INTO secret_vaults(id,owner_user_id,created_at,updated_at) VALUES($1,$2,$3,$3)")
        .bind(db::id(id))
        .bind(db::id(user_id))
        .bind(&now)
        .execute(&mut *tx)
        .await?;
    Ok(id)
}

/// Store a secret in the caller's vault (browser only). The value is never returned.
#[utoipa::path(
    post, path="/api/v3/secrets", request_body=SecretInput,
    responses(
        (status=201,description="{id, name, metadata, key_version, created_at, updated_at}",body=Value),
        (status=400,description="Invalid secret name or value"),
        (status=401,description="Authentication required"),
        (status=403,description="Browser session required"),
        (status=503,description="Encryption key unavailable")
    ),
    security(("cookie"=[])),
    tag="Secrets"
)]
async fn create_secret(
    State(state): State<AppState>,
    principal: Principal,
    Json(input): Json<SecretInput>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    principal.browser()?;
    let name = input.name.trim();
    check_secret(name, &input.value)?;
    let mut tx = principal.write(&state).await?;
    let vault = vault_id(&mut tx, principal.user_id).await?;
    let id = Uuid::new_v4();
    let ciphertext = encrypt_secret(&state, vault, id, name, &input.value)?;
    let now = db::ts(db::now());
    let row = sqlx::query(
        "INSERT INTO secret_entries(id,vault_id,name,ciphertext,created_by,created_at,updated_at) VALUES($1,$2,$3,$4,$5,$6,$6) RETURNING *",
    )
    .bind(db::id(id))
    .bind(db::id(vault))
    .bind(name)
    .bind(ciphertext)
    .bind(db::id(principal.user_id))
    .bind(&now)
    .fetch_one(&mut *tx)
    .await?;
    let result = secret_view(&row)?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(result)))
}

/// Replace a secret's name and value (browser only); bumps key_version.
#[utoipa::path(
    put, path="/api/v3/secrets/{id}", request_body=SecretInput,
    params(("id"=Uuid, Path, description="Secret id")),
    responses(
        (status=200,description="{id, name, metadata, key_version, created_at, updated_at}",body=Value),
        (status=400,description="Invalid secret name or value"),
        (status=401,description="Authentication required"),
        (status=403,description="Browser session required"),
        (status=404,description="Secret not found")
    ),
    security(("cookie"=[])),
    tag="Secrets"
)]
async fn update_secret(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<Uuid>,
    Json(input): Json<SecretInput>,
) -> ApiResult<Json<Value>> {
    principal.browser()?;
    let name = input.name.trim();
    check_secret(name, &input.value)?;
    let mut tx = principal.write(&state).await?;
    let row = sqlx::query(
        "SELECT e.vault_id FROM secret_entries e JOIN secret_vaults v ON v.id=e.vault_id WHERE e.id=$1 AND v.owner_user_id=$2 AND e.revoked_at IS NULL",
    )
    .bind(db::id(id))
    .bind(db::id(principal.user_id))
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(ApiError::not_found)?;
    let vault = row.uuid("vault_id")?;
    let ciphertext = encrypt_secret(&state, vault, id, name, &input.value)?;
    let updated = sqlx::query(
        "UPDATE secret_entries SET name=$2,ciphertext=$3,key_version=key_version+1,updated_at=$4 WHERE id=$1 RETURNING *",
    )
    .bind(db::id(id))
    .bind(name)
    .bind(ciphertext)
    .bind(db::ts(db::now()))
    .fetch_one(&mut *tx)
    .await?;
    let result = secret_view(&updated)?;
    tx.commit().await?;
    Ok(Json(result))
}

/// Revoke a secret in the caller's vault (browser only).
#[utoipa::path(
    delete, path="/api/v3/secrets/{id}",
    params(("id"=Uuid, Path, description="Secret id")),
    responses(
        (status=204,description="Revoked"),
        (status=401,description="Authentication required"),
        (status=403,description="Browser session required"),
        (status=404,description="Secret not found")
    ),
    security(("cookie"=[])),
    tag="Secrets"
)]
async fn revoke_secret(State(state): State<AppState>, principal: Principal, Path(id): Path<Uuid>) -> ApiResult<StatusCode> {
    principal.browser()?;
    let mut tx = principal.write(&state).await?;
    let now = db::ts(db::now());
    let result = sqlx::query(
        "UPDATE secret_entries SET revoked_at=$3,updated_at=$3 WHERE id=$1 AND revoked_at IS NULL
          AND vault_id IN (SELECT id FROM secret_vaults WHERE owner_user_id=$2)",
    )
    .bind(db::id(id))
    .bind(db::id(principal.user_id))
    .bind(&now)
    .execute(&mut *tx)
    .await?;
    if result.rows_affected() == 0 {
        return Err(ApiError::not_found());
    }
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct GrantInput {
    scope: String,
    expires_at: Option<DateTime<Utc>>,
}

fn grant_view(row: &SqliteRow) -> ApiResult<Value> {
    Ok(json!({
        "id": row.uuid("id")?,
        "scope": row.try_get::<String, _>("scope")?,
        "expires_at": row.opt_time("expires_at")?,
        "created_at": row.time("created_at")?,
    }))
}

/// The caller's vault, for a grant to a bot they manage.
async fn grant_vault(tx: &mut SqliteConnection, principal: &Principal, bot_id: Uuid) -> ApiResult<Uuid> {
    if !manages(tx, principal, bot_id).await? {
        return Err(ApiError::forbidden());
    }
    vault_id(tx, principal.user_id).await
}

/// The caller's grant of their vault to the bot, or null.
#[utoipa::path(
    get, path="/api/v3/bots/{bot_id}/secrets/grant",
    params(("bot_id"=Uuid, Path, description="Bot id")),
    responses(
        (status=200,description="{id, scope, expires_at, created_at} or null",body=Value),
        (status=401,description="Authentication required"),
        (status=403,description="Browser session required"),
        (status=404,description="Bot not found")
    ),
    security(("cookie"=[])),
    tag="Secrets"
)]
async fn secret_grant(State(state): State<AppState>, principal: Principal, Path(bot_id): Path<Uuid>) -> ApiResult<Json<Value>> {
    principal.browser()?;
    let mut tx = principal.read(&state).await?;
    let exists: Option<i64> = sqlx::query_scalar("SELECT 1 FROM bots WHERE id=$1").bind(db::id(bot_id)).fetch_optional(&mut *tx).await?;
    if exists.is_none() {
        return Err(ApiError::not_found());
    }
    let row = sqlx::query(
        "SELECT g.id,g.scope,g.expires_at,g.created_at FROM bot_secret_grants g JOIN secret_vaults v ON v.id=g.vault_id
          WHERE g.bot_id=$1 AND v.owner_user_id=$2 AND g.revoked_at IS NULL",
    )
    .bind(db::id(bot_id))
    .bind(db::id(principal.user_id))
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Json(row.as_ref().map(grant_view).transpose()?.unwrap_or(Value::Null)))
}

/// Grant (or replace the grant of) the caller's vault to a bot they manage.
#[utoipa::path(
    put, path="/api/v3/bots/{bot_id}/secrets/grant", request_body=GrantInput,
    params(("bot_id"=Uuid, Path, description="Bot id")),
    responses(
        (status=200,description="{id, scope, expires_at, created_at}",body=Value),
        (status=400,description="scope must be metadata or use"),
        (status=401,description="Authentication required"),
        (status=403,description="Browser session required or bot not managed by caller"),
        (status=404,description="Bot not found")
    ),
    security(("cookie"=[])),
    tag="Secrets"
)]
async fn set_secret_grant(
    State(state): State<AppState>,
    principal: Principal,
    Path(bot_id): Path<Uuid>,
    Json(input): Json<GrantInput>,
) -> ApiResult<Json<Value>> {
    principal.browser()?;
    if !matches!(input.scope.as_str(), "metadata" | "use") {
        return Err(ApiError::bad("scope must be metadata or use"));
    }
    let mut tx = principal.write(&state).await?;
    let vault = grant_vault(&mut tx, &principal, bot_id).await?;
    let row = sqlx::query(
        "INSERT INTO bot_secret_grants(id,vault_id,bot_id,scope,granted_by,expires_at,created_at) VALUES($1,$2,$3,$4,$5,$6,$7)
          ON CONFLICT(vault_id,bot_id) DO UPDATE SET scope=excluded.scope,granted_by=excluded.granted_by,expires_at=excluded.expires_at,revoked_at=NULL
          RETURNING id,scope,expires_at,created_at",
    )
    .bind(db::id(Uuid::new_v4()))
    .bind(db::id(vault))
    .bind(db::id(bot_id))
    .bind(&input.scope)
    .bind(db::id(principal.user_id))
    .bind(input.expires_at.map(db::ts))
    .bind(db::ts(db::now()))
    .fetch_one(&mut *tx)
    .await?;
    let result = grant_view(&row)?;
    tx.commit().await?;
    Ok(Json(result))
}

/// Revoke the caller's vault grant to the bot.
#[utoipa::path(
    delete, path="/api/v3/bots/{bot_id}/secrets/grant",
    params(("bot_id"=Uuid, Path, description="Bot id")),
    responses(
        (status=204,description="Revoked"),
        (status=401,description="Authentication required"),
        (status=403,description="Browser session required or bot not managed by caller"),
        (status=404,description="Bot not found")
    ),
    security(("cookie"=[])),
    tag="Secrets"
)]
async fn revoke_secret_grant(State(state): State<AppState>, principal: Principal, Path(bot_id): Path<Uuid>) -> ApiResult<StatusCode> {
    principal.browser()?;
    let mut tx = principal.write(&state).await?;
    let vault = grant_vault(&mut tx, &principal, bot_id).await?;
    sqlx::query("UPDATE bot_secret_grants SET revoked_at=$3 WHERE vault_id=$1 AND bot_id=$2 AND revoked_at IS NULL")
        .bind(db::id(vault))
        .bind(db::id(bot_id))
        .bind(db::ts(db::now()))
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}
