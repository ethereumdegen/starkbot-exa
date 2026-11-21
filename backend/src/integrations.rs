//! Organization-owned connections. Secrets are authenticated encrypted values and never HTTP data.
use crate::{
    AppState,
    auth::{ApiError, ApiResult, Principal},
    realtime,
};
use aes_gcm::{
    Aes256Gcm, KeyInit, Nonce,
    aead::{Aead, Payload},
};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{delete, get},
};
use base64::{Engine, engine::general_purpose::STANDARD};
use chrono::{DateTime, Utc};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{Postgres, Row, Transaction, postgres::PgRow};
use starkbot_buildr::{BuildrClient, ToolExecutor};
use starkbot_core::{Policy, Session};
use std::{sync::Arc, time::Duration};
use uuid::Uuid;

pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/integrations",
            get(list_integrations).post(create_integration),
        )
        .route("/integrations/{id}", delete(revoke_integration))
        .route("/projects", get(list_projects).post(create_project))
        .route("/projects/{id}", get(get_project))
        .route("/settings", get(settings))
        .route("/budget", get(get_budget).put(put_budget))
        .route("/policy", get(get_policy).put(put_policy))
        .route("/usage", get(usage))
}

#[derive(utoipa::OpenApi)]
#[openapi(
    paths(
        list_integrations,
        create_integration,
        revoke_integration,
        list_projects,
        create_project,
        get_project,
        settings,
        get_budget,
        put_budget,
        get_policy,
        put_policy,
        usage
    ),
    components(schemas(ConnectionInput, ProjectInput, Budget, Policy))
)]
pub struct IntegrationDoc;

#[derive(Deserialize)]
struct ResourcePath {
    id: Uuid,
}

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

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct ProjectInput {
    name: String,
    /// owner/repository for repo sources; absent or null for explicitly empty projects.
    repo: Option<String>,
    /// Source kind: empty or repo. A repository name alone does not prove upstream access.
    #[serde(default = "empty_source")]
    source_kind: String,
    integration_id: Option<Uuid>,
    /// Optional verification of an existing workspace, not adoption or assignment.
    workspace_id: Option<Uuid>,
}

fn empty_source() -> String {
    "empty".into()
}

#[derive(Default, Deserialize, utoipa::IntoParams)]
struct ProjectPage {
    after: Option<Uuid>,
    limit: Option<i64>,
}

#[derive(Clone, Default, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Budget {
    /// UTC calendar-month reported input plus output token limit; null disables the limit.
    /// In-flight requests may exceed the limit. This is not an upstream billing or cost cap.
    pub monthly_token_limit: Option<u64>,
}

fn connection_view(row: &PgRow) -> ApiResult<Value> {
    Ok(json!({
        "id": row.try_get::<Uuid,_>("id")?,
        "kind": row.try_get::<String,_>("kind")?,
        "name": row.try_get::<String,_>("name")?,
        "metadata": row.try_get::<Value,_>("metadata")?,
        "version": row.try_get::<i64,_>("version")?,
        "created_at": row.try_get::<DateTime<Utc>,_>("created_at")?,
    }))
}

fn project_view(row: &PgRow) -> ApiResult<Value> {
    Ok(json!({
        "id": row.try_get::<Uuid,_>("id")?,
        "name": row.try_get::<String,_>("name")?,
        "repo": row.try_get::<Option<String>,_>("repo")?,
        "source_kind": row.try_get::<String,_>("source_kind")?,
        "integration_id": row.try_get::<Option<Uuid>,_>("integration_id")?,
        "channel_id": row.try_get::<Uuid,_>("channel_id")?,
        "created_at": row.try_get::<DateTime<Utc>,_>("created_at")?,
    }))
}

fn encryption_cipher(state: &AppState) -> ApiResult<Aes256Gcm> {
    let encoded = state.config.encryption_key.as_deref().ok_or_else(|| {
        ApiError::unavailable(
            "INTEGRATION_ENCRYPTION_KEY must contain a base64-encoded 32-byte key",
        )
    })?;
    let key = STANDARD.decode(encoded).map_err(|_| {
        ApiError::unavailable(
            "INTEGRATION_ENCRYPTION_KEY must contain a base64-encoded 32-byte key",
        )
    })?;
    Aes256Gcm::new_from_slice(&key).map_err(|_| {
        ApiError::unavailable(
            "INTEGRATION_ENCRYPTION_KEY must contain a base64-encoded 32-byte key",
        )
    })
}

fn associated_data(org_id: Uuid, id: Uuid, kind: &str, version: i64) -> String {
    format!("starkbot:integration:v1:{org_id}:{id}:{kind}:{version}")
}

