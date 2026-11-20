#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
use anyhow::{Context, Result, bail};
use futures_util::StreamExt;
use serde::Serialize;
use serde_json::{Value, json};
use starkbot_cli::SseDecoder;
use starkbot_core::{ErrorBody, Event};
use std::{
    sync::{Arc, Mutex},
    time::Duration,
};
use tauri::{Emitter, State};
use tauri_plugin_opener::OpenerExt;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

struct Connection {
    http: reqwest::Client,
    base: String,
    key: String,
}
#[derive(Default)]
struct Inner {
    connection: Option<Arc<Connection>>,
    stream: Option<(String, CancellationToken)>,
}
#[derive(Default)]
struct NativeState {
    inner: Mutex<Inner>,
}
#[derive(Serialize)]
struct ApiResponse {
    data: Value,
    next_cursor: Option<String>,
}

fn origin(value: &str) -> Result<String> {
    let url = reqwest::Url::parse(value).context("Invalid server origin")?;
    if url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        bail!("Server must be an origin without credentials, path, query or fragment");
    }
    secure_http(&url)?;
    Ok(url.as_str().trim_end_matches('/').to_owned())
}
fn secure_http(url: &reqwest::Url) -> Result<()> {
    let loopback = matches!(
        url.host_str(),
        Some("localhost" | "127.0.0.1" | "[::1]" | "::1")
    );
    if url.scheme() != "https" && !(url.scheme() == "http" && loopback) {
        bail!("HTTPS is required except on loopback HTTP");
    }
    Ok(())
}
fn connection(state: &NativeState) -> Result<Arc<Connection>, String> {
    state
        .inner
        .lock()
        .map_err(|_| "Native connection lock failed".to_owned())?
        .connection
        .clone()
        .ok_or_else(|| "Connect first".to_owned())
}
fn is_uuid(value: &str) -> bool {
    Uuid::parse_str(value).is_ok()
}

