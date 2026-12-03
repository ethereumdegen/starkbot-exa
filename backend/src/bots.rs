use crate::{
    AppState,
    auth::{ApiError, ApiResult, Identity},
};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce, aead::{Aead, Payload}};
use axum::{Json, Router, extract::{Path, State}, http::StatusCode, routing::{get, put}};
use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::{DateTime, Utc};
use rand::RngCore;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{Row, postgres::PgRow};
use uuid::Uuid;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/v2/bots", get(list).post(create))
        .route("/api/v2/bots/{bot_id}", get(detail))
        .route("/api/v2/bots/{bot_id}/projects", get(projects).post(create_project))
        .route("/api/v2/bots/{bot_id}/secrets/grant", get(secret_grant).put(set_secret_grant).delete(revoke_secret_grant))
        .route("/api/v2/secrets", get(secrets).post(create_secret))
        .route("/api/v2/secrets/{id}", put(update_secret).delete(revoke_secret))
        .layer(axum::middleware::map_response(crate::auth::private_response))
}

fn bot_view(row: &PgRow) -> ApiResult<Value> {
    Ok(json!({
        "id": row.try_get::<Uuid, _>("id")?,
        "name": row.try_get::<String, _>("name")?,
        "color": row.try_get::<String, _>("color")?,
        "role": row.try_get::<String, _>("role")?,
        "agent_project_id": row.try_get::<Uuid, _>("agent_project_id")?,
        "agent_project": {
            "id": row.try_get::<Uuid, _>("agent_project_id")?,
            "name": row.try_get::<String, _>("agent_project_name")?,
            "repo": row.try_get::<Option<String>, _>("agent_repo")?,
            "source_kind": row.try_get::<String, _>("agent_source_kind")?,
            "channel_id": row.try_get::<Uuid, _>("agent_channel_id")?,
            "created_at": row.try_get::<DateTime<Utc>, _>("agent_created_at")?,
            "role": row.try_get::<String, _>("role")?,
        }
    }))
}

fn project_view(row: &PgRow) -> ApiResult<Value> {
    Ok(json!({
        "id": row.try_get::<Uuid, _>("id")?,
        "name": row.try_get::<String, _>("name")?,
        "role": row.try_get::<String, _>("role")?,
        "repo": row.try_get::<Option<String>, _>("repo")?,
        "source_kind": row.try_get::<String, _>("source_kind")?,
        "channel_id": row.try_get::<Uuid, _>("channel_id")?,
        "created_at": row.try_get::<DateTime<Utc>, _>("created_at")?,
    }))
}

pub async fn list_for_identity(state: &AppState, identity: &Identity) -> ApiResult<Vec<Value>> {
    let rows = sqlx::query("SELECT * FROM starkbot_bots($1,$2)")
        .bind(identity.credential_id)
        .bind(&identity.credential_kind)
        .fetch_all(state.pool()?)
        .await?;
    rows.iter().map(bot_view).collect()
}

async fn list(State(state): State<AppState>, identity: Identity) -> ApiResult<Json<Value>> {
    let bots = list_for_identity(&state, &identity).await?;
    Ok(Json(json!({"bots":bots,"has_more":false})))
}

async fn detail(State(state): State<AppState>, identity: Identity, Path(bot_id): Path<Uuid>) -> ApiResult<Json<Value>> {
    let row = sqlx::query("SELECT * FROM starkbot_bots($1,$2) WHERE id=$3")
        .bind(identity.credential_id)
        .bind(&identity.credential_kind)
        .bind(bot_id)
        .fetch_optional(state.pool()?)
        .await?
        .ok_or_else(ApiError::not_found)?;
    let mut value = bot_view(&row)?;
    let child_rows = sqlx::query("SELECT * FROM starkbot_bot_projects($1,$2,$3)")
        .bind(identity.credential_id)
        .bind(&identity.credential_kind)
        .bind(bot_id)
        .fetch_all(state.pool()?)
        .await?;
    value["projects"] = Value::Array(child_rows.iter().map(project_view).collect::<ApiResult<Vec<_>>>()?);
    Ok(Json(value))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BotInput { name: String, color: String }

fn validate_color(color: &str) -> ApiResult<()> {
    if color.len() != 7 || !color.starts_with('#') || !color[1..].chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(ApiError::bad("color must be a six-digit hex value"));
    }
    Ok(())
}