pub(crate) fn encrypt_secret(
    state: &AppState,
    org_id: Uuid,
    id: Uuid,
    kind: &str,
    secret: &str,
) -> ApiResult<String> {
    let cipher = encryption_cipher(state)?;
    let mut nonce = [0u8; 12];
    rand::rngs::OsRng.fill_bytes(&mut nonce);
    let aad = associated_data(org_id, id, kind, 1);
    let encrypted = cipher
        .encrypt(
            Nonce::from_slice(&nonce),
            Payload {
                msg: secret.as_bytes(),
                aad: aad.as_bytes(),
            },
        )
        .map_err(|_| ApiError::unavailable("integration encryption failed"))?;
    let mut bytes = Vec::with_capacity(nonce.len() + encrypted.len());
    bytes.extend_from_slice(&nonce);
    bytes.extend_from_slice(&encrypted);
    Ok(format!("v1:{}", STANDARD.encode(bytes)))
}

fn decrypt_secret(state: &AppState, row: &PgRow) -> ApiResult<String> {
    let ciphertext: String = row.try_get("secret_ciphertext")?;
    let encoded = ciphertext.strip_prefix("v1:").ok_or_else(|| {
        ApiError::unavailable(
            "unsupported integration encryption version; reconnect the integration",
        )
    })?;
    let bytes = STANDARD.decode(encoded).map_err(|_| {
        ApiError::unavailable("stored integration credential is invalid; reconnect the integration")
    })?;
    if bytes.len() < 28 {
        return Err(ApiError::unavailable(
            "stored integration credential is invalid; reconnect the integration",
        ));
    }
    let org_id: Uuid = row.try_get("org_id")?;
    let id: Uuid = row.try_get("id")?;
    let kind: String = row.try_get("kind")?;
    let version: i64 = row.try_get("version")?;
    let aad = associated_data(org_id, id, &kind, version);
    let decrypted = encryption_cipher(state)?
        .decrypt(
            Nonce::from_slice(&bytes[..12]),
            Payload {
                msg: &bytes[12..],
                aad: aad.as_bytes(),
            },
        )
        .map_err(|_| {
            ApiError::unavailable(
                "integration credential could not be decrypted; check the encryption key",
            )
        })?;
    String::from_utf8(decrypted)
        .map_err(|_| ApiError::unavailable("stored integration credential is invalid"))
}

/// The operator fixes the Buildr destination; callers cannot supply a credential destination.
fn buildr_origin(state: &AppState) -> ApiResult<String> {
    let url = reqwest::Url::parse(&state.config.buildr_base_url)
        .map_err(|_| ApiError::unavailable("configured Buildr origin is invalid"))?;
    let loopback = matches!(
        url.host_str(),
        Some("localhost" | "127.0.0.1" | "[::1]" | "::1")
    );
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

async fn buildr_identity(client: &BuildrClient) -> ApiResult<String> {
    let identity = client.whoami().await.map_err(|_| {
        ApiError::new(
            StatusCode::BAD_GATEWAY,
            "integration_verification_failed",
            "Buildr could not verify the credential; check the key and upstream availability",
        )
    })?;
    identity["sub"]
        .as_str()
        .filter(|sub| !sub.is_empty() && sub.len() <= 512)
        .map(str::to_owned)
        .ok_or_else(|| {
            ApiError::new(
                StatusCode::BAD_GATEWAY,
                "integration_verification_failed",
                "Buildr did not return a valid owner identity",
            )
        })
}

/// A read-only authenticated provider operation verifies the key against a fixed public origin.
async fn provider_metadata(kind: &str, secret: &str) -> ApiResult<Value> {
    let (origin, endpoint) = match kind {
        "openai" => ("https://api.openai.com", "https://api.openai.com/v1/models"),
        "anthropic" => (
            "https://api.anthropic.com",
            "https://api.anthropic.com/v1/models?limit=1",
        ),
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
        request
            .header("x-api-key", secret)
            .header("anthropic-version", "2023-06-01")
    };
    let mut response = request.send().await.map_err(|_| {
        ApiError::new(
            StatusCode::BAD_GATEWAY,
            "integration_verification_failed",
            "provider credential verification could not reach the provider",
        )
    })?;
    if !response.status().is_success() {
        return Err(ApiError::bad(
            "provider rejected credential verification; the key must permit the provider models API",
        ));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| {
        ApiError::new(
            StatusCode::BAD_GATEWAY,
            "integration_verification_failed",
            "provider verification response was interrupted",
        )
    })? {
        if bytes.len() + chunk.len() > 1024 * 1024 {
            return Err(ApiError::new(
                StatusCode::BAD_GATEWAY,
                "integration_verification_failed",
                "provider verification response exceeded its limit",
            ));
        }
        bytes.extend_from_slice(&chunk);
    }
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| {
        ApiError::new(
            StatusCode::BAD_GATEWAY,
            "integration_verification_failed",
            "provider verification returned invalid JSON",
        )
    })?;
    if !value["data"].is_array() {
        return Err(ApiError::new(
            StatusCode::BAD_GATEWAY,
            "integration_verification_failed",
            "provider verification returned an invalid model list",
        ));
    }
    Ok(json!({"origin":origin,"verified_at":Utc::now(),"verification":"authenticated_models_list"}))
}

