//! Team administration: members (list, change role, disable), invitations (create, list,
//! revoke; accepted at sign-in by `auth::admit`) and user-bound API keys.
use crate::{
    AppState,
    auth::{self, ApiError, ApiResult, Principal, check_key_scope, check_role, key_hash, new_key},
    db::{self, RowExt},
};
use axum::{
    Json, Router,
    extract::{Path, State},
    routing::{delete, get, patch},
};
use chrono::Duration;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::Row;
use uuid::Uuid;

const INVITATION_DAYS: i64 = 7;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/v3/members", get(members))
        .route("/api/v3/members/{id}", patch(update_member))
        .route("/api/v3/invitations", get(invitations).post(invite))
        .route("/api/v3/invitations/{id}", delete(revoke_invitation))
        .route("/api/v3/keys", get(keys).post(create_key))
        .route("/api/v3/keys/{id}", delete(revoke_key))
        .layer(axum::middleware::map_response(auth::private_response))
}

#[derive(utoipa::OpenApi)]
#[openapi(
    paths(members, update_member, invitations, invite, revoke_invitation, keys, create_key, revoke_key),
    components(schemas(MemberUpdate, Invite, CreateKey))
)]
pub struct TeamDoc;

fn member_view(row: &sqlx::sqlite::SqliteRow) -> sqlx::Result<Value> {
    Ok(json!({
        "id":row.uuid("id")?,"email":row.try_get::<String,_>("email")?,
        "display_name":row.try_get::<String,_>("display_name")?,"role":row.try_get::<String,_>("role")?,
        "version":row.try_get::<i64,_>("version")?,"disabled_at":row.opt_time("disabled_at")?,
        "created_at":row.time("created_at")?,"last_sign_in_at":row.opt_time("last_sign_in_at")?,
    }))
}
/// Every user of the instance; any signed-in user may read it.
#[utoipa::path(
    get, path="/api/v3/members",
    responses(
        (status=200,description="Members: id, email, role, disabled, created_at",body=Value),
        (status=401,description="Authentication required")
    ),
    security(("cookie"=[]),("bearer"=[])),
    tag="Team"
)]
async fn members(State(state): State<AppState>, principal: Principal) -> ApiResult<Json<Value>> {
    let mut tx = principal.read(&state).await?;
    let rows = sqlx::query("SELECT * FROM users ORDER BY disabled_at IS NOT NULL,display_name,id")
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Json(json!(rows.iter().map(member_view).collect::<sqlx::Result<Vec<_>>>()?)))
}
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct MemberUpdate {
    role: Option<String>,
    disabled: Option<bool>,
}
/// Browser admin only. Changing a role or disabling bumps the user's version, revokes
/// their API keys (and, when disabling, their browser sessions). The last enabled admin
/// cannot be demoted or disabled; users listed in `ADMIN_EMAILS` are managed by that
/// setting, not here.
#[utoipa::path(
    patch, path="/api/v3/members/{id}", request_body=MemberUpdate,
    params(("id"=Uuid, Path, description="Member user id")),
    responses(
        (status=200,description="Updated member",body=Value),
        (status=400,description="Invalid role"),
        (status=401,description="Authentication required"),
        (status=403,description="Browser administrator required"),
        (status=404,description="Member not found"),
        (status=409,description="Last enabled admin or ADMIN_EMAILS-managed user")
    ),
    security(("cookie"=[])),
    tag="Team"
)]
async fn update_member(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<Uuid>,
    Json(input): Json<MemberUpdate>,
) -> ApiResult<Json<Value>> {
    principal.browser()?;
    principal.admin()?;
    if let Some(role) = &input.role {
        check_role(role)?;
    }
    let mut tx = principal.write(&state).await?;
    let current = sqlx::query("SELECT * FROM users WHERE id=$1")
        .bind(db::id(id))
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(ApiError::not_found)?;
    let role: String = current.try_get("role")?;
    let disabled = current.opt_time("disabled_at")?.is_some();
    let next_role = input.role.clone().unwrap_or_else(|| role.clone());
    let next_disabled = input.disabled.unwrap_or(disabled);
    if next_role == role && next_disabled == disabled {
        tx.commit().await?;
        return Ok(Json(member_view(&current)?));
    }
    if state.config.admin_emails.contains(&current.try_get::<String, _>("email")?) {
        return Err(ApiError::conflict(
            "this user is listed in ADMIN_EMAILS; remove them from that setting first",
        ));
    }
    if role == "admin" && !disabled && (next_role != "admin" || next_disabled) {
        let admins: i64 = sqlx::query_scalar("SELECT count(*) FROM users WHERE role='admin' AND disabled_at IS NULL")
            .fetch_one(&mut *tx)
            .await?;
        if admins <= 1 {
            return Err(ApiError::conflict("the instance must retain an enabled admin"));
        }
    }
    let stamp = db::ts(db::now());
    auth::change_authority(&mut tx, id, Some(&next_role), Some(next_disabled), &stamp).await?;
    let row = sqlx::query("SELECT * FROM users WHERE id=$1").bind(db::id(id)).fetch_one(&mut *tx).await?;
    let result = member_view(&row)?;
    crate::outbox::emit(&mut tx, "instance", db::INSTANCE, "membership.changed", result.clone())
        .await
        .map_err(|_| ApiError::unavailable("activity could not be persisted"))?;
    tx.commit().await?;
    Ok(Json(result))
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct Invite {
    email: String,
    role: String,
}
/// Browser admin only. A seven-day, single-use invitation bound to the email; it is
/// accepted when that email signs in. A new invitation replaces an outstanding one.
#[utoipa::path(
    post, path="/api/v3/invitations", request_body=Invite,
    responses(
        (status=200,description="Invitation: id, email, role, expires_at",body=Value),
        (status=400,description="Invalid email or role"),
        (status=401,description="Authentication required"),
        (status=403,description="Browser administrator required")
    ),
    security(("cookie"=[])),
    tag="Team"
)]
async fn invite(State(state): State<AppState>, principal: Principal, Json(input): Json<Invite>) -> ApiResult<Json<Value>> {
    principal.browser()?;
    principal.admin()?;
    let email = auth::normalize_email(&input.email).ok_or_else(|| ApiError::bad("a valid email address is required"))?;
    check_role(&input.role)?;
    let sign_in_url = format!("{}/sign-in", auth::public_url(&state)?);
    let now = db::now();
    let stamp = db::ts(now);
    let mut tx = principal.write(&state).await?;
    let member: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users WHERE email=$1 AND disabled_at IS NULL)")
        .bind(&email)
        .fetch_one(&mut *tx)
        .await?;
    if member {
        return Err(ApiError::conflict("this email already belongs to an enabled member"));
    }
    sqlx::query("UPDATE invitations SET revoked_at=$2 WHERE email=$1 AND accepted_at IS NULL AND revoked_at IS NULL")
        .bind(&email)
        .bind(&stamp)
        .execute(&mut *tx)
        .await?;
    let id = Uuid::new_v4();
    let expires_at = now + Duration::days(INVITATION_DAYS);
    sqlx::query("INSERT INTO invitations(id,email,role,created_by,expires_at,created_at) VALUES($1,$2,$3,$4,$5,$6)")
        .bind(db::id(id))
        .bind(&email)
        .bind(&input.role)
        .bind(db::id(principal.user_id))
        .bind(db::ts(expires_at))
        .bind(&stamp)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Json(json!({"id":id,"email":email,"role":input.role,"expires_at":expires_at,"sign_in_url":sign_in_url})))
}
/// Outstanding invitations.
#[utoipa::path(
    get, path="/api/v3/invitations",
    responses(
        (status=200,description="Invitations: id, email, role, expires_at, created_at",body=Value),
        (status=401,description="Authentication required"),
        (status=403,description="Administrator required")
    ),
    security(("cookie"=[]),("bearer"=[])),
    tag="Team"
)]
async fn invitations(State(state): State<AppState>, principal: Principal) -> ApiResult<Json<Value>> {
    principal.admin()?;
    let mut tx = principal.read(&state).await?;
    let rows = sqlx::query("SELECT * FROM invitations ORDER BY created_at DESC,id LIMIT 200")
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    let values = rows
        .iter()
        .map(|r| {
            Ok(json!({"id":r.uuid("id")?,"email":r.try_get::<String,_>("email")?,"role":r.try_get::<String,_>("role")?,
                "created_by":r.uuid("created_by")?,"created_at":r.time("created_at")?,"expires_at":r.time("expires_at")?,
                "accepted_at":r.opt_time("accepted_at")?,"accepted_by":r.opt_uuid("accepted_by")?,"revoked_at":r.opt_time("revoked_at")?}))
        })
        .collect::<sqlx::Result<Vec<_>>>()?;
    Ok(Json(json!(values)))
}
/// Revoke an outstanding invitation.
#[utoipa::path(
    delete, path="/api/v3/invitations/{id}",
    params(("id"=Uuid, Path, description="Invitation id")),
    responses(
        (status=200,description="{\"revoked\":true}",body=Value),
        (status=401,description="Authentication required"),
        (status=403,description="Browser administrator required"),
        (status=404,description="Invitation not found")
    ),
    security(("cookie"=[])),
    tag="Team"
)]
async fn revoke_invitation(State(state): State<AppState>, principal: Principal, Path(id): Path<Uuid>) -> ApiResult<Json<Value>> {
    principal.browser()?;
    principal.admin()?;
    let mut tx = principal.write(&state).await?;
    let result = sqlx::query("UPDATE invitations SET revoked_at=COALESCE(revoked_at,$2) WHERE id=$1 AND accepted_at IS NULL")
        .bind(db::id(id))
        .bind(db::ts(db::now()))
        .execute(&mut *tx)
        .await?;
    if result.rows_affected() != 1 {
        return Err(ApiError::not_found());
    }
    tx.commit().await?;
    Ok(Json(json!({"revoked":true})))
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
struct CreateKey {
    name: String,
    scope: String,
    expires_in_days: Option<i64>,
}
/// Browser session only (a bearer key cannot mint or escalate credentials). The key is
/// bound to the user and their current version; its scope is capped by their role. The
/// secret is returned once.
#[utoipa::path(
    post, path="/api/v3/keys", request_body=CreateKey,
    responses(
        (status=200,description="Key metadata plus the one-time `secret` (sbe_...)",body=Value),
        (status=400,description="Invalid name, scope or expiry"),
        (status=401,description="Authentication required"),
        (status=403,description="Browser session required or scope exceeds role")
    ),
    security(("cookie"=[])),
    tag="Team"
)]
async fn create_key(State(state): State<AppState>, principal: Principal, Json(input): Json<CreateKey>) -> ApiResult<Json<Value>> {
    principal.browser()?;
    check_key_scope(&principal.role, &input.scope)?;
    let name = input.name.trim();
    if name.is_empty() || name.len() > 100 {
        return Err(ApiError::bad("key name must contain 1..100 bytes"));
    }
    let days = input.expires_in_days.unwrap_or(auth::KEY_DAYS);
    if !(1..=365).contains(&days) {
        return Err(ApiError::bad("key expiry must be 1..365 days"));
    }
    let now = db::now();
    let expires_at = now + Duration::days(days);
    let mut tx = principal.write(&state).await?;
    let key = new_key();
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO api_keys(id,user_id,user_version,name,key_hash,scope,expires_at,created_at) VALUES($1,$2,$3,$4,$5,$6,$7,$8)")
        .bind(db::id(id))
        .bind(db::id(principal.user_id))
        .bind(principal.user_version)
        .bind(name)
        .bind(key_hash(&key))
        .bind(&input.scope)
        .bind(db::ts(expires_at))
        .bind(db::ts(now))
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Json(json!({"id":id,"key":key,"name":name,"scope":input.scope,"expires_at":expires_at})))
}
/// The caller's keys; admins see every key.
#[utoipa::path(
    get, path="/api/v3/keys",
    responses(
        (status=200,description="API keys: id, name, scope, user, created_at, expires_at, last_used_at (never the secret)",body=Value),
        (status=401,description="Authentication required")
    ),
    security(("cookie"=[]),("bearer"=[])),
    tag="Team"
)]
async fn keys(State(state): State<AppState>, principal: Principal) -> ApiResult<Json<Value>> {
    let mut tx = principal.read(&state).await?;
    let rows = sqlx::query("SELECT k.*,u.email FROM api_keys k JOIN users u ON u.id=k.user_id WHERE k.user_id=$1 OR $2='admin' ORDER BY k.created_at DESC,k.id LIMIT 200")
        .bind(db::id(principal.user_id))
        .bind(&principal.role)
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    let values = rows
        .iter()
        .map(|r| {
            Ok(json!({"id":r.uuid("id")?,"name":r.try_get::<String,_>("name")?,"scope":r.try_get::<String,_>("scope")?,
                "user_id":r.uuid("user_id")?,"email":r.try_get::<String,_>("email")?,"created_at":r.time("created_at")?,
                "expires_at":r.time("expires_at")?,"revoked_at":r.opt_time("revoked_at")?}))
        })
        .collect::<sqlx::Result<Vec<_>>>()?;
    Ok(Json(json!(values)))
}
/// Revoke an API key (own key, or any key for admins).
#[utoipa::path(
    delete, path="/api/v3/keys/{id}",
    params(("id"=Uuid, Path, description="API key id")),
    responses(
        (status=200,description="{\"revoked\":true}",body=Value),
        (status=401,description="Authentication required"),
        (status=403,description="Not permitted"),
        (status=404,description="Key not found")
    ),
    security(("cookie"=[])),
    tag="Team"
)]
async fn revoke_key(State(state): State<AppState>, principal: Principal, Path(id): Path<Uuid>) -> ApiResult<Json<Value>> {
    principal.browser()?;
    let mut tx = principal.write(&state).await?;
    let result = sqlx::query("UPDATE api_keys SET revoked_at=COALESCE(revoked_at,$4) WHERE id=$1 AND (user_id=$2 OR $3='admin')")
        .bind(db::id(id))
        .bind(db::id(principal.user_id))
        .bind(&principal.role)
        .bind(db::ts(db::now()))
        .execute(&mut *tx)
        .await?;
    if result.rows_affected() != 1 {
        return Err(ApiError::not_found());
    }
    tx.commit().await?;
    Ok(Json(json!({"revoked":true})))
}