async fn create(State(state): State<AppState>, identity: Identity, Json(input): Json<BotInput>) -> ApiResult<(StatusCode, Json<Value>)> {
    identity.browser()?;
    let name = input.name.trim();
    if name.is_empty() || name.len() > 100 { return Err(ApiError::bad("name must contain 1..100 bytes")); }
    validate_color(&input.color)?;
    let mut tx = identity.transaction(&state).await?;
    let bot_id = Uuid::new_v4();
    sqlx::query("INSERT INTO bots(id,name,color,created_by) VALUES($1,$2,$3,$4)")
        .bind(bot_id).bind(name).bind(input.color.trim()).bind(identity.user_id).execute(&mut *tx).await?;
    let agent_project_id = Uuid::new_v4();
    sqlx::query("SELECT set_config('app.project_id',$1,true)").bind(agent_project_id.to_string()).execute(&mut *tx).await?;
    sqlx::query("INSERT INTO projects(id,name,source_kind,created_by,bot_id,is_agent_context) VALUES($1,$2,'empty',$3,$4,true)")
        .bind(agent_project_id).bind(format!("{name} Agent")).bind(identity.user_id).bind(bot_id).execute(&mut *tx).await?;
    sqlx::query("INSERT INTO project_memberships(id,project_id,user_id,role) VALUES($1,$2,$3,'admin')")
        .bind(Uuid::new_v4()).bind(agent_project_id).bind(identity.user_id).execute(&mut *tx).await?;
    sqlx::query("INSERT INTO bot_memberships(id,bot_id,user_id,role) VALUES($1,$2,$3,'admin')")
        .bind(Uuid::new_v4()).bind(bot_id).bind(identity.user_id).execute(&mut *tx).await?;
    let row = sqlx::query("SELECT * FROM starkbot_bots($1,'session') WHERE id=$2")
        .bind(identity.credential_id).bind(bot_id).fetch_one(&mut *tx).await?;
    let result = bot_view(&row)?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(result)))
}