/// List active org connections. Credentials and encrypted ciphertext are never returned.
#[utoipa::path(
    get, path="/api/v2/orgs/{org_id}/integrations",
    params(("org_id"=Uuid,Path)),
    responses(
        (status=200,description="Array of metadata objects: id, kind, name, metadata, version, created_at. Buildr metadata includes verified owner_subject and origin; provider metadata includes origin and verification time.",body=[Value]),
        (status=403,description="Active organization membership required"),
        (status=503,description="Database unavailable")
    ),
    tag="Integrations"
)]
async fn list_integrations(
    State(state): State<AppState>,
    principal: Principal,
) -> ApiResult<Json<Vec<Value>>> {
    let mut tx = principal.transaction(&state).await?;
    let rows = sqlx::query("SELECT id,kind,name,metadata,version,created_at FROM org_integrations WHERE org_id=$1 AND revoked_at IS NULL ORDER BY created_at,id")
        .bind(principal.org_id).fetch_all(&mut *tx).await?;
    let result = rows
        .iter()
        .map(connection_view)
        .collect::<ApiResult<Vec<_>>>()?;
    tx.commit().await?;
    Ok(Json(result))
}

/// Administrators connect a credential after real upstream verification. One active connection per kind.
/// Browser cookie requests require CSRF. Revoke an existing connection before replacing it.
#[utoipa::path(
    post, path="/api/v2/orgs/{org_id}/integrations",
    params(("org_id"=Uuid,Path)), request_body=ConnectionInput,
    responses(
        (status=201,description="Metadata only: id, kind, name, metadata, version, created_at. Never includes the supplied secret.",body=Value),
        (status=400,description="Invalid input or provider rejected credential verification"),
        (status=403,description="Current organization administrator authority required"),
        (status=409,description="An active connection of this kind already exists"),
        (status=502,description="Upstream verification failed"),
        (status=503,description="Database, approved origin, or encryption configuration unavailable")
    ),
    tag="Integrations"
)]
async fn create_integration(
    State(state): State<AppState>,
    principal: Principal,
    Json(input): Json<ConnectionInput>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    principal.admin()?;
    principal.refresh(&state).await?.admin()?;
    if !matches!(input.kind.as_str(), "buildr" | "openai" | "anthropic") {
        return Err(ApiError::bad("kind must be buildr, openai or anthropic"));
    }
    if input.secret.trim().is_empty()
        || input.secret.len() > 16_384
        || input.secret.chars().any(char::is_control)
    {
        return Err(ApiError::bad(
            "secret must be a nonempty credential without control characters, at most 16384 bytes",
        ));
    }
    let name = input.name.as_deref().unwrap_or(&input.kind).trim();
    if name.is_empty() || name.len() > 100 {
        return Err(ApiError::bad("integration name must contain 1..100 bytes"));
    }
    let id = Uuid::new_v4();
    let encrypted = encrypt_secret(&state, principal.org_id, id, &input.kind, &input.secret)?;
    let metadata = if input.kind == "buildr" {
        let client = buildr_client(&state, &input.secret)?;
        let subject = buildr_identity(&client).await?;
        json!({"origin":buildr_origin(&state)?,"owner_subject":subject,"verified_at":Utc::now(),"authorization":"delegated_personal_account"})
    } else {
        provider_metadata(&input.kind, &input.secret).await?
    };
    // No database transaction is held while an upstream credential is verified.
    let principal = principal.refresh(&state).await?;
    principal.admin()?;
    let mut tx = principal.transaction(&state).await?;
    let row = sqlx::query("INSERT INTO org_integrations(id,org_id,kind,name,secret_ciphertext,metadata,created_by) VALUES($1,$2,$3,$4,$5,$6,$7) RETURNING id,kind,name,metadata,version,created_at")
        .bind(id).bind(principal.org_id).bind(&input.kind).bind(name).bind(encrypted)
        .bind(metadata).bind(principal.user_id).fetch_one(&mut *tx).await?;
    let result = connection_view(&row)?;
    emit_org(
        &mut tx,
        principal.org_id,
        "integration.created",
        result.clone(),
    )
    .await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(result)))
}

