use crate::AppState;
use axum::{
    Json,
    extract::FromRequestParts,
    http::{StatusCode, request::Parts},
    response::{IntoResponse, Response},
};
use sha2::{Digest, Sha256};
use sqlx::Row;
use starkbot_core::{ErrorBody, ErrorDetail};

pub struct ApiError(pub StatusCode, pub &'static str, pub String);
pub type ApiResult<T> = Result<T, ApiError>;
impl ApiError {
    pub fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self(status, code, message.into())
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
    pub fn not_found() -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", "resource not found")
    }
}
impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.0,
            Json(ErrorBody {
                error: ErrorDetail {
                    code: self.1.into(),
                    message: self.2,
                },
            }),
        )
            .into_response()
    }
}
impl From<sqlx::Error> for ApiError {
    fn from(error: sqlx::Error) -> Self {
        if let sqlx::Error::Database(db) = &error {
            if db.is_unique_violation() {
                return Self::conflict("resource is already bound or session has an active run");
            }
        }
        tracing::warn!(error = %error, "database operation failed");
        Self::unavailable("database unavailable; ensure migrations have been applied")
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
#[derive(Clone)]
pub struct Principal {
    pub owner: String,
    pub scope: String,
}
impl Principal {
    pub fn control(&self) -> ApiResult<()> {
        if self.scope == "control" || self.scope == "admin" {
            Ok(())
        } else {
            Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "insufficient_scope",
                "control scope required",
            ))
        }
    }
}
pub fn key_hash(key: &str) -> String {
    hex::encode(Sha256::digest(key.as_bytes()))
}
impl FromRequestParts<AppState> for Principal {
    type Rejection = ApiError;
    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> ApiResult<Self> {
        let unauthorized = || {
            ApiError::new(
                StatusCode::UNAUTHORIZED,
                "unauthorized",
                "valid bearer API key required",
            )
        };
        let key = parts
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .filter(|v| v.starts_with("sbe_") && v.len() <= 256)
            .ok_or_else(unauthorized)?;
        let row = sqlx::query("SELECT owner,scope FROM api_keys WHERE key_hash=$1 AND owner=$2 AND revoked_at IS NULL")
            .bind(key_hash(key)).bind(&state.config.owner).fetch_optional(state.pool()?).await?.ok_or_else(unauthorized)?;
        Ok(Self {
            owner: row.try_get("owner")?,
            scope: row.try_get("scope")?,
        })
    }
}
