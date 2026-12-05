//! Liveness and readiness, plus the JSON error normalization applied to every response.
use crate::{AppState, auth::ApiError};
use axum::{
    Json,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};

#[derive(utoipa::OpenApi)]
#[openapi(paths(live, ready))]
pub struct HealthDoc;

/// Liveness: the process is serving requests.
#[utoipa::path(
    get, path="/health/live",
    responses((status=200,description="{\"status\":\"ok\"}",body=Value)),
    tag="Health"
)]
pub async fn live() -> Json<Value> {
    Json(json!({"status":"ok"}))
}
/// 200 when every required setting is configured and the database answers; 503 naming
/// what is missing otherwise. External credentials are not probed.
#[utoipa::path(
    get, path="/health/ready",
    responses(
        (status=200,description="{\"ready\":true,\"missing\":[],\"external_credentials\":...}",body=Value),
        (status=503,description="{\"ready\":false,\"missing\":[...]} naming missing settings, database or draining",body=Value)
    ),
    tag="Health"
)]
pub async fn ready(State(state): State<AppState>) -> (StatusCode, Json<Value>) {
    let mut missing = state.config.missing();
    if !sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT 1 FROM scheduler_lease WHERE singleton=1)")
        .fetch_one(&state.db.reader)
        .await
        .unwrap_or(false)
    {
        missing.push("database".into());
    }
    if state.shutdown.is_cancelled() {
        missing.push("server draining".into());
    }
    let status = if missing.is_empty() { StatusCode::OK } else { StatusCode::SERVICE_UNAVAILABLE };
    (
        status,
        Json(json!({"ready":missing.is_empty(),"missing":missing,"external_credentials":"configured only; not authenticated or quota-checked"})),
    )
}
/// Client and server errors without a JSON body get the standard error envelope.
pub async fn normalize_error(response: Response) -> Response {
    let status = response.status();
    if (status.is_client_error() || status.is_server_error())
        && !response
            .headers()
            .get("content-type")
            .is_some_and(|v| v.as_bytes().starts_with(b"application/json"))
    {
        let code = match status {
            StatusCode::METHOD_NOT_ALLOWED => "method_not_allowed",
            StatusCode::PAYLOAD_TOO_LARGE => "input_too_large",
            _ => "invalid_request",
        };
        return ApiError::new(status, code, status.canonical_reason().unwrap_or("request rejected")).into_response();
    }
    response
}