/// Administrators revoke a connection without deleting credential history.
#[utoipa::path(
    delete, path="/api/v2/orgs/{org_id}/integrations/{id}",
    params(("org_id"=Uuid,Path),("id"=Uuid,Path)),
    responses(
        (status=204,description="Connection revoked"),
        (status=403,description="Current organization administrator authority required"),
        (status=404,description="Active connection not found in this organization")
    ),
    tag="Integrations"
)]
async fn revoke_integration(
    State(state): State<AppState>,
    principal: Principal,
    Path(path): Path<ResourcePath>,
) -> ApiResult<StatusCode> {
    let principal = principal.refresh(&state).await?;
    principal.admin()?;
    let mut tx = principal.transaction(&state).await?;
    let changed = sqlx::query("UPDATE org_integrations SET revoked_at=now(),version=version+1 WHERE org_id=$1 AND id=$2 AND revoked_at IS NULL")
        .bind(principal.org_id).bind(path.id).execute(&mut *tx).await?;
    if changed.rows_affected() == 0 {
        return Err(ApiError::not_found());
    }
    emit_org(
        &mut tx,
        principal.org_id,
        "integration.revoked",
        json!({"id":path.id}),
    )
    .await?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

fn validate_repo(repo: &str) -> ApiResult<()> {
    let parts: Vec<_> = repo.split('/').collect();
    if repo.len() > 200
        || parts.len() != 2
        || parts.iter().any(|part| {
            part.is_empty()
                || matches!(*part, "." | "..")
                || !part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        })
    {
        return Err(ApiError::bad("repo must be owner/repository"));
    }
    Ok(())
}

#[utoipa::path(
    get, path="/api/v2/orgs/{org_id}/projects",
    params(("org_id"=Uuid,Path), ProjectPage),
    responses((status=200,description="Bounded project directory with projects, has_more and next_after",body=Value)),
    tag="Projects"
)]
async fn list_projects(
    State(state): State<AppState>,
    principal: Principal,
    Query(page): Query<ProjectPage>,
) -> ApiResult<Json<Value>> {
    let mut tx = principal.transaction(&state).await?;
    let limit = page.limit.unwrap_or(50).clamp(1, 100);
    let rows = sqlx::query("SELECT p.id,p.name,p.repo,p.source_kind,p.integration_id,p.created_at,c.id AS channel_id FROM projects p JOIN channels c ON c.org_id=p.org_id AND c.project_id=p.id WHERE p.org_id=$1 AND ($2::uuid IS NULL OR (p.created_at,p.id)>(SELECT created_at,id FROM projects WHERE org_id=$1 AND id=$2)) ORDER BY p.created_at,p.id LIMIT $3")
        .bind(principal.org_id).bind(page.after).bind(limit+1).fetch_all(&mut *tx).await?;
    let mut projects = rows
        .iter()
        .map(project_view)
        .collect::<ApiResult<Vec<_>>>()?;
    let has_more = projects.len() > limit as usize;
    projects.truncate(limit as usize);
    let next_after = if has_more {
        projects.last().map(|p| p["id"].clone())
    } else {
        None
    };
    tx.commit().await?;
    Ok(Json(
        json!({"projects":projects,"has_more":has_more,"next_after":next_after}),
    ))
}

#[utoipa::path(
    get, path="/api/v2/orgs/{org_id}/projects/{id}",
    params(("org_id"=Uuid,Path),("id"=Uuid,Path)),
    responses((status=200,body=Value),(status=404,description="Project not found in organization")),
    tag="Projects"
)]
async fn get_project(
    State(state): State<AppState>,
    principal: Principal,
    Path(path): Path<ResourcePath>,
) -> ApiResult<Json<Value>> {
    let mut tx = principal.transaction(&state).await?;
    let row = sqlx::query("SELECT p.id,p.name,p.repo,p.source_kind,p.integration_id,p.created_at,c.id AS channel_id FROM projects p JOIN channels c ON c.org_id=p.org_id AND c.project_id=p.id WHERE p.org_id=$1 AND p.id=$2")
        .bind(principal.org_id).bind(path.id).fetch_optional(&mut *tx).await?
        .ok_or_else(ApiError::not_found)?;
    let result = project_view(&row)?;
    tx.commit().await?;
    Ok(Json(result))
}