/// The native bridge is not an arbitrary HTTP proxy. Only the durable agent API
/// is exposed, with enumerated methods, path shapes and cursor query parameters.
fn allow_request(method: &str, path: &str) -> Result<()> {
    let (route, query) = path.split_once('?').unwrap_or((path, ""));
    let parts: Vec<_> = route.split('/').collect();
    let allowed = match (method, parts.as_slice()) {
        ("GET" | "POST", ["", "sessions"]) => true,
        ("GET", ["", "sessions", id]) => is_uuid(id),
        ("GET", ["", "sessions", id, "messages" | "runs" | "diff"]) => is_uuid(id),
        ("POST", ["", "sessions", id, "messages" | "release-workspace"]) => is_uuid(id),
        ("GET", ["", "runs", id]) => is_uuid(id),
        ("GET", ["", "runs", id, "trace" | "approvals"]) => is_uuid(id),
        ("POST", ["", "runs", id, "steer" | "cancel" | "reconcile"]) => is_uuid(id),
        ("POST", ["", "approvals", id, "resolve"]) => is_uuid(id),
        _ => false,
    };
    if !allowed {
        bail!("Unsupported native API method or path");
    }
    if !query.is_empty() {
        let paginated = matches!(
            parts.as_slice(),
            ["", "sessions"] | ["", "sessions", _, "runs" | "messages"] | ["", "runs", _, "trace"]
        );
        if method != "GET" || !paginated {
            bail!("Query is not allowed for this route");
        }
        let mut seen_limit = false;
        let mut seen_after = false;
        for field in query.split('&') {
            let (key, value) = field.split_once('=').context("Invalid query parameter")?;
            match key {
                "limit" if !seen_limit => {
                    let number: u32 = value.parse()?;
                    if number == 0 || number > 1000 {
                        bail!("Invalid page size");
                    }
                    seen_limit = true;
                }
                "after" if !seen_after => {
                    let numeric =
                        parts.get(1) == Some(&"runs") || parts.get(3) == Some(&"messages");
                    let valid = if numeric {
                        value.parse::<i64>().is_ok_and(|n| n >= 0)
                    } else {
                        is_uuid(value)
                    };
                    if !valid {
                        bail!("Invalid cursor");
                    }
                    seen_after = true;
                }
                _ => bail!("Unsupported query parameter"),
            }
        }
    }
    Ok(())
}
async fn request(
    connection: &Connection,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> Result<ApiResponse> {
    allow_request(method, path)?;
    let mut request = connection
        .http
        .request(
            method.parse::<reqwest::Method>()?,
            format!("{}/api/v1{path}", connection.base),
        )
        .bearer_auth(&connection.key)
        .timeout(Duration::from_secs(60));
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.context("API request failed")?;
    let status = response.status();
    let next_cursor = response
        .headers()
        .get("x-next-cursor")
        .map(|value| value.to_str().map(str::to_owned))
        .transpose()?;
    let mut bytes = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        if bytes.len() + chunk.len() > 8 * 1024 * 1024 {
            bail!("API response exceeds 8 MiB");
        }
        bytes.extend_from_slice(&chunk);
    }
    if !status.is_success() {
        if let Ok(error) = serde_json::from_slice::<ErrorBody>(&bytes) {
            bail!("{}: {} ({status})", error.error.code, error.error.message);
        }
        bail!("API returned {status}");
    }
    let data = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).context("Invalid API JSON")?
    };
    Ok(ApiResponse { data, next_cursor })
}
#[tauri::command]
async fn connect_server(
    state: State<'_, NativeState>,
    base: String,
    key: String,
) -> Result<(), String> {
    let result = async {
        let base = origin(&base)?;
        if key.is_empty() || key.len() > 8192 || key.chars().any(char::is_whitespace) {
            bail!("Expected one API key");
        }
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .build()?;
        let connection = Arc::new(Connection { http, base, key });
        request(&connection, "GET", "/sessions?limit=1", None).await?;
        let mut inner = state
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("Native connection lock failed"))?;
        if let Some((_, cancel)) = inner.stream.take() {
            cancel.cancel();
        }
        inner.connection = Some(connection);
        Ok::<_, anyhow::Error>(())
    }
    .await;
    result.map_err(|error| error.to_string())
}
#[tauri::command]
fn disconnect_server(state: State<'_, NativeState>) -> Result<(), String> {
    let mut inner = state
        .inner
        .lock()
        .map_err(|_| "Native connection lock failed".to_owned())?;
    if let Some((_, cancel)) = inner.stream.take() {
        cancel.cancel();
    }
    inner.connection = None;
    Ok(())
}
#[tauri::command]
async fn api_request(
    state: State<'_, NativeState>,
    method: String,
    path: String,
    body: Option<Value>,
) -> Result<ApiResponse, String> {
    let connection = connection(&state)?;
    if method == "GET" && body.is_some() {
        return Err("GET bodies are not supported".into());
    }
    request(&connection, &method, &path, body)
        .await
        .map_err(|error| error.to_string())
}
#[tauri::command]
fn stop_stream(state: State<'_, NativeState>, stream_id: String) -> Result<(), String> {
    let mut inner = state
        .inner
        .lock()
        .map_err(|_| "Native connection lock failed".to_owned())?;
    if inner
        .stream
        .as_ref()
        .is_some_and(|(id, _)| id == &stream_id)
    {
        if let Some((_, cancel)) = inner.stream.take() {
            cancel.cancel();
        }
    }
    Ok(())
}
#[tauri::command]
fn stream_run(
    app: tauri::AppHandle,
    state: State<'_, NativeState>,
    run_id: Uuid,
    after: i64,
    stream_id: String,
) -> Result<(), String> {
    if after < 0
        || stream_id.is_empty()
        || stream_id.len() > 32
        || !stream_id.bytes().all(|b| b.is_ascii_digit())
    {
        return Err("Invalid stream cursor or subscription ID".into());
    }
    let connection = connection(&state)?;
    let cancel = CancellationToken::new();
    {
        let mut inner = state
            .inner
            .lock()
            .map_err(|_| "Native connection lock failed".to_owned())?;
        if let Some((_, old)) = inner.stream.replace((stream_id.clone(), cancel.clone())) {
            old.cancel();
        }
    }
    tauri::async_runtime::spawn(async move {
        let result = stream_events(&app, &connection, run_id, after, &stream_id, &cancel).await;
        let error = if cancel.is_cancelled() {
            None
        } else {
            result.err().map(|error| error.to_string())
        };
        let _ = app.emit_to(
            "main",
            "starkbot-stream",
            json!({"stream_id":stream_id,"closed":true,"error":error}),
        );
    });
    Ok(())
}
async fn stream_events(
    app: &tauri::AppHandle,
    connection: &Connection,
    run_id: Uuid,
    mut cursor: i64,
    stream_id: &str,
    cancel: &CancellationToken,
) -> Result<()> {
    let request = connection
        .http
        .get(format!(
            "{}/api/v1/runs/{run_id}/events?after={cursor}",
            connection.base
        ))
        .bearer_auth(&connection.key)
        .header("Accept", "text/event-stream")
        .header("Last-Event-ID", cursor.to_string());
    let response = tokio::select! { _ = cancel.cancelled() => return Ok(()), response = request.send() => response? };
    if !response.status().is_success() {
        bail!("Event stream returned {}", response.status());
    }
    let mut stream = response.bytes_stream();
    let mut decoder = SseDecoder::default();
    loop {
        let next = tokio::select! {
            _ = cancel.cancelled() => return Ok(()),
            next = tokio::time::timeout(Duration::from_secs(45), stream.next()) => next.context("Event stream idle timeout")?,
        };
        let Some(bytes) = next else {
            return Ok(());
        };
        for frame in decoder.push(&bytes?)? {
            let event: Event = serde_json::from_str(&frame.data).context("Invalid event JSON")?;
            if event.run_id != run_id {
                bail!("Event identity mismatch");
            }
            if !frame.id.is_empty() && frame.id.parse::<i64>()? != event.id {
                bail!("Event cursor mismatch");
            }
            if event.id <= cursor {
                continue;
            }
            cursor = event.id;
            app.emit_to(
                "main",
                "starkbot-stream",
                json!({"stream_id":stream_id,"event":event}),
            )?;
        }
    }
}
#[tauri::command]
fn open_preview(app: tauri::AppHandle, url: String) -> Result<(), String> {
    let parsed = reqwest::Url::parse(&url).map_err(|_| "Invalid preview URL".to_owned())?;
    secure_http(&parsed).map_err(|error| error.to_string())?;
    if parsed.host_str().is_none() || !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("Preview URLs cannot contain credentials".into());
    }
    app.opener()
        .open_url(parsed.as_str(), None::<&str>)
        .map_err(|error| error.to_string())
}
fn main() {
    tauri::Builder::default()
        .manage(NativeState::default())
        .plugin(tauri_plugin_opener::init())
        .invoke_handler(tauri::generate_handler![
            connect_server,
            disconnect_server,
            api_request,
            stream_run,
            stop_stream,
            open_preview
        ])
        .build(tauri::generate_context!())
        .expect("initializing Starkbot desktop")
        .run(|app, event| {
            if matches!(event, tauri::RunEvent::Exit) {
                use tauri::Manager;
                let state = app.state::<NativeState>();
                if let Ok(mut inner) = state.inner.lock() {
                    if let Some((_, cancel)) = inner.stream.take() {
                        cancel.cancel();
                    }
                    inner.connection = None;
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn bridge_restricts_origins_and_routes() {
        assert!(origin("https://agent.example").is_ok());
        assert!(origin("http://127.0.0.1:8080").is_ok());
        for url in [
            "http://agent.example",
            "file:///etc/passwd",
            "https://key@agent.example",
            "https://agent.example/?token=key",
        ] {
            assert!(origin(url).is_err());
        }
        let id = "11111111-1111-4111-8111-111111111111";
        assert!(allow_request("GET", &format!("/runs/{id}/trace?after=2&limit=1000")).is_ok());
        assert!(
            allow_request(
                "GET",
                &format!("/sessions/{id}/messages?after=123&limit=100")
            )
            .is_ok()
        );
        assert!(allow_request("GET", &format!("/sessions/{id}/messages?after={id}")).is_err());
        assert!(allow_request("GET", &format!("/sessions/{id}/runs?after={id}&limit=100")).is_ok());
        assert!(allow_request("GET", &format!("/sessions/{id}/runs?after=123")).is_err());
        assert!(allow_request("POST", &format!("/sessions/{id}/release-workspace")).is_ok());
        assert!(allow_request("GET", &format!("/sessions/{id}/release-workspace")).is_err());
        for path in [
            "https://evil.example",
            "/../health/live",
            "/sessions?token=secret",
            "/sessions?limit=2&limit=3",
            "/sessions#secret",
        ] {
            assert!(allow_request("GET", path).is_err());
        }
        assert!(allow_request("DELETE", &format!("/runs/{id}")).is_err());
    }
}
