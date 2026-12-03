use crate::{
    AppState,
    auth::{ApiError, ApiResult, Identity, Principal, key_hash},
    identity::{new_key, random_token},
};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{delete, get, patch, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::Row;
use uuid::Uuid;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/v2/projects", get(list).post(create))
        .route("/api/v2/projects/{project_id}", get(detail))
        .route("/api/v2/projects/{project_id}/members", get(members))
        .route(
            "/api/v2/projects/{project_id}/members/{id}",
            patch(update_member).delete(remove_member),
        )
        .route(
            "/api/v2/projects/{project_id}/invitations",
            get(invitations).post(invite),
        )
        .route(
            "/api/v2/projects/{project_id}/invitations/{id}",
            delete(revoke_invite),
        )
        .route("/auth/invites/{token}", get(invite_context))
        .route("/api/v2/invitations/accept", post(accept_invite))
        .route(
            "/api/v2/projects/{project_id}/keys",
            get(keys).post(create_key),
        )
        .route(
            "/api/v2/projects/{project_id}/keys/{id}",
            delete(revoke_key),
        )
        .layer(axum::middleware::map_response(
            crate::auth::private_response,
        ))
}
pub async fn list_for_identity(state: &AppState, identity: &Identity) -> ApiResult<Vec<Value>> {
    let rows = sqlx::query("SELECT * FROM starkbot_projects($1,$2)")
        .bind(identity.credential_id)
        .bind(&identity.credential_kind)
        .fetch_all(state.pool()?)
        .await?;
    rows.into_iter().map(|r|Ok(json!({"id":r.try_get::<Uuid,_>("id")?,"name":r.try_get::<String,_>("name")?,"role":r.try_get::<String,_>("role")?}))).collect()
}
#[derive(Default, Deserialize, utoipa::IntoParams)]
struct ProjectPage {
    after: Option<Uuid>,
    limit: Option<i64>,
}
fn project_view(row: &sqlx::postgres::PgRow, role: &str) -> ApiResult<Value> {
    Ok(json!({
        "id": row.try_get::<Uuid,_>("id")?,
        "name": row.try_get::<String,_>("name")?,
        "repo": row.try_get::<Option<String>,_>("repo")?,
        "source_kind": row.try_get::<String,_>("source_kind")?,
        "channel_id": row.try_get::<Uuid,_>("channel_id")?,
        "created_at": row.try_get::<chrono::DateTime<chrono::Utc>,_>("created_at")?,
        "role": role,
    }))
}
#[utoipa::path(get,path="/api/v2/projects",params(ProjectPage),responses((status=200,body=Value)),tag="Projects")]
async fn list(
    State(state): State<AppState>,
    identity: Identity,
    Query(page): Query<ProjectPage>,
) -> ApiResult<Json<Value>> {
    let limit = page.limit.unwrap_or(50).clamp(1, 200);
    let rows = sqlx::query("SELECT * FROM starkbot_projects($1,$2) WHERE ($3::uuid IS NULL OR id>$3) ORDER BY id LIMIT $4")
        .bind(identity.credential_id)
        .bind(&identity.credential_kind)
        .bind(page.after)
        .bind(limit + 1)
        .fetch_all(state.pool()?)
        .await?;
    let has_more = rows.len() > limit as usize;
    let projects = rows
        .iter()
        .take(limit as usize)
        .map(|row| project_view(row, &row.try_get::<String, _>("role")?))
        .collect::<ApiResult<Vec<_>>>()?;
    let next_after = if has_more {
        projects.last().map(|p| p["id"].clone())
    } else {
        None
    };
    Ok(Json(
        json!({"projects":projects,"has_more":has_more,"next_after":next_after}),
    ))
}
#[utoipa::path(get,path="/api/v2/projects/{project_id}",params(("project_id"=Uuid,Path)),responses((status=200,body=Value)),tag="Projects")]
async fn detail(State(state): State<AppState>, principal: Principal) -> ApiResult<Json<Value>> {
    let mut tx = principal.transaction(&state).await?;
    let row = sqlx::query("SELECT p.id,p.name,p.repo,p.source_kind,p.created_at,c.id AS channel_id FROM projects p JOIN channels c ON c.project_id=p.id AND c.is_default WHERE p.id=$1")
        .bind(principal.project_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(ApiError::not_found)?;
    let result = project_view(&row, &principal.role)?;
    tx.commit().await?;
    Ok(Json(result))
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateProject {
    name: String,
    repo: Option<String>,
    source_kind: Option<String>,
}
fn validate_repo(repo: &str) -> ApiResult<()> {
    let mut parts = repo.split('/');
    let valid_part = |part: &str| {
        !part.is_empty()
            && !matches!(part, "." | "..")
            && part
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    };
    if repo.len() > 200
        || !parts.next().is_some_and(valid_part)
        || !parts.next().is_some_and(valid_part)
        || parts.next().is_some()
    {
        return Err(ApiError::bad("repo must be owner/repository"));
    }
    Ok(())
}
/// Creates an independent project, creator admin and same-name default channel atomically.
#[utoipa::path(post,path="/api/v2/projects",request_body=Value,responses((status=201,body=Value)),tag="Projects")]
async fn create(
    State(state): State<AppState>,
    identity: Identity,
    Json(input): Json<CreateProject>,
) -> ApiResult<(StatusCode, Json<Value>)> {
    identity.browser()?;
    let name = input.name.trim();
    if name.is_empty() || name.len() > 100 {
        return Err(ApiError::bad("name must contain 1..100 bytes"));
    }
    let source_kind = input
        .source_kind
        .as_deref()
        .unwrap_or(if input.repo.is_some() {
            "repo"
        } else {
            "empty"
        });
    match source_kind {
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
    let mut tx = identity.transaction(&state).await?;
    let id = Uuid::new_v4();
    sqlx::query("SELECT set_config('app.project_id',$1,true)")
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO bots(id,name,color,created_by) VALUES($1,$2,'#7c9cff',$3)")
        .bind(id)
        .bind(name)
        .bind(identity.user_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO projects(id,name,repo,source_kind,created_by,bot_id,is_agent_context) VALUES($1,$2,$3,$4,$5,$1,true)")
        .bind(id)
        .bind(name)
        .bind(&input.repo)
        .bind(source_kind)
        .bind(identity.user_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query(
        "INSERT INTO project_memberships(id,project_id,user_id,role) VALUES($1,$2,$3,'admin')",
    )
    .bind(Uuid::new_v4())
    .bind(id)
    .bind(identity.user_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query("INSERT INTO bot_memberships(id,bot_id,user_id,role) VALUES($1,$2,$3,'admin')")
        .bind(Uuid::new_v4())
        .bind(id)
        .bind(identity.user_id)
        .execute(&mut *tx)
        .await?;
    // The project trigger creates exactly one same-name default channel in this transaction.
    let row = sqlx::query("SELECT p.id,p.name,p.repo,p.source_kind,p.created_at,c.id AS channel_id FROM projects p JOIN channels c ON c.project_id=p.id AND c.is_default WHERE p.id=$1")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    let result = project_view(&row, "admin")?;
    crate::realtime::emit(
        &mut tx,
        id,
        "project",
        id,
        "project.created",
        result.clone(),
    )
    .await
    .map_err(|_| ApiError::unavailable("activity could not be persisted"))?;
    let channel: Value = sqlx::query_scalar("SELECT to_jsonb(c)||jsonb_build_object('read_position','0','last_position','0','unread_count','0') FROM channels c WHERE project_id=$1 AND is_default")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    crate::realtime::emit(
        &mut tx,
        id,
        "project",
        id,
        "project.channel_created",
        json!({"channel":channel}),
    )
    .await
    .map_err(|_| ApiError::unavailable("activity could not be persisted"))?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(result)))
}
#[utoipa::path(get,path="/api/v2/projects/{project_id}/members",params(("project_id"=Uuid,Path)),responses((status=200,body=Value)),tag="Projects")]
async fn members(State(state): State<AppState>, principal: Principal) -> ApiResult<Json<Value>> {
    let mut tx = principal.transaction(&state).await?;
    let rows=sqlx::query("SELECT m.id,m.user_id,m.role,m.version,m.status,u.email,u.display_name,u.picture FROM project_memberships m JOIN users u ON u.id=m.user_id WHERE m.project_id=$1 AND m.status='active' ORDER BY u.display_name,m.id").bind(principal.project_id).fetch_all(&mut *tx).await?;
    let rows:Result<Vec<_>,sqlx::Error>=rows.into_iter().map(|r|Ok(json!({"id":r.try_get::<Uuid,_>("id")?,"user_id":r.try_get::<Uuid,_>("user_id")?,"role":r.try_get::<String,_>("role")?,"version":r.try_get::<i64,_>("version")?,"status":r.try_get::<String,_>("status")?,"email":r.try_get::<String,_>("email")?,"display_name":r.try_get::<String,_>("display_name")?,"picture":r.try_get::<Option<String>,_>("picture")?}))).collect();
    tx.commit().await?;
    Ok(Json(json!(rows?)))
}
#[derive(Deserialize)]
struct ResourcePath {
    id: Uuid,
}
#[derive(Deserialize)]
struct MemberUpdate {
    role: Option<String>,
    #[serde(default)]
    remove: bool,
}
/// Browser admin only; changes revoke version-bound keys. The last enabled active admin is protected.
#[utoipa::path(patch,path="/api/v2/projects/{project_id}/members/{id}",params(("project_id"=Uuid,Path),("id"=Uuid,Path)),request_body=Value,responses((status=200,body=Value),(status=409,description="Last admin protection")),tag="Projects")]
async fn update_member(
    State(state): State<AppState>,
    principal: Principal,
    Path(path): Path<ResourcePath>,
    Json(input): Json<MemberUpdate>,
) -> ApiResult<Json<Value>> {
    change_member(&state, &principal, path.id, input).await
}
#[utoipa::path(delete,path="/api/v2/projects/{project_id}/members/{id}",params(("project_id"=Uuid,Path),("id"=Uuid,Path)),responses((status=200,body=Value)),tag="Projects")]
async fn remove_member(
    State(state): State<AppState>,
    principal: Principal,
    Path(path): Path<ResourcePath>,
) -> ApiResult<Json<Value>> {
    change_member(
        &state,
        &principal,
        path.id,
        MemberUpdate {
            role: None,
            remove: true,
        },
    )
    .await
}
async fn change_member(
    state: &AppState,
    principal: &Principal,
    id: Uuid,
    input: MemberUpdate,
) -> ApiResult<Json<Value>> {
    principal.browser()?;
    principal.admin()?;
    if !input.remove
        && !input
            .role
            .as_deref()
            .is_some_and(|r| matches!(r, "admin" | "member" | "viewer"))
    {
        return Err(ApiError::bad("valid role is required"));
    }
    let mut tx = principal.membership_transaction(state).await?;
    let current=sqlx::query("SELECT m.role,EXISTS(SELECT 1 FROM users u WHERE u.id=m.user_id AND u.disabled_at IS NULL) AS enabled FROM project_memberships m WHERE m.id=$1 AND m.project_id=$2 AND m.status='active' FOR UPDATE OF m").bind(id).bind(principal.project_id).fetch_optional(&mut *tx).await?.ok_or_else(ApiError::not_found)?;
    let old: String = current.try_get("role")?;
    let next = input.role.as_deref().unwrap_or(&old);
    if old == "admin" && current.try_get::<bool, _>("enabled")? && (input.remove || next != "admin")
    {
        let count:i64=sqlx::query_scalar("SELECT count(*) FROM project_memberships m JOIN users u ON u.id=m.user_id WHERE m.project_id=$1 AND m.role='admin' AND m.status='active' AND u.disabled_at IS NULL").bind(principal.project_id).fetch_one(&mut *tx).await?;
        if count <= 1 {
            return Err(ApiError::conflict("project must retain an active admin"));
        }
    }
    let row=sqlx::query("UPDATE project_memberships SET role=$3,status=$4,version=version+1 WHERE id=$1 AND project_id=$2 RETURNING user_id,version").bind(id).bind(principal.project_id).bind(next).bind(if input.remove{"removed"}else{"active"}).fetch_one(&mut *tx).await?;
    sqlx::query("UPDATE api_keys SET revoked_at=COALESCE(revoked_at,now()) WHERE project_id=$1 AND membership_id=$2").bind(principal.project_id).bind(id).execute(&mut *tx).await?;
    let result = json!({"id":id,"user_id":row.try_get::<Uuid,_>("user_id")?,"role":next,"status":if input.remove{"removed"}else{"active"},"version":row.try_get::<i64,_>("version")?});
    crate::realtime::emit(
        &mut tx,
        principal.project_id,
        "project",
        principal.project_id,
        "membership.changed",
        result.clone(),
    )
    .await
    .map_err(|_| ApiError::unavailable("activity could not be persisted"))?;
    tx.commit().await?;
    Ok(Json(result))
}
#[derive(Deserialize)]
struct Invite {
    email: String,
    role: String,
}
/// Creates a one-use, seven-day invitation bound to the verified Google email; token is returned once.
#[utoipa::path(post,path="/api/v2/projects/{project_id}/invitations",params(("project_id"=Uuid,Path)),request_body=Value,responses((status=200,body=Value)),tag="Projects")]
async fn invite(
    State(state): State<AppState>,
    principal: Principal,
    Json(input): Json<Invite>,
) -> ApiResult<Json<Value>> {
    principal.browser()?;
    principal.admin()?;
    let email = input.email.trim().to_lowercase();
    if email.len() > 320
        || !email.contains('@')
        || !matches!(input.role.as_str(), "admin" | "member" | "viewer")
    {
        return Err(ApiError::bad("valid email and invitation role required"));
    }
    let mut tx = principal.transaction(&state).await?;
    let token = random_token();
    let id = Uuid::new_v4();
    let expires_at:chrono::DateTime<chrono::Utc>=sqlx::query_scalar("INSERT INTO invitations(id,project_id,email,role,token_hash,created_by,expires_at) VALUES($1,$2,$3,$4,$5,$6,now()+interval '7 days') RETURNING expires_at").bind(id).bind(principal.project_id).bind(email).bind(input.role).bind(key_hash(&token)).bind(principal.user_id).fetch_one(&mut *tx).await?;
    tx.commit().await?;
    Ok(Json(
        json!({"id":id,"token":token,"url":format!("{}/invites/{}",state.config.public_url.trim_end_matches('/'),token),"expires_at":expires_at}),
    ))
}
#[utoipa::path(get,path="/api/v2/projects/{project_id}/invitations",params(("project_id"=Uuid,Path)),responses((status=200,body=Value)),tag="Projects")]
async fn invitations(
    State(state): State<AppState>,
    principal: Principal,
) -> ApiResult<Json<Value>> {
    principal.admin()?;
    let mut tx = principal.transaction(&state).await?;
    let rows=sqlx::query("SELECT id,email,role,expires_at,accepted_at,revoked_at FROM invitations WHERE project_id=$1 ORDER BY created_at DESC LIMIT 200").bind(principal.project_id).fetch_all(&mut *tx).await?;
    let values:Result<Vec<_>,sqlx::Error>=rows.into_iter().map(|r|Ok(json!({"id":r.try_get::<Uuid,_>("id")?,"email":r.try_get::<String,_>("email")?,"role":r.try_get::<String,_>("role")?,"expires_at":r.try_get::<chrono::DateTime<chrono::Utc>,_>("expires_at")?,"accepted_at":r.try_get::<Option<chrono::DateTime<chrono::Utc>>,_>("accepted_at")?,"revoked_at":r.try_get::<Option<chrono::DateTime<chrono::Utc>>,_>("revoked_at")?}))).collect();
    tx.commit().await?;
    Ok(Json(json!(values?)))
}
#[utoipa::path(delete,path="/api/v2/projects/{project_id}/invitations/{id}",params(("project_id"=Uuid,Path),("id"=Uuid,Path)),responses((status=200,body=Value)),tag="Projects")]
async fn revoke_invite(
    State(state): State<AppState>,
    principal: Principal,
    Path(path): Path<ResourcePath>,
) -> ApiResult<Json<Value>> {
    principal.browser()?;
    principal.admin()?;
    let mut tx = principal.transaction(&state).await?;
    let result=sqlx::query("UPDATE invitations SET revoked_at=COALESCE(revoked_at,now()) WHERE id=$1 AND project_id=$2").bind(path.id).bind(principal.project_id).execute(&mut *tx).await?;
    if result.rows_affected() != 1 {
        return Err(ApiError::not_found());
    }
    tx.commit().await?;
    Ok(Json(json!({"revoked":true})))
}
#[utoipa::path(get,path="/auth/invites/{token}",params(("token"=String,Path)),responses((status=200,body=Value)),tag="Projects")]
async fn invite_context(
    State(state): State<AppState>,
    Path(token): Path<String>,
) -> ApiResult<Json<Value>> {
    if token.len() > 256 {
        return Err(ApiError::not_found());
    }
    let row = sqlx::query("SELECT * FROM starkbot_invitation_context($1)")
        .bind(key_hash(&token))
        .fetch_optional(state.pool()?)
        .await?
        .ok_or_else(ApiError::not_found)?;
    Ok(Json(
        json!({"project_name":row.try_get::<String,_>("project_name")?,"email":row.try_get::<String,_>("email")?,"role":row.try_get::<String,_>("role")?,"expires_at":row.try_get::<chrono::DateTime<chrono::Utc>,_>("expires_at")?}),
    ))
}
#[derive(Deserialize)]
struct Accept {
    token: String,
}
/// Consumes invitation only for a browser account with the matching verified Google email; CSRF required.
#[utoipa::path(post,path="/api/v2/invitations/accept",request_body=Value,responses((status=200,body=Value),(status=403,description="Email mismatch")),tag="Projects")]
async fn accept_invite(
    State(state): State<AppState>,
    identity: Identity,
    Json(input): Json<Accept>,
) -> ApiResult<Json<Value>> {
    identity.browser()?;
    if input.token.len() > 256 {
        return Err(ApiError::bad("invalid invitation"));
    }
    let hash = key_hash(&input.token);
    let context = sqlx::query("SELECT * FROM starkbot_invitation_context($1)")
        .bind(&hash)
        .fetch_optional(state.pool()?)
        .await?
        .ok_or_else(|| ApiError::bad("invitation expired or unavailable"))?;
    let project: Uuid = context.try_get("project_id")?;
    let mut tx = identity.transaction(&state).await?;
    sqlx::query("SELECT set_config('app.project_id',$1,true)")
        .bind(project.to_string())
        .execute(&mut *tx)
        .await?;
    sqlx::query("SELECT id FROM projects WHERE id=$1 FOR NO KEY UPDATE")
        .bind(project)
        .fetch_one(&mut *tx)
        .await?;
    let invitation=sqlx::query("SELECT id,email,role FROM invitations WHERE token_hash=$1 AND project_id=$2 AND accepted_at IS NULL AND revoked_at IS NULL AND expires_at>now() FOR UPDATE").bind(hash).bind(project).fetch_optional(&mut *tx).await?.ok_or_else(||ApiError::bad("invitation expired or unavailable"))?;
    let email: String =
        sqlx::query_scalar("SELECT email FROM users u WHERE u.id=$1 AND u.disabled_at IS NULL AND EXISTS(SELECT 1 FROM external_identities e WHERE e.user_id=u.id AND e.issuer='https://accounts.google.com')")
            .bind(identity.user_id)
            .fetch_one(&mut *tx)
            .await?;
    if !email.eq_ignore_ascii_case(&invitation.try_get::<String, _>("email")?) {
        return Err(ApiError::forbidden());
    }
    let role: String = invitation.try_get("role")?;
    let previous = sqlx::query(
        "SELECT status FROM project_memberships WHERE project_id=$1 AND user_id=$2 FOR UPDATE",
    )
    .bind(project)
    .bind(identity.user_id)
    .fetch_optional(&mut *tx)
    .await?;
    if previous.is_some_and(|r| r.try_get::<String, _>("status").ok().as_deref() == Some("active"))
    {
        return Err(ApiError::conflict("already a member of this project"));
    }
    sqlx::query("INSERT INTO project_memberships(id,project_id,user_id,role) VALUES($1,$2,$3,$4) ON CONFLICT(project_id,user_id) DO UPDATE SET role=EXCLUDED.role,status='active',version=project_memberships.version+1").bind(Uuid::new_v4()).bind(project).bind(identity.user_id).bind(role).execute(&mut *tx).await?;
    let invitation_id = invitation.try_get::<Uuid, _>("id")?;
    sqlx::query("UPDATE invitations SET accepted_at=now(),accepted_by=$2 WHERE id=$1")
        .bind(invitation_id)
        .bind(identity.user_id)
        .execute(&mut *tx)
        .await?;
    // One acceptance consumes this email's whole outstanding set: a later removal must not
    // leave an older token able to restore membership the administrator revoked.
    sqlx::query("UPDATE invitations SET revoked_at=now() WHERE project_id=$1 AND id<>$2 AND lower(email)=lower($3) AND accepted_at IS NULL AND revoked_at IS NULL")
        .bind(project)
        .bind(invitation_id)
        .bind(&email)
        .execute(&mut *tx)
        .await?;
    crate::realtime::emit(
        &mut tx,
        project,
        "project",
        project,
        "membership.joined",
        json!({"user_id":identity.user_id}),
    )
    .await
    .map_err(|_| ApiError::unavailable("activity could not be persisted"))?;
    tx.commit().await?;
    Ok(Json(json!({"project_id":project})))
}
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
#[derive(Deserialize)]
struct CreateKey {
    name: String,
    scope: String,
    expires_in_days: Option<i32>,
}
/// Issues an account-, project- and membership-version-bound key once. Browser cookie/CSRF required; bearer cannot mint or escalate credentials.
#[utoipa::path(post,path="/api/v2/projects/{project_id}/keys",params(("project_id"=Uuid,Path)),request_body=Value,responses((status=200,body=Value)),tag="Projects")]
async fn create_key(
    State(state): State<AppState>,
    principal: Principal,
    Json(input): Json<CreateKey>,
) -> ApiResult<Json<Value>> {
    principal.browser()?;
    check_key_scope(&principal.role, &input.scope)?;
    if input.name.trim().is_empty() || input.name.len() > 100 {
        return Err(ApiError::bad("key name must contain 1..100 bytes"));
    }
    let days = input.expires_in_days.unwrap_or(90);
    if !(1..=365).contains(&days) {
        return Err(ApiError::bad("key expiry must be 1..365 days"));
    }
    let mut tx = principal.transaction(&state).await?;
    let key = new_key();
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO api_keys(id,name,key_hash,scope,project_id,user_id,membership_id,membership_version,expires_at) VALUES($1,$2,$3,$4,$5,$6,$7,$8,now()+make_interval(days=>$9))").bind(id).bind(input.name.trim()).bind(key_hash(&key)).bind(&input.scope).bind(principal.project_id).bind(principal.user_id).bind(principal.membership_id).bind(principal.membership_version).bind(days).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(Json(
        json!({"id":id,"key":key,"project_id":principal.project_id,"scope":input.scope}),
    ))
}
#[utoipa::path(get,path="/api/v2/projects/{project_id}/keys",params(("project_id"=Uuid,Path)),responses((status=200,body=Value)),tag="Projects")]
async fn keys(State(state): State<AppState>, principal: Principal) -> ApiResult<Json<Value>> {
    let mut tx = principal.transaction(&state).await?;
    let rows=sqlx::query("SELECT id,name,scope,user_id,created_at,expires_at,revoked_at FROM api_keys WHERE project_id=$1 AND (user_id=$2 OR $3='admin') ORDER BY created_at DESC LIMIT 200").bind(principal.project_id).bind(principal.user_id).bind(&principal.role).fetch_all(&mut *tx).await?;
    let values:Result<Vec<_>,sqlx::Error>=rows.into_iter().map(|r|Ok(json!({"id":r.try_get::<Uuid,_>("id")?,"name":r.try_get::<String,_>("name")?,"scope":r.try_get::<String,_>("scope")?,"user_id":r.try_get::<Option<Uuid>,_>("user_id")?,"created_at":r.try_get::<chrono::DateTime<chrono::Utc>,_>("created_at")?,"expires_at":r.try_get::<Option<chrono::DateTime<chrono::Utc>>,_>("expires_at")?,"revoked_at":r.try_get::<Option<chrono::DateTime<chrono::Utc>>,_>("revoked_at")?}))).collect();
    tx.commit().await?;
    Ok(Json(json!(values?)))
}
#[utoipa::path(delete,path="/api/v2/projects/{project_id}/keys/{id}",params(("project_id"=Uuid,Path),("id"=Uuid,Path)),responses((status=200,body=Value)),tag="Projects")]
async fn revoke_key(
    State(state): State<AppState>,
    principal: Principal,
    Path(path): Path<ResourcePath>,
) -> ApiResult<Json<Value>> {
    principal.browser()?;
    let mut tx = principal.transaction(&state).await?;
    let result=sqlx::query("UPDATE api_keys SET revoked_at=COALESCE(revoked_at,now()) WHERE id=$1 AND project_id=$2 AND (user_id=$3 OR $4='admin')").bind(path.id).bind(principal.project_id).bind(principal.user_id).bind(&principal.role).execute(&mut *tx).await?;
    if result.rows_affected() != 1 {
        return Err(ApiError::not_found());
    }
    tx.commit().await?;
    Ok(Json(json!({"revoked":true})))
}

#[derive(utoipa::OpenApi)]
#[openapi(paths(
    list,
    create,
    detail,
    members,
    update_member,
    remove_member,
    invite,
    invitations,
    revoke_invite,
    invite_context,
    accept_invite,
    create_key,
    keys,
    revoke_key
))]
pub struct ProjectDoc;