/// Create metadata and its exact-name chat atomically; compute is never provisioned here.
#[utoipa::path(
    post, path="/api/v2/orgs/{org_id}/projects",
    params(("org_id"=Uuid,Path)), request_body=ProjectInput,
    responses((status=201,body=Value),(status=400,description="Invalid source or explicit Buildr binding")),
    tag="Projects"
)]
async fn create_project(
    State(state): State<AppState>,
    principal: Principal,
    Json(input): Json<ProjectInput>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    principal.control()?;
    let name = input.name.trim();
    if name.is_empty() || name.len() > 200 {
        return Err(ApiError::bad("project name must contain 1..200 bytes"));
    }
    match input.source_kind.as_str() {
        "empty" if input.repo.is_none() => (),
        "repo" => validate_repo(
            input
                .repo
                .as_deref()
                .ok_or_else(|| ApiError::bad("repo projects require a repository"))?,
        )?,
        _ => {
            return Err(ApiError::bad(
                "source_kind must be empty with repo=null, or repo with owner/repository",
            ));
        }
    }
    if input.workspace_id.is_some() && input.integration_id.is_none() {
        return Err(ApiError::bad(
            "workspace verification requires an explicit Buildr integration",
        ));
    }
    let mut tx = principal.transaction(&state).await?;
    let connection = if let Some(integration_id) = input.integration_id {
        Some(sqlx::query("SELECT * FROM org_integrations WHERE org_id=$1 AND id=$2 AND kind='buildr' AND revoked_at IS NULL")
            .bind(principal.org_id).bind(integration_id).fetch_optional(&mut *tx).await?
            .ok_or_else(|| ApiError::bad("project requires an active Buildr integration in this organization"))?)
    } else {
        None
    };
    tx.commit().await?;
    if let (Some(workspace_id), Some(connection)) = (input.workspace_id, connection.as_ref()) {
        let metadata: Value = connection.try_get("metadata")?;
        if metadata["origin"].as_str() != Some(buildr_origin(&state)?.as_str()) {
            return Err(ApiError::conflict(
                "approved Buildr origin changed; reconnect the integration",
            ));
        }
        let secret = decrypt_secret(&state, connection)?;
        let client = buildr_client(&state, &secret)?;
        verify_owner(&client, connection).await?;
        client.verify_workspace(workspace_id, input.repo.as_deref().unwrap_or("")).await
            .map_err(|_| ApiError::bad("Buildr could not verify workspace ownership and the requested repository/empty binding"))?;
    }
    let principal = principal.refresh(&state).await?;
    principal.control()?;
    let mut tx = principal.transaction(&state).await?;
    if let Some(connection) = connection.as_ref() {
        let version: i64 = connection.try_get("version")?;
        let live = sqlx::query("SELECT id FROM org_integrations WHERE org_id=$1 AND id=$2 AND version=$3 AND kind='buildr' AND revoked_at IS NULL FOR SHARE")
            .bind(principal.org_id).bind(input.integration_id).bind(version).fetch_optional(&mut *tx).await?;
        if live.is_none() {
            return Err(ApiError::conflict(
                "Buildr connection changed while the project was being created",
            ));
        }
    }
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO projects(id,org_id,name,repo,source_kind,integration_id,created_by) VALUES($1,$2,$3,$4,$5,$6,$7)")
        .bind(id).bind(principal.org_id).bind(name).bind(&input.repo)
        .bind(&input.source_kind).bind(input.integration_id).bind(principal.user_id)
        .execute(&mut *tx).await?;
    let row = sqlx::query("SELECT p.id,p.name,p.repo,p.source_kind,p.integration_id,p.created_at,c.id AS channel_id FROM projects p JOIN channels c ON c.org_id=p.org_id AND c.project_id=p.id WHERE p.org_id=$1 AND p.id=$2")
        .bind(principal.org_id).bind(id).fetch_one(&mut *tx).await?;
    let result = project_view(&row)?;
    let channel: Value = sqlx::query_scalar("SELECT to_jsonb(c)||jsonb_build_object('read_position','0','last_position','0','unread_count','0') FROM channels c WHERE org_id=$1 AND project_id=$2")
        .bind(principal.org_id).bind(id).fetch_one(&mut *tx).await?;
    emit_org(
        &mut tx,
        principal.org_id,
        "org.channel_created",
        json!({"channel":channel}),
    )
    .await?;
    emit_org(&mut tx, principal.org_id, "project.created", result.clone()).await?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(result)))
}

async fn emit_org(
    tx: &mut Transaction<'_, Postgres>,
    org_id: Uuid,
    kind: &str,
    data: Value,
) -> ApiResult<()> {
    realtime::emit(tx, org_id, "org", org_id, kind, data)
        .await
        .map_err(|_| ApiError::unavailable("organization event could not be persisted"))?;
    Ok(())
}

pub async fn budget_in_tx(tx: &mut Transaction<'_, Postgres>, org_id: Uuid) -> ApiResult<Budget> {
    let value: Option<Value> =
        sqlx::query_scalar("SELECT budget FROM org_settings WHERE org_id=$1")
            .bind(org_id)
            .fetch_optional(&mut **tx)
            .await?;
    Ok(serde_json::from_value(value.unwrap_or_else(|| json!({})))?)
}

pub async fn policy_in_tx(tx: &mut Transaction<'_, Postgres>, org_id: Uuid) -> ApiResult<Policy> {
    let value: Option<Value> =
        sqlx::query_scalar("SELECT policy FROM org_settings WHERE org_id=$1")
            .bind(org_id)
            .fetch_optional(&mut **tx)
            .await?;
    Ok(serde_json::from_value(value.unwrap_or_else(|| json!({})))?)
}