async fn projects(State(state): State<AppState>, identity: Identity, Path(bot_id): Path<Uuid>) -> ApiResult<Json<Value>> {
    let rows = sqlx::query("SELECT * FROM starkbot_bot_projects($1,$2,$3)")
        .bind(identity.credential_id).bind(&identity.credential_kind).bind(bot_id).fetch_all(state.pool()?).await?;
    Ok(Json(json!({"projects":rows.iter().map(project_view).collect::<ApiResult<Vec<_>>>()?,"has_more":false,"next_after":null})))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProjectInput { name: String, repo: Option<String>, source_kind: Option<String> }

fn validate_repo(repo: &str) -> ApiResult<()> {
    let mut parts = repo.split('/');
    let valid = |part: &str| !part.is_empty() && !matches!(part, "." | "..") && part.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    if repo.len() > 200 || !parts.next().is_some_and(valid) || !parts.next().is_some_and(valid) || parts.next().is_some() { return Err(ApiError::bad("repo must be owner/repository")); }
    Ok(())
}

async fn create_project(State(state): State<AppState>, identity: Identity, Path(bot_id): Path<Uuid>, Json(input): Json<ProjectInput>) -> ApiResult<(StatusCode, Json<Value>)> {
    identity.browser()?;
    let name = input.name.trim();
    if name.is_empty() || name.len() > 100 { return Err(ApiError::bad("name must contain 1..100 bytes")); }
    let source_kind = input.source_kind.as_deref().unwrap_or(if input.repo.is_some() { "repo" } else { "empty" });
    match source_kind {
        "empty" if input.repo.is_none() => (),
        "repo" => validate_repo(input.repo.as_deref().ok_or_else(|| ApiError::bad("repo projects require a repository"))?)?,
        _ => return Err(ApiError::bad("source_kind must be empty with repo=null, or repo with owner/repository")),
    }
    let mut tx = identity.transaction(&state).await?;
    let authority = sqlx::query("SELECT role FROM starkbot_bot_authority($1,$2,$3)")
        .bind(identity.credential_id).bind(&identity.credential_kind).bind(bot_id).fetch_optional(&mut *tx).await?.ok_or_else(ApiError::not_found)?;
    if authority.try_get::<String, _>("role")? == "viewer" { return Err(ApiError::forbidden()); }
    let project_id = Uuid::new_v4();
    sqlx::query("SELECT set_config('app.project_id',$1,true)").bind(project_id.to_string()).execute(&mut *tx).await?;
    sqlx::query("INSERT INTO projects(id,name,repo,source_kind,created_by,bot_id) VALUES($1,$2,$3,$4,$5,$6)")
        .bind(project_id).bind(name).bind(&input.repo).bind(source_kind).bind(identity.user_id).bind(bot_id).execute(&mut *tx).await?;
    sqlx::query("INSERT INTO project_memberships(id,project_id,user_id,role) SELECT gen_random_uuid(),$1,user_id,role FROM bot_memberships WHERE bot_id=$2 AND status='active' ON CONFLICT DO NOTHING")
        .bind(project_id).bind(bot_id).execute(&mut *tx).await?;
    let row = sqlx::query("SELECT p.id,p.name,p.repo,p.source_kind,p.created_at,c.id AS channel_id,pm.role FROM projects p JOIN channels c ON c.project_id=p.id AND c.is_default JOIN project_memberships pm ON pm.project_id=p.id AND pm.user_id=$2 WHERE p.id=$1")
        .bind(project_id).bind(identity.user_id).fetch_one(&mut *tx).await?;
    let result = project_view(&row)?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(result)))
}

fn secret_view(row: &PgRow) -> ApiResult<Value> {
    Ok(json!({
        "id": row.try_get::<Uuid, _>("id")?,
        "name": row.try_get::<String, _>("name")?,
        "metadata": row.try_get::<Value, _>("metadata")?,
        "key_version": row.try_get::<i64, _>("key_version")?,
        "created_at": row.try_get::<DateTime<Utc>, _>("created_at")?,
        "updated_at": row.try_get::<DateTime<Utc>, _>("updated_at")?,
    }))
}

fn secrets_cipher(state: &AppState) -> ApiResult<Aes256Gcm> {
    let encoded = state.config.secrets_encryption_key.as_deref().ok_or_else(|| ApiError::unavailable("SECRET_STORE_ENCRYPTION_KEY must contain a base64-encoded 32-byte key"))?;
    let key = STANDARD.decode(encoded).map_err(|_| ApiError::unavailable("SECRET_STORE_ENCRYPTION_KEY must contain a base64-encoded 32-byte key"))?;
    Aes256Gcm::new_from_slice(&key).map_err(|_| ApiError::unavailable("SECRET_STORE_ENCRYPTION_KEY must contain a base64-encoded 32-byte key"))
}

fn encrypt_secret(state: &AppState, vault_id: Uuid, secret_id: Uuid, name: &str, value: &str) -> ApiResult<String> {
    let cipher = secrets_cipher(state)?;
    let mut nonce = [0u8; 12];
    rand::rngs::OsRng.fill_bytes(&mut nonce);
    let aad = format!("starkbot:secret:v1:{vault_id}:{secret_id}:{name}:1");
    let encrypted = cipher.encrypt(Nonce::from_slice(&nonce), Payload { msg: value.as_bytes(), aad: aad.as_bytes() }).map_err(|_| ApiError::unavailable("secret encryption failed"))?;
    let mut bytes = Vec::with_capacity(nonce.len() + encrypted.len());
    bytes.extend_from_slice(&nonce); bytes.extend_from_slice(&encrypted);
    Ok(format!("v1:{}", STANDARD.encode(bytes)))
}

