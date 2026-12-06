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
/// 200 when every required setting is configured and the database answers reads and
/// writes; 503 naming what is missing otherwise. External credentials are not probed.
/// Also reports storage (database, WAL and free disk bytes, `disk_low` under 10 % free)
/// and Litestream replication; neither changes the status.
#[utoipa::path(
    get, path="/health/ready",
    responses(
        (status=200,description="{\"ready\":true,\"missing\":[],\"writer\":\"ok\",\"database_bytes\":...,\"wal_bytes\":...,\"disk_free_bytes\":...,\"disk_low\":false,\"replication_stale\":false,\"replication\":{...},\"external_credentials\":...}",body=Value),
        (status=503,description="{\"ready\":false,\"missing\":[...]} naming missing settings, database, database writer or draining",body=Value)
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
    let writer = writer_probe(&state.db).await;
    if writer != "ok" {
        missing.push("database writer".into());
    }
    if state.shutdown.is_cancelled() {
        missing.push("server draining".into());
    }
    let status = if missing.is_empty() { StatusCode::OK } else { StatusCode::SERVICE_UNAVAILABLE };
    let mut body = crate::storage::report(&state.config.data_dir).await;
    body["ready"] = json!(missing.is_empty());
    body["missing"] = json!(missing);
    body["writer"] = json!(writer);
    body["external_credentials"] = json!("configured only; not authenticated or quota-checked");
    (status, Json(body))
}
/// How long readiness waits for the single writer connection.
const WRITER_PROBE: std::time::Duration = std::time::Duration::from_secs(3);
/// `BEGIN IMMEDIATE; ROLLBACK` on the writer: `"ok"`, `"busy"` (not acquired within
/// [`WRITER_PROBE`]) or `"error"`.
async fn writer_probe(db: &crate::db::Db) -> &'static str {
    let probe = async {
        let tx = db.write().await?;
        tx.rollback().await
    };
    match tokio::time::timeout(WRITER_PROBE, probe).await {
        Ok(Ok(())) => "ok",
        Ok(Err(error)) => {
            tracing::warn!(%error, "readiness: the database writer failed");
            "error"
        }
        Err(_) => "busy",
    }
}
/// Client and server errors without a JSON body get the standard error envelope. A 400 or
/// 422 keeps its plain-text detail (axum's JSON, path and query rejections name the field
/// and the expected type).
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
        let reason = status.canonical_reason().unwrap_or("request rejected");
        let message = if matches!(status, StatusCode::BAD_REQUEST | StatusCode::UNPROCESSABLE_ENTITY) {
            let text = axum::body::to_bytes(response.into_body(), 4096).await.ok().map(|b| String::from_utf8_lossy(&b).trim().to_owned());
            match text.filter(|t| !t.is_empty()) {
                Some(detail) => format!("{reason}: {}", detail.chars().take(512).collect::<String>()),
                None => reason.to_owned(),
            }
        } else {
            reason.to_owned()
        };
        return ApiError::new(status, code, message).into_response();
    }
    response
}

#[cfg(test)]
mod tests {
    use crate::auth_tests::{Auth, Fixture};
    use axum::http::StatusCode;
    use serde_json::json;

    #[tokio::test]
    async fn request_body_errors_name_the_field_and_type() {
        let f = Fixture::new(&[]).await;
        let admin = f.admin().await;
        let (status, _, body) = f.call("POST", "/api/v3/bots", Auth::Browser(&admin), Some(json!({"name":"B","colour":"#336699"}))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        assert_eq!(body["error"]["code"], "invalid_request");
        let message = body["error"]["message"].as_str().unwrap();
        assert!(message.starts_with("Unprocessable Entity: ") && message.contains("color"), "{message}");
        let (status, _, body) = f.call("POST", "/api/v3/bots", Auth::Browser(&admin), Some(json!({"name":7,"color":"#336699"}))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
        let message = body["error"]["message"].as_str().unwrap();
        assert!(message.contains("name") && message.contains("expected a string"), "{message}");
    }

    #[tokio::test]
    async fn readiness_probes_the_writer_and_reports_storage() {
        let f = Fixture::new(&[]).await;
        let (status, body) = super::ready(axum::extract::State(f.state.clone())).await;
        assert_eq!(status, StatusCode::OK, "{:?}", body.0);
        assert_eq!(body.0["writer"], "ok");
        assert!(body.0["database_bytes"].as_u64().unwrap() > 0);
        assert!(body.0["disk_free_bytes"].is_u64() && body.0["disk_low"].is_boolean() && body.0["replication"].is_object());
        // A writer held past the probe timeout: not ready, named.
        let held = f.state.db.write().await.unwrap();
        let (status, body) = super::ready(axum::extract::State(f.state.clone())).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body.0["writer"], "busy");
        assert!(body.0["missing"].as_array().unwrap().iter().any(|m| m == "database writer"));
        held.rollback().await.unwrap();
    }
}