async fn usage_in_tx(tx: &mut Transaction<'_, Postgres>, org_id: Uuid) -> ApiResult<Value> {
    let budget = budget_in_tx(tx, org_id).await?;
    let row = sqlx::query("SELECT date_trunc('month',now() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC' AS period_start, COALESCE(SUM((usage->>'input_tokens')::bigint),0)::bigint AS input_tokens, COALESCE(SUM((usage->>'output_tokens')::bigint),0)::bigint AS output_tokens, COALESCE(SUM((usage->>'cache_read_tokens')::bigint),0)::bigint AS cache_read_tokens, COALESCE(SUM((usage->>'cache_write_tokens')::bigint),0)::bigint AS cache_write_tokens FROM runs WHERE org_id=$1 AND created_at >= date_trunc('month',now() AT TIME ZONE 'UTC') AT TIME ZONE 'UTC'")
        .bind(org_id).fetch_one(&mut **tx).await?;
    let input: i64 = row.try_get("input_tokens")?;
    let output: i64 = row.try_get("output_tokens")?;
    let total = input.saturating_add(output).max(0) as u64;
    Ok(json!({
        "period_start":row.try_get::<DateTime<Utc>,_>("period_start")?,
        "input_tokens":input,"output_tokens":output,
        "cache_read_tokens":row.try_get::<i64,_>("cache_read_tokens")?,
        "cache_write_tokens":row.try_get::<i64,_>("cache_write_tokens")?,
        "total_tokens":total,"monthly_token_limit":budget.monthly_token_limit,
        "limit_reached":budget.monthly_token_limit.is_some_and(|limit| total >= limit),
        "accounting":"reported_input_plus_output_tokens; not a provider invoice or guaranteed spend cap"
    }))
}

/// Check before every new model effect. In-flight calls may finish above a token budget.
pub async fn execution_allowed(tx: &mut Transaction<'_, Postgres>, org_id: Uuid) -> ApiResult<()> {
    let usage = usage_in_tx(tx, org_id).await?;
    if usage["limit_reached"] == true {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "budget_exhausted",
            "organization monthly token budget is exhausted",
        ));
    }
    Ok(())
}

#[utoipa::path(
    get, path="/api/v2/orgs/{org_id}/settings",
    params(("org_id"=Uuid,Path)),
    responses(
        (status=200,description="Object containing budget (Budget) and policy (Policy). Missing settings default to no token limit and all effect permissions false.",body=Value),
        (status=403,description="Active organization membership required")
    ),
    tag="Organization settings"
)]
async fn settings(State(state): State<AppState>, principal: Principal) -> ApiResult<Json<Value>> {
    let mut tx = principal.transaction(&state).await?;
    let budget = budget_in_tx(&mut tx, principal.org_id).await?;
    let policy = policy_in_tx(&mut tx, principal.org_id).await?;
    tx.commit().await?;
    Ok(Json(json!({"budget":budget,"policy":policy})))
}

#[utoipa::path(
    get, path="/api/v2/orgs/{org_id}/budget",
    params(("org_id"=Uuid,Path)),
    responses((status=200,body=Budget),(status=403,description="Active organization membership required")),
    tag="Organization settings"
)]
async fn get_budget(
    State(state): State<AppState>,
    principal: Principal,
) -> ApiResult<Json<Budget>> {
    let mut tx = principal.transaction(&state).await?;
    let value = budget_in_tx(&mut tx, principal.org_id).await?;
    tx.commit().await?;
    Ok(Json(value))
}

/// Administrators replace the UTC calendar-month token budget; null removes the limit.
#[utoipa::path(
    put, path="/api/v2/orgs/{org_id}/budget",
    params(("org_id"=Uuid,Path)), request_body=Budget,
    responses(
        (status=200,body=Budget),
        (status=400,description="Limit must fit a signed 64-bit token counter"),
        (status=403,description="Current organization administrator authority required")
    ),
    tag="Organization settings"
)]
async fn put_budget(
    State(state): State<AppState>,
    principal: Principal,
    Json(budget): Json<Budget>,
) -> ApiResult<Json<Budget>> {
    let principal = principal.refresh(&state).await?;
    principal.admin()?;
    if budget
        .monthly_token_limit
        .is_some_and(|limit| limit > i64::MAX as u64)
    {
        return Err(ApiError::bad(
            "monthly_token_limit must fit a signed 64-bit token counter",
        ));
    }
    let mut tx = principal.transaction(&state).await?;
    sqlx::query("INSERT INTO org_settings(org_id,budget,policy,updated_at) VALUES($1,$2,'{}',now()) ON CONFLICT(org_id) DO UPDATE SET budget=EXCLUDED.budget,updated_at=now()")
        .bind(principal.org_id).bind(serde_json::to_value(&budget)?).execute(&mut *tx).await?;
    emit_org(
        &mut tx,
        principal.org_id,
        "budget.updated",
        serde_json::to_value(&budget)?,
    )
    .await?;
    tx.commit().await?;
    Ok(Json(budget))
}

#[utoipa::path(
    get, path="/api/v2/orgs/{org_id}/policy",
    params(("org_id"=Uuid,Path)),
    responses((status=200,body=Policy),(status=403,description="Active organization membership required")),
    tag="Organization settings"
)]
async fn get_policy(
    State(state): State<AppState>,
    principal: Principal,
) -> ApiResult<Json<Policy>> {
    let mut tx = principal.transaction(&state).await?;
    let value = policy_in_tx(&mut tx, principal.org_id).await?;
    tx.commit().await?;
    Ok(Json(value))
}

