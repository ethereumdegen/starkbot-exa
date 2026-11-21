use crate::AppState;
use axum::{
    Json,
    extract::{FromRequestParts, Path},
    http::{StatusCode, request::Parts},
    response::{IntoResponse, Response},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{Postgres, Row, Transaction};
use uuid::Uuid;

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
        Self::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "dependency_unavailable",
            message,
        )
    }
    pub fn conflict(message: impl Into<String>) -> Self {
        Self::new(StatusCode::CONFLICT, "conflict", message)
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
    pub fn unauthorized() -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "valid authentication required",
        )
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
        (self.0, Json(self.body())).into_response()
    }
}
impl From<sqlx::Error> for ApiError {
    fn from(error: sqlx::Error) -> Self {
        if let sqlx::Error::Database(db) = &error {
            if db.is_unique_violation() {
                return Self::conflict("resource already exists");
            }
            if db.code().as_deref() == Some("42501") {
                return Self::forbidden();
            }
            if db.is_foreign_key_violation() {
                return Self::bad("invalid resource reference");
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
pub fn cookie(parts: &Parts, name: &str) -> Option<String> {
    parts
        .headers
        .get_all("cookie")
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
pub fn csrf_token(token: &str) -> String {
    key_hash(&format!("csrf:{token}"))
}
pub async fn private_response(mut response: Response) -> Response {
    response.headers_mut().insert(
        axum::http::header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("no-store"),
    );
    response.headers_mut().insert(
        axum::http::header::PRAGMA,
        axum::http::HeaderValue::from_static("no-cache"),
    );
    response.headers_mut().insert(
        axum::http::header::REFERRER_POLICY,
        axum::http::HeaderValue::from_static("no-referrer"),
    );
    response
}
#[derive(Clone, Debug)]
pub struct Identity {
    pub user_id: Uuid,
    pub credential_id: Uuid,
    pub credential_kind: String,
    pub scope: String,
}
impl Identity {
    pub fn browser(&self) -> ApiResult<()> {
        if self.credential_kind == "session" {
            Ok(())
        } else {
            Err(ApiError::forbidden())
        }
    }
    pub async fn refresh(&self, state: &AppState) -> ApiResult<Self> {
        let row = sqlx::query("SELECT * FROM starkbot_identity_refresh($1,$2)")
            .bind(self.credential_id)
            .bind(&self.credential_kind)
            .fetch_optional(state.pool()?)
            .await?
            .ok_or_else(ApiError::unauthorized)?;
        Ok(Self {
            user_id: row.try_get("user_id")?,
            credential_id: self.credential_id,
            credential_kind: self.credential_kind.clone(),
            scope: row.try_get("scope")?,
        })
    }
    pub async fn transaction<'a>(
        &self,
        state: &'a AppState,
    ) -> ApiResult<Transaction<'a, Postgres>> {
        let mut tx = state.pool()?.begin().await?;
        let row = sqlx::query("SELECT * FROM starkbot_lock_identity($1,$2)")
            .bind(self.credential_id)
            .bind(&self.credential_kind)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(ApiError::unauthorized)?;
        if row.try_get::<Uuid, _>("user_id")? != self.user_id
            || row.try_get::<String, _>("scope")? != self.scope
        {
            return Err(ApiError::forbidden());
        }
        sqlx::query("SELECT set_config('app.user_id',$1,true)")
            .bind(self.user_id.to_string())
            .execute(&mut *tx)
            .await?;
        Ok(tx)
    }
}
impl FromRequestParts<AppState> for Identity {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> ApiResult<Self> {
        let (token, kind) = if let Some(header) = parts.headers.get("authorization") {
            let token = header
                .to_str()
                .ok()
                .and_then(|v| v.strip_prefix("Bearer "))
                .filter(|v| v.starts_with("sbe_") && v.len() <= 256)
                .ok_or_else(ApiError::unauthorized)?;
            (token.to_owned(), "api_key")
        } else {
            (
                cookie(parts, "starkbot_session")
                    .filter(|v| v.len() <= 256)
                    .ok_or_else(ApiError::unauthorized)?,
                "session",
            )
        };
        if kind == "session" && !matches!(parts.method.as_str(), "GET" | "HEAD" | "OPTIONS") {
            let supplied = parts
                .headers
                .get("x-csrf-token")
                .and_then(|v| v.to_str().ok())
                .ok_or_else(ApiError::forbidden)?;
            if key_hash(supplied) != key_hash(&csrf_token(&token)) {
                return Err(ApiError::forbidden());
            }
            if let Some(origin) = parts.headers.get("origin") {
                let expected = reqwest::Url::parse(&state.config.public_url)
                    .map_err(|_| ApiError::unavailable("PUBLIC_URL is invalid"))?
                    .origin()
                    .ascii_serialization();
                if origin.to_str().ok() != Some(expected.as_str()) {
                    return Err(ApiError::forbidden());
                }
            }
        }
        let row = sqlx::query("SELECT * FROM starkbot_authenticate($1,$2)")
            .bind(key_hash(&token))
            .bind(kind)
            .fetch_optional(state.pool()?)
            .await?
            .ok_or_else(ApiError::unauthorized)?;
        if kind == "session" && !matches!(parts.method.as_str(), "GET" | "HEAD" | "OPTIONS") {
            let supplied = parts
                .headers
                .get("x-csrf-token")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if row.try_get::<String, _>("csrf_hash")? != key_hash(supplied) {
                return Err(ApiError::forbidden());
            }
        }
        Ok(Self {
            user_id: row.try_get("user_id")?,
            credential_id: row.try_get("credential_id")?,
            credential_kind: kind.into(),
            scope: row.try_get("scope")?,
        })
    }
}
#[derive(Clone, Debug)]
pub struct Principal {
    pub project_id: Uuid,
    pub user_id: Uuid,
    pub membership_id: Uuid,
    pub membership_version: i64,
    pub credential_id: Uuid,
    pub credential_kind: String,
    pub role: String,
    pub scope: String,
}
impl Principal {
    pub fn control(&self) -> ApiResult<()> {
        if matches!(self.role.as_str(), "admin" | "member")
            && matches!(self.scope.as_str(), "control" | "admin")
        {
            Ok(())
        } else {
            Err(ApiError::forbidden())
        }
    }
    pub fn admin(&self) -> ApiResult<()> {
        if self.role == "admin" && self.scope == "admin" {
            Ok(())
        } else {
            Err(ApiError::forbidden())
        }
    }
    pub fn browser(&self) -> ApiResult<()> {
        if self.credential_kind == "session" {
            Ok(())
        } else {
            Err(ApiError::forbidden())
        }
    }
    pub async fn refresh(&self, state: &AppState) -> ApiResult<Self> {
        resolve(
            state,
            self.credential_id,
            &self.credential_kind,
            self.project_id,
        )
        .await
    }
    pub async fn transaction<'a>(
        &self,
        state: &'a AppState,
    ) -> ApiResult<Transaction<'a, Postgres>> {
        self.begin_transaction(state, false).await
    }
    /// Membership mutations serialize on the project before locking caller authority.
    /// Taking these locks in reverse order deadlocks concurrent admin self-removals.
    pub async fn membership_transaction<'a>(
        &self,
        state: &'a AppState,
    ) -> ApiResult<Transaction<'a, Postgres>> {
        self.begin_transaction(state, true).await
    }
    async fn begin_transaction<'a>(
        &self,
        state: &'a AppState,
        lock_project: bool,
    ) -> ApiResult<Transaction<'a, Postgres>> {
        let mut tx = state.pool()?.begin().await?;
        sqlx::query(
            "SELECT set_config('app.project_id',$1,true),set_config('app.user_id',$2,true)",
        )
        .bind(self.project_id.to_string())
        .bind(self.user_id.to_string())
        .execute(&mut *tx)
        .await?;
        if lock_project {
            sqlx::query("SELECT id FROM projects WHERE id=$1 FOR NO KEY UPDATE")
                .bind(self.project_id)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(ApiError::forbidden)?;
        }
        let row = sqlx::query("SELECT * FROM starkbot_lock_principal($1,$2,$3)")
            .bind(self.credential_id)
            .bind(&self.credential_kind)
            .bind(self.project_id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(ApiError::forbidden)?;
        if row.try_get::<Uuid, _>("user_id")? != self.user_id
            || row.try_get::<Uuid, _>("membership_id")? != self.membership_id
            || row.try_get::<i64, _>("membership_version")? != self.membership_version
            || row.try_get::<String, _>("role")? != self.role
            || row.try_get::<String, _>("scope")? != self.scope
        {
            return Err(ApiError::forbidden());
        }
        Ok(tx)
    }
}
async fn resolve(state: &AppState, id: Uuid, kind: &str, project: Uuid) -> ApiResult<Principal> {
    let row = sqlx::query("SELECT * FROM starkbot_principal($1,$2,$3)")
        .bind(id)
        .bind(kind)
        .bind(project)
        .fetch_optional(state.pool()?)
        .await?
        .ok_or_else(ApiError::forbidden)?;
    Ok(Principal {
        project_id: project,
        user_id: row.try_get("user_id")?,
        membership_id: row.try_get("membership_id")?,
        membership_version: row.try_get("membership_version")?,
        credential_id: id,
        credential_kind: kind.into(),
        role: row.try_get("role")?,
        scope: row.try_get("scope")?,
    })
}
#[derive(Deserialize)]
struct ProjectPath {
    project_id: Uuid,
}
impl FromRequestParts<AppState> for Principal {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> ApiResult<Self> {
        let identity = Identity::from_request_parts(parts, state).await?;
        let Path(path) = Path::<ProjectPath>::from_request_parts(parts, state)
            .await
            .map_err(|_| ApiError::bad("project path required"))?;
        resolve(
            state,
            identity.credential_id,
            &identity.credential_kind,
            path.project_id,
        )
        .await
    }
}