async fn secrets(State(state): State<AppState>, identity: Identity) -> ApiResult<Json<Value>> {
    let mut tx = identity.transaction(&state).await?;
    let rows = sqlx::query("SELECT e.* FROM secret_entries e JOIN secret_vaults v ON v.id=e.vault_id WHERE v.owner_user_id=$1 AND e.revoked_at IS NULL ORDER BY e.name")
        .bind(identity.user_id).fetch_all(&mut *tx).await?;
    tx.commit().await?;
    Ok(Json(Value::Array(rows.iter().map(secret_view).collect::<ApiResult<Vec<_>>>()?)))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SecretInput { name: String, value: String }

async fn vault_id(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, user_id: Uuid) -> ApiResult<Uuid> {
    if let Some(id) = sqlx::query_scalar::<_, Uuid>("SELECT id FROM secret_vaults WHERE owner_user_id=$1").bind(user_id).fetch_optional(&mut **tx).await? { return Ok(id); }
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO secret_vaults(id,owner_user_id) VALUES($1,$2)").bind(id).bind(user_id).execute(&mut **tx).await?;
    Ok(id)
}

async fn create_secret(State(state): State<AppState>, identity: Identity, Json(input): Json<SecretInput>) -> ApiResult<(StatusCode, Json<Value>)> {
    identity.browser()?;
    let name = input.name.trim();
    if name.is_empty() || name.len() > 200 || input.value.is_empty() || input.value.len() > 200_000 { return Err(ApiError::bad("secret name or value is invalid")); }
    let mut tx = identity.transaction(&state).await?;
    let vault = vault_id(&mut tx, identity.user_id).await?;
    let id = Uuid::new_v4();
    let ciphertext = encrypt_secret(&state, vault, id, name, &input.value)?;
    sqlx::query("INSERT INTO secret_entries(id,vault_id,name,ciphertext,created_by) VALUES($1,$2,$3,$4,$5)")
        .bind(id).bind(vault).bind(name).bind(ciphertext).bind(identity.user_id).execute(&mut *tx).await?;
    let row = sqlx::query("SELECT * FROM secret_entries WHERE id=$1").bind(id).fetch_one(&mut *tx).await?;
    let result = secret_view(&row)?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(result)))
}

async fn update_secret(State(state): State<AppState>, identity: Identity, Path(id): Path<Uuid>, Json(input): Json<SecretInput>) -> ApiResult<Json<Value>> {
    identity.browser()?;
    let name = input.name.trim();
    if name.is_empty() || name.len() > 200 || input.value.is_empty() || input.value.len() > 200_000 { return Err(ApiError::bad("secret name or value is invalid")); }
    let mut tx = identity.transaction(&state).await?;
    let row = sqlx::query("SELECT e.* FROM secret_entries e JOIN secret_vaults v ON v.id=e.vault_id WHERE e.id=$1 AND v.owner_user_id=$2 AND e.revoked_at IS NULL FOR UPDATE")
        .bind(id).bind(identity.user_id).fetch_optional(&mut *tx).await?.ok_or_else(ApiError::not_found)?;
    let vault: Uuid = row.try_get("vault_id")?;
    let ciphertext = encrypt_secret(&state, vault, id, name, &input.value)?;
    sqlx::query("UPDATE secret_entries SET name=$2,ciphertext=$3,key_version=key_version+1,updated_at=now() WHERE id=$1")
        .bind(id).bind(name).bind(ciphertext).execute(&mut *tx).await?;
    let updated = sqlx::query("SELECT * FROM secret_entries WHERE id=$1").bind(id).fetch_one(&mut *tx).await?;
    let result = secret_view(&updated)?;
    tx.commit().await?;
    Ok(Json(result))
}