/// Administrators replace organization effect policy. Session policy cannot broaden it.
#[utoipa::path(
    put, path="/api/v2/orgs/{org_id}/policy",
    params(("org_id"=Uuid,Path)), request_body=Policy,
    responses((status=200,body=Policy),(status=403,description="Current organization administrator authority required")),
    tag="Organization settings"
)]
async fn put_policy(
    State(state): State<AppState>,
    principal: Principal,
    Json(policy): Json<Policy>,
) -> ApiResult<Json<Policy>> {
    let principal = principal.refresh(&state).await?;
    principal.admin()?;
    let mut tx = principal.transaction(&state).await?;
    sqlx::query("INSERT INTO org_settings(org_id,budget,policy,updated_at) VALUES($1,'{}',$2,now()) ON CONFLICT(org_id) DO UPDATE SET policy=EXCLUDED.policy,updated_at=now()")
        .bind(principal.org_id).bind(serde_json::to_value(&policy)?).execute(&mut *tx).await?;
    emit_org(
        &mut tx,
        principal.org_id,
        "policy.updated",
        serde_json::to_value(&policy)?,
    )
    .await?;
    tx.commit().await?;
    Ok(Json(policy))
}

/// Report persisted model usage for runs created in the current UTC calendar month, not an upstream invoice.
#[utoipa::path(
    get, path="/api/v2/orgs/{org_id}/usage",
    params(("org_id"=Uuid,Path)),
    responses(
        (status=200,description="Object: period_start, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, total_tokens (input+output), nullable monthly_token_limit, limit_reached, accounting. In-flight calls may exceed the limit.",body=Value),
        (status=403,description="Active organization membership required")
    ),
    tag="Organization settings"
)]
async fn usage(State(state): State<AppState>, principal: Principal) -> ApiResult<Json<Value>> {
    let mut tx = principal.transaction(&state).await?;
    let value = usage_in_tx(&mut tx, principal.org_id).await?;
    tx.commit().await?;
    Ok(Json(value))
}

async fn verify_owner(client: &BuildrClient, connection: &PgRow) -> ApiResult<()> {
    let subject = buildr_identity(client).await?;
    let metadata: Value = connection.try_get("metadata")?;
    if metadata["owner_subject"].as_str() != Some(subject.as_str()) {
        return Err(ApiError::conflict(
            "Buildr credential owner changed; reconnect and explicitly rebind the project",
        ));
    }
    Ok(())
}

/// Resolve only live org-owned credentials. Never inherit deployment-global funding or clients.
/// Caller must independently validate the initiating actor before execution boundaries.
pub async fn state_for_session(state: &AppState, session: &Session) -> ApiResult<AppState> {
    resolve_session_state(state, session, true, None).await
}

/// Recovered execution uses its exact persisted funding, including intentionally absent compute.
pub async fn state_for_run(
    state: &AppState,
    session: &Session,
    run_id: Uuid,
) -> ApiResult<AppState> {
    resolve_session_state(state, session, true, Some(run_id)).await
}

/// Resolve only the current project Buildr credential for observation and cleanup.
/// Model keys and token budgets are not prerequisites for diff or known-job reconciliation.
/// This grants no historical actor authority and must not be used to launch new model work.
pub async fn state_for_remote_session(state: &AppState, session: &Session) -> ApiResult<AppState> {
    resolve_session_state(state, session, false, None).await
}

