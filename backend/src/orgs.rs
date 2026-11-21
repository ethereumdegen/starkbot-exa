use crate::{
    AppState,
    auth::{ApiError, ApiResult, Identity, Principal, key_hash},
    identity::{new_key, random_token},
};
use axum::{
    Json, Router,
    extract::{Path, State},
    routing::{delete, get, patch, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::Row;
use uuid::Uuid;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/v2/orgs", get(list).post(create))
        .route("/api/v2/orgs/{org_id}/members", get(members))
        .route(
            "/api/v2/orgs/{org_id}/members/{id}",
            patch(update_member).delete(remove_member),
        )
        .route(
            "/api/v2/orgs/{org_id}/invitations",
            get(invitations).post(invite),
        )
        .route(
            "/api/v2/orgs/{org_id}/invitations/{id}",
            delete(revoke_invite),
        )
        .route("/auth/invites/{token}", get(invite_context))
        .route("/api/v2/invitations/accept", post(accept_invite))
        .route("/api/v2/orgs/{org_id}/keys", get(keys).post(create_key))
        .route("/api/v2/orgs/{org_id}/keys/{id}", delete(revoke_key))
        .layer(axum::middleware::map_response(
            crate::auth::private_response,
        ))
}
pub async fn list_for_identity(state: &AppState, identity: &Identity) -> ApiResult<Vec<Value>> {
    let rows = sqlx::query("SELECT * FROM starkbot_organizations($1,$2)")
        .bind(identity.credential_id)
        .bind(&identity.credential_kind)
        .fetch_all(state.pool()?)
        .await?;
    rows.into_iter().map(|r|Ok(json!({"id":r.try_get::<Uuid,_>("id")?,"name":r.try_get::<String,_>("name")?,"role":r.try_get::<String,_>("role")?,"membership_id":r.try_get::<Uuid,_>("membership_id")?,"membership_version":r.try_get::<i64,_>("membership_version")?}))).collect()
}
#[utoipa::path(get,path="/api/v2/orgs",responses((status=200,body=Value)),tag="Organizations")]
async fn list(State(state): State<AppState>, identity: Identity) -> ApiResult<Json<Value>> {
    Ok(Json(json!(list_for_identity(&state, &identity).await?)))
}
#[derive(Deserialize)]
struct CreateOrg {
    name: String,
}
/// Creates an organization owned by the current Google account; browser cookie and CSRF required.
#[utoipa::path(post,path="/api/v2/orgs",request_body=Value,responses((status=200,body=Value)),tag="Organizations")]
async fn create(
    State(state): State<AppState>,
    identity: Identity,
    Json(input): Json<CreateOrg>,
) -> ApiResult<Json<Value>> {
    identity.browser()?;
    let name = input.name.trim();
    if name.is_empty() || name.len() > 100 {
        return Err(ApiError::bad("name must contain 1..100 bytes"));
    }
    let mut tx = identity.transaction(&state).await?;
    let id = Uuid::new_v4();
    sqlx::query("SELECT set_config('starkbot.org_id',$1,true)")
        .bind(id.to_string())
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO organizations(id,name,created_by) VALUES($1,$2,$3)")
        .bind(id)
        .bind(name)
        .bind(identity.user_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO memberships(id,org_id,user_id,role) VALUES($1,$2,$3,'owner')")
        .bind(Uuid::new_v4())
        .bind(id)
        .bind(identity.user_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO channels(id,org_id,name,created_by) VALUES($1,$2,'General',$3)")
        .bind(Uuid::new_v4())
        .bind(id)
        .bind(identity.user_id)
        .execute(&mut *tx)
        .await?;
    crate::realtime::emit(
        &mut tx,
        id,
        "org",
        id,
        "organization.created",
        json!({"id":id,"name":name}),
    )
    .await
    .map_err(|_| ApiError::unavailable("activity could not be persisted"))?;
    tx.commit().await?;
    Ok(Json(json!({"id":id,"name":name,"role":"owner"})))
}
#[utoipa::path(get,path="/api/v2/orgs/{org_id}/members",params(("org_id"=Uuid,Path)),responses((status=200,body=Value)),tag="Organizations")]
async fn members(State(state): State<AppState>, principal: Principal) -> ApiResult<Json<Value>> {
    let mut tx = principal.transaction(&state).await?;
    let rows=sqlx::query("SELECT m.id,m.user_id,m.role,m.version,m.status,u.email,u.display_name,u.picture FROM memberships m JOIN users u ON u.id=m.user_id WHERE m.org_id=$1 AND m.status='active' ORDER BY u.display_name,m.id").bind(principal.org_id).fetch_all(&mut *tx).await?;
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
/// Browser owner/admin only; role changes increment authority version and revoke bound keys. Last owner cannot be removed/demoted.
#[utoipa::path(patch,path="/api/v2/orgs/{org_id}/members/{id}",params(("org_id"=Uuid,Path),("id"=Uuid,Path)),request_body=Value,responses((status=200,body=Value),(status=409,description="Last owner protection")),tag="Organizations")]
async fn update_member(
    State(state): State<AppState>,
    principal: Principal,
    Path(path): Path<ResourcePath>,
    Json(input): Json<MemberUpdate>,
) -> ApiResult<Json<Value>> {
    change_member(&state, &principal, path.id, input).await
}
#[utoipa::path(delete,path="/api/v2/orgs/{org_id}/members/{id}",params(("org_id"=Uuid,Path),("id"=Uuid,Path)),responses((status=200,body=Value)),tag="Organizations")]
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
            .is_some_and(|r| matches!(r, "owner" | "admin" | "member" | "viewer"))
    {
        return Err(ApiError::bad("valid role is required"));
    }
    let mut tx = principal.transaction(state).await?;
    // Serialize last-owner decisions without blocking FK key-share locks in authorized work.
    sqlx::query("SELECT id FROM organizations WHERE id=$1 FOR NO KEY UPDATE")
        .bind(principal.org_id)
        .fetch_one(&mut *tx)
        .await?;
    let current=sqlx::query("SELECT m.role,EXISTS(SELECT 1 FROM users u WHERE u.id=m.user_id AND u.disabled_at IS NULL) AS enabled FROM memberships m WHERE m.id=$1 AND m.org_id=$2 AND m.status='active' FOR UPDATE OF m").bind(id).bind(principal.org_id).fetch_optional(&mut *tx).await?.ok_or_else(ApiError::not_found)?;
    let old: String = current.try_get("role")?;
    let next = input.role.as_deref().unwrap_or(&old);
    if principal.role != "owner"
        && (matches!(old.as_str(), "owner" | "admin") || matches!(next, "owner" | "admin"))
    {
        return Err(ApiError::forbidden());
    }
    if old == "owner" && current.try_get::<bool, _>("enabled")? && (input.remove || next != "owner")
    {
        let count:i64=sqlx::query_scalar("SELECT count(*) FROM memberships m JOIN users u ON u.id=m.user_id WHERE m.org_id=$1 AND m.role='owner' AND m.status='active' AND u.disabled_at IS NULL").bind(principal.org_id).fetch_one(&mut *tx).await?;
        if count <= 1 {
            return Err(ApiError::conflict(
                "organization must retain an active owner",
            ));
        }
    }
    let row=sqlx::query("UPDATE memberships SET role=$3,status=$4,version=version+1 WHERE id=$1 AND org_id=$2 RETURNING user_id,version").bind(id).bind(principal.org_id).bind(next).bind(if input.remove{"removed"}else{"active"}).fetch_one(&mut *tx).await?;
    sqlx::query("UPDATE api_keys SET revoked_at=COALESCE(revoked_at,now()) WHERE org_id=$1 AND membership_id=$2").bind(principal.org_id).bind(id).execute(&mut *tx).await?;
    let result = json!({"id":id,"user_id":row.try_get::<Uuid,_>("user_id")?,"role":next,"status":if input.remove{"removed"}else{"active"},"version":row.try_get::<i64,_>("version")?});
    crate::realtime::emit(
        &mut tx,
        principal.org_id,
        "org",
        principal.org_id,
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
#[utoipa::path(post,path="/api/v2/orgs/{org_id}/invitations",params(("org_id"=Uuid,Path)),request_body=Value,responses((status=200,body=Value)),tag="Organizations")]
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
    if input.role == "admin" && principal.role != "owner" {
        return Err(ApiError::forbidden());
    }
    let mut tx = principal.transaction(&state).await?;
    let token = random_token();
    let id = Uuid::new_v4();
    let expires_at:chrono::DateTime<chrono::Utc>=sqlx::query_scalar("INSERT INTO invitations(id,org_id,email,role,token_hash,created_by,expires_at) VALUES($1,$2,$3,$4,$5,$6,now()+interval '7 days') RETURNING expires_at").bind(id).bind(principal.org_id).bind(email).bind(input.role).bind(key_hash(&token)).bind(principal.user_id).fetch_one(&mut *tx).await?;
    tx.commit().await?;
    Ok(Json(
        json!({"id":id,"token":token,"url":format!("{}/invites/{}",state.config.public_url.trim_end_matches('/'),token),"expires_at":expires_at}),
    ))
}
#[utoipa::path(get,path="/api/v2/orgs/{org_id}/invitations",params(("org_id"=Uuid,Path)),responses((status=200,body=Value)),tag="Organizations")]
async fn invitations(
    State(state): State<AppState>,
    principal: Principal,
) -> ApiResult<Json<Value>> {
    principal.admin()?;
    let mut tx = principal.transaction(&state).await?;
    let rows=sqlx::query("SELECT id,email,role,expires_at,accepted_at,revoked_at FROM invitations WHERE org_id=$1 ORDER BY created_at DESC LIMIT 200").bind(principal.org_id).fetch_all(&mut *tx).await?;
    let values:Result<Vec<_>,sqlx::Error>=rows.into_iter().map(|r|Ok(json!({"id":r.try_get::<Uuid,_>("id")?,"email":r.try_get::<String,_>("email")?,"role":r.try_get::<String,_>("role")?,"expires_at":r.try_get::<chrono::DateTime<chrono::Utc>,_>("expires_at")?,"accepted_at":r.try_get::<Option<chrono::DateTime<chrono::Utc>>,_>("accepted_at")?,"revoked_at":r.try_get::<Option<chrono::DateTime<chrono::Utc>>,_>("revoked_at")?}))).collect();
    tx.commit().await?;
    Ok(Json(json!(values?)))
}
#[utoipa::path(delete,path="/api/v2/orgs/{org_id}/invitations/{id}",params(("org_id"=Uuid,Path),("id"=Uuid,Path)),responses((status=200,body=Value)),tag="Organizations")]
async fn revoke_invite(
    State(state): State<AppState>,
    principal: Principal,
    Path(path): Path<ResourcePath>,
) -> ApiResult<Json<Value>> {
    principal.browser()?;
    principal.admin()?;
    let mut tx = principal.transaction(&state).await?;
    let result=sqlx::query("UPDATE invitations SET revoked_at=COALESCE(revoked_at,now()) WHERE id=$1 AND org_id=$2 AND ($3='owner' OR role<>'admin')").bind(path.id).bind(principal.org_id).bind(&principal.role).execute(&mut *tx).await?;
    if result.rows_affected() != 1 {
        return Err(ApiError::not_found());
    }
    tx.commit().await?;
    Ok(Json(json!({"revoked":true})))
}
#[utoipa::path(get,path="/auth/invites/{token}",params(("token"=String,Path)),responses((status=200,body=Value)),tag="Organizations")]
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
        json!({"org_name":row.try_get::<String,_>("org_name")?,"email":row.try_get::<String,_>("email")?,"role":row.try_get::<String,_>("role")?,"expires_at":row.try_get::<chrono::DateTime<chrono::Utc>,_>("expires_at")?}),
    ))
}
#[derive(Deserialize)]
struct Accept {
    token: String,
}
/// Consumes invitation only for a browser account with the matching verified Google email; CSRF required.
#[utoipa::path(post,path="/api/v2/invitations/accept",request_body=Value,responses((status=200,body=Value),(status=403,description="Email mismatch")),tag="Organizations")]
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
    let org: Uuid = context.try_get("org_id")?;
    let mut tx = identity.transaction(&state).await?;
    sqlx::query("SELECT set_config('starkbot.org_id',$1,true)")
        .bind(org.to_string())
        .execute(&mut *tx)
        .await?;
    sqlx::query("SELECT id FROM organizations WHERE id=$1 FOR NO KEY UPDATE")
        .bind(org)
        .fetch_one(&mut *tx)
        .await?;
    let invitation=sqlx::query("SELECT id,email,role FROM invitations WHERE token_hash=$1 AND org_id=$2 AND accepted_at IS NULL AND revoked_at IS NULL AND expires_at>now() FOR UPDATE").bind(hash).bind(org).fetch_optional(&mut *tx).await?.ok_or_else(||ApiError::bad("invitation expired or unavailable"))?;
    let email: String =
        sqlx::query_scalar("SELECT email FROM users WHERE id=$1 AND disabled_at IS NULL")
            .bind(identity.user_id)
            .fetch_one(&mut *tx)
            .await?;
    if !email.eq_ignore_ascii_case(&invitation.try_get::<String, _>("email")?) {
        return Err(ApiError::forbidden());
    }
    let role: String = invitation.try_get("role")?;
    let previous =
        sqlx::query("SELECT status FROM memberships WHERE org_id=$1 AND user_id=$2 FOR UPDATE")
            .bind(org)
            .bind(identity.user_id)
            .fetch_optional(&mut *tx)
            .await?;
    if previous.is_some_and(|r| r.try_get::<String, _>("status").ok().as_deref() == Some("active"))
    {
        return Err(ApiError::conflict("already a member of this organization"));
    }
    sqlx::query("INSERT INTO memberships(id,org_id,user_id,role) VALUES($1,$2,$3,$4) ON CONFLICT(org_id,user_id) DO UPDATE SET role=EXCLUDED.role,status='active',version=memberships.version+1").bind(Uuid::new_v4()).bind(org).bind(identity.user_id).bind(role).execute(&mut *tx).await?;
    sqlx::query("UPDATE invitations SET accepted_at=now(),accepted_by=$2 WHERE id=$1")
        .bind(invitation.try_get::<Uuid, _>("id")?)
        .bind(identity.user_id)
        .execute(&mut *tx)
        .await?;
    crate::realtime::emit(
        &mut tx,
        org,
        "org",
        org,
        "membership.joined",
        json!({"user_id":identity.user_id}),
    )
    .await
    .map_err(|_| ApiError::unavailable("activity could not be persisted"))?;
    tx.commit().await?;
    Ok(Json(json!({"org_id":org})))
}
pub fn check_key_scope(role: &str, scope: &str) -> ApiResult<()> {
    if !matches!(scope, "read" | "control" | "admin") {
        return Err(ApiError::bad("scope must be read, control or admin"));
    }
    if scope == "admin" && !matches!(role, "owner" | "admin")
        || scope == "control" && !matches!(role, "owner" | "admin" | "member")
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
/// Issues an account-, organization- and membership-version-bound key once. Browser cookie/CSRF required; bearer cannot mint or escalate credentials.
#[utoipa::path(post,path="/api/v2/orgs/{org_id}/keys",params(("org_id"=Uuid,Path)),request_body=Value,responses((status=200,body=Value)),tag="Organizations")]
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
    sqlx::query("INSERT INTO api_keys(id,name,key_hash,scope,org_id,user_id,membership_id,membership_version,expires_at) VALUES($1,$2,$3,$4,$5,$6,$7,$8,now()+make_interval(days=>$9))").bind(id).bind(input.name.trim()).bind(key_hash(&key)).bind(&input.scope).bind(principal.org_id).bind(principal.user_id).bind(principal.membership_id).bind(principal.membership_version).bind(days).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(Json(
        json!({"id":id,"key":key,"org_id":principal.org_id,"scope":input.scope}),
    ))
}
#[utoipa::path(get,path="/api/v2/orgs/{org_id}/keys",params(("org_id"=Uuid,Path)),responses((status=200,body=Value)),tag="Organizations")]
async fn keys(State(state): State<AppState>, principal: Principal) -> ApiResult<Json<Value>> {
    let mut tx = principal.transaction(&state).await?;
    let rows=sqlx::query("SELECT id,name,scope,user_id,created_at,expires_at,revoked_at FROM api_keys WHERE org_id=$1 AND (user_id=$2 OR $3 IN ('owner','admin')) ORDER BY created_at DESC LIMIT 200").bind(principal.org_id).bind(principal.user_id).bind(&principal.role).fetch_all(&mut *tx).await?;
    let values:Result<Vec<_>,sqlx::Error>=rows.into_iter().map(|r|Ok(json!({"id":r.try_get::<Uuid,_>("id")?,"name":r.try_get::<String,_>("name")?,"scope":r.try_get::<String,_>("scope")?,"user_id":r.try_get::<Option<Uuid>,_>("user_id")?,"created_at":r.try_get::<chrono::DateTime<chrono::Utc>,_>("created_at")?,"expires_at":r.try_get::<Option<chrono::DateTime<chrono::Utc>>,_>("expires_at")?,"revoked_at":r.try_get::<Option<chrono::DateTime<chrono::Utc>>,_>("revoked_at")?}))).collect();
    tx.commit().await?;
    Ok(Json(json!(values?)))
}
#[utoipa::path(delete,path="/api/v2/orgs/{org_id}/keys/{id}",params(("org_id"=Uuid,Path),("id"=Uuid,Path)),responses((status=200,body=Value)),tag="Organizations")]
async fn revoke_key(
    State(state): State<AppState>,
    principal: Principal,
    Path(path): Path<ResourcePath>,
) -> ApiResult<Json<Value>> {
    principal.browser()?;
    let mut tx = principal.transaction(&state).await?;
    let result=sqlx::query("UPDATE api_keys SET revoked_at=COALESCE(revoked_at,now()) WHERE id=$1 AND org_id=$2 AND (user_id=$3 OR $4 IN ('owner','admin'))").bind(path.id).bind(principal.org_id).bind(principal.user_id).bind(&principal.role).execute(&mut *tx).await?;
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
pub struct OrgDoc;