async fn revoke_secret(State(state): State<AppState>, identity: Identity, Path(id): Path<Uuid>) -> ApiResult<StatusCode> {
    identity.browser()?;
    let mut tx = identity.transaction(&state).await?;
    let result = sqlx::query("UPDATE secret_entries e SET revoked_at=now(),updated_at=now() FROM secret_vaults v WHERE e.id=$1 AND e.vault_id=v.id AND v.owner_user_id=$2 AND e.revoked_at IS NULL")
        .bind(id).bind(identity.user_id).execute(&mut *tx).await?;
    if result.rows_affected() == 0 { return Err(ApiError::not_found()); }
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GrantInput { scope: String, expires_at: Option<DateTime<Utc>> }

async fn grant_vault(identity: &Identity, bot_id: Uuid, tx: &mut sqlx::Transaction<'_, sqlx::Postgres>) -> ApiResult<Uuid> {
    let authority = sqlx::query("SELECT role FROM starkbot_bot_authority($1,$2,$3)").bind(identity.credential_id).bind(&identity.credential_kind).bind(bot_id).fetch_optional(&mut **tx).await?.ok_or_else(ApiError::not_found)?;
    if authority.try_get::<String, _>("role")? != "admin" { return Err(ApiError::forbidden()); }
    vault_id(tx, identity.user_id).await
}

async fn secret_grant(State(state): State<AppState>, identity: Identity, Path(bot_id): Path<Uuid>) -> ApiResult<Json<Value>> {
    let mut tx = identity.transaction(&state).await?;
    let row = sqlx::query("SELECT g.id,g.scope,g.expires_at,g.created_at FROM bot_secret_grants g JOIN secret_vaults v ON v.id=g.vault_id WHERE g.bot_id=$1 AND v.owner_user_id=$2 AND g.revoked_at IS NULL")
        .bind(bot_id).bind(identity.user_id).fetch_optional(&mut *tx).await?;
    tx.commit().await?;
    Ok(Json(row.map(|r| json!({"id":r.try_get::<Uuid,_>("id").unwrap(),"scope":r.try_get::<String,_>("scope").unwrap(),"expires_at":r.try_get::<Option<DateTime<Utc>>,_>("expires_at").unwrap(),"created_at":r.try_get::<DateTime<Utc>,_>("created_at").unwrap()})).unwrap_or(Value::Null)))
}

async fn set_secret_grant(State(state): State<AppState>, identity: Identity, Path(bot_id): Path<Uuid>, Json(input): Json<GrantInput>) -> ApiResult<Json<Value>> {
    identity.browser()?;
    if !matches!(input.scope.as_str(), "metadata" | "use") { return Err(ApiError::bad("scope must be metadata or use")); }
    let mut tx = identity.transaction(&state).await?;
    let vault = grant_vault(&identity, bot_id, &mut tx).await?;
    let id = Uuid::new_v4();
    let row = sqlx::query("INSERT INTO bot_secret_grants(id,vault_id,bot_id,scope,granted_by,expires_at) VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT(vault_id,bot_id) DO UPDATE SET scope=EXCLUDED.scope,granted_by=EXCLUDED.granted_by,expires_at=EXCLUDED.expires_at,revoked_at=NULL RETURNING id,scope,expires_at,created_at")
        .bind(id).bind(vault).bind(bot_id).bind(&input.scope).bind(identity.user_id).bind(input.expires_at).fetch_one(&mut *tx).await?;
    let result = json!({"id":row.try_get::<Uuid,_>("id")?,"scope":row.try_get::<String,_>("scope")?,"expires_at":row.try_get::<Option<DateTime<Utc>>,_>("expires_at")?,"created_at":row.try_get::<DateTime<Utc>,_>("created_at")?});
    tx.commit().await?;
    Ok(Json(result))
}

async fn revoke_secret_grant(State(state): State<AppState>, identity: Identity, Path(bot_id): Path<Uuid>) -> ApiResult<StatusCode> {
    identity.browser()?;
    let mut tx = identity.transaction(&state).await?;
    let vault = grant_vault(&identity, bot_id, &mut tx).await?;
    sqlx::query("UPDATE bot_secret_grants SET revoked_at=now() WHERE vault_id=$1 AND bot_id=$2 AND revoked_at IS NULL").bind(vault).bind(bot_id).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}