async fn resolve_session_state(
    state: &AppState,
    session: &Session,
    require_provider: bool,
    run_id: Option<Uuid>,
) -> ApiResult<AppState> {
    if require_provider
        && (!matches!(session.provider.as_deref(), Some("openai" | "anthropic"))
            || session.model.as_deref().is_none_or(str::is_empty))
    {
        return Err(ApiError::bad(
            "configure a provider and model in this session before sending",
        ));
    }
    let project_id = session
        .project_id
        .ok_or_else(|| ApiError::bad("session requires an explicit organization project"))?;
    let mut tx = state.pool()?.begin().await?;
    sqlx::query("SELECT set_config('starkbot.org_id',$1,true)")
        .bind(session.org_id.to_string())
        .execute(&mut *tx)
        .await?;
    let project = sqlx::query(
        "SELECT repo,source_kind,integration_id FROM projects WHERE org_id=$1 AND id=$2",
    )
    .bind(session.org_id)
    .bind(project_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(ApiError::not_found)?;
    let source: String = project.try_get("source_kind")?;
    let repo: Option<String> = project.try_get("repo")?;
    if !((source == "empty" && repo.is_none() && session.repo.is_empty())
        || (source == "repo" && repo.as_deref() == Some(session.repo.as_str())))
    {
        return Err(ApiError::conflict(
            "session repository does not match its explicit project binding",
        ));
    }
    let explicit_buildr: Option<Uuid> = project.try_get("integration_id")?;
    let (buildr, provider) = if let Some(run_id) = run_id {
        let run = sqlx::query("SELECT integration_id,integration_version,provider_integration_id,provider_integration_version FROM runs WHERE org_id=$1 AND session_id=$2 AND id=$3")
            .bind(session.org_id).bind(session.id).bind(run_id).fetch_optional(&mut *tx).await?
            .ok_or_else(ApiError::not_found)?;
        let buildr_id: Option<Uuid> = run.try_get("integration_id")?;
        let buildr_version: Option<i64> = run.try_get("integration_version")?;
        if buildr_id.is_some() != buildr_version.is_some() {
            return Err(ApiError::conflict("run has incomplete Buildr funding"));
        }
        let buildr = if let Some(id) = buildr_id {
            Some(sqlx::query("SELECT * FROM org_integrations WHERE org_id=$1 AND id=$2 AND version=$3 AND kind='buildr' AND revoked_at IS NULL")
                .bind(session.org_id).bind(id).bind(buildr_version).fetch_optional(&mut *tx).await?
                .ok_or_else(|| ApiError::unavailable("run Buildr funding is revoked or changed; reconnecting cannot replace historical funding"))?)
        } else {
            None
        };
        let provider_id: Option<Uuid> = run.try_get("provider_integration_id")?;
        let provider_version: Option<i64> = run.try_get("provider_integration_version")?;
        let provider = sqlx::query("SELECT * FROM org_integrations WHERE org_id=$1 AND id=$2 AND version=$3 AND kind=$4 AND revoked_at IS NULL")
            .bind(session.org_id).bind(provider_id).bind(provider_version).bind(session.provider.as_deref())
            .fetch_optional(&mut *tx).await?
            .ok_or_else(|| ApiError::unavailable("run provider funding is missing, revoked or changed"))?;
        (buildr, Some(provider))
    } else {
        let buildr = if let Some(id) = explicit_buildr {
            Some(sqlx::query("SELECT * FROM org_integrations WHERE org_id=$1 AND id=$2 AND kind='buildr' AND revoked_at IS NULL")
                .bind(session.org_id).bind(id).fetch_optional(&mut *tx).await?
                .ok_or_else(|| ApiError::unavailable("project Buildr integration is missing or revoked; an administrator must explicitly rebind it"))?)
        } else {
            sqlx::query("SELECT * FROM org_integrations WHERE org_id=$1 AND kind='buildr' AND revoked_at IS NULL ORDER BY id LIMIT 1")
                .bind(session.org_id).fetch_optional(&mut *tx).await?
        };
        let provider = if require_provider {
            Some(sqlx::query("SELECT * FROM org_integrations WHERE org_id=$1 AND kind=$2 AND revoked_at IS NULL")
                .bind(session.org_id).bind(session.provider.as_deref()).fetch_optional(&mut *tx).await?
                .ok_or_else(|| ApiError::unavailable("organization provider integration is missing; an administrator must connect a provider key"))?)
        } else {
            None
        };
        (buildr, provider)
    };
    if !require_provider && buildr.is_none() {
        return Err(ApiError::unavailable(
            "connect an organization Buildr integration in Settings before using remote workspaces or coding tools",
        ));
    }
    tx.commit().await?;
    scoped_connections(
        state,
        session.provider.as_deref(),
        buildr.as_ref(),
        provider.as_ref(),
    )
}

fn scoped_connections(
    state: &AppState,
    provider_kind: Option<&str>,
    buildr: Option<&PgRow>,
    provider: Option<&PgRow>,
) -> ApiResult<AppState> {
    let mut config = (*state.config).clone();
    // Redaction is not spending authority: retain existing secret masks while clearing every key.
    config.buildr_api_key = None;
    config.openai_key = None;
    config.anthropic_key = None;
    // Buildr configuration is intentionally not required for provider-only conversation.
    config.openai_base_url = "https://api.openai.com/v1".into();
    config.anthropic_base_url = "https://api.anthropic.com/v1".into();
    let client = if let Some(buildr) = buildr {
        let metadata: Value = buildr.try_get("metadata")?;
        let origin = buildr_origin(state)?;
        if metadata["origin"].as_str() != Some(origin.as_str()) {
            return Err(ApiError::conflict(
                "approved Buildr origin changed; reconnect the integration",
            ));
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
        config.secrets.push(key.clone());
        match provider_kind {
            Some("openai") => config.openai_key = Some(key),
            Some("anthropic") => config.anthropic_key = Some(key),
            _ => return Err(ApiError::bad("unsupported session provider")),
        }
    }
    let mut scoped = state.clone();
    scoped.config = Arc::new(config);
    scoped.executor = client.clone().map(ToolExecutor::new);
    scoped.buildr = client;
    Ok(scoped)
}
