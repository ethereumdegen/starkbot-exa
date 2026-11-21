#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]
use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
use serde::Serialize;
use serde_json::{Value, json};
use starkbot_cli::SseDecoder;
use starkbot_core::Event;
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
    projects: Vec<Uuid>,
}
#[derive(Default)]
struct Inner {
    connection: Option<Arc<Connection>>,
    stream: Option<(String, CancellationToken)>,
    socket: Option<(Uuid, CancellationToken, tokio::sync::mpsc::Sender<String>)>,
}
#[derive(Default)]
struct NativeState {
    inner: Mutex<Inner>,
}
#[derive(Serialize)]
struct ApiResponse {
    data: Value,
    next_cursor: Option<String>,
    prev_cursor: Option<String>,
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

/// Only enumerated v2 routes on the verified server are exposed. No shell,
/// filesystem, arbitrary URL, URL credentials or bearer query transport exists.
fn allow_request(method: &str, path: &str) -> Result<Option<Uuid>> {
    let (route, query) = path.split_once('?').unwrap_or((path, ""));
    let parts: Vec<_> = route.split('/').collect();
    if method == "GET" && route == "/api/v2/me" && query.is_empty() {
        return Ok(None);
    }
    if method == "GET" && route == "/api/v2/projects" {
        let mut seen = std::collections::HashSet::new();
        for (key, value) in reqwest::Url::parse(&format!("https://native.invalid{path}"))?.query_pairs() {
            if !seen.insert(key.to_string()) {
                bail!("Duplicate query parameter");
            }
            let valid = match key.as_ref() {
                "after" => is_uuid(&value),
                "limit" => value.parse::<u32>().is_ok_and(|v| (1..=100).contains(&v)),
                _ => false,
            };
            if !valid { bail!("Unsupported query parameter"); }
        }
        if path.contains(['#', '\\']) { bail!("Invalid native API path"); }
        return Ok(None);
    }
    let ["", "api", "v2", "projects", project, rest @ ..] = parts.as_slice() else {
        bail!("Unsupported native API path");
    };
    let project = Uuid::parse_str(project)?;
    let allowed = match (method, rest) {
        ("GET", []) => true,
        ("GET" | "POST", ["sessions" | "integrations"]) => true,
        ("GET", ["sessions", "read-state"]) => true,
        ("GET" | "POST", ["sessions", id, "read"]) => is_uuid(id),
        ("GET" | "PATCH", ["sessions", id]) => is_uuid(id),
        ("GET", ["sessions", id, "messages" | "runs" | "diff" | "inputs"]) => is_uuid(id),
        ("POST", ["sessions", id, "messages" | "release-workspace" | "inputs"]) => is_uuid(id),
        ("DELETE", ["sessions", id, "inputs", input]) => is_uuid(id) && is_uuid(input),
        ("GET", ["runs", id]) => is_uuid(id),
        ("GET", ["runs", id, "trace" | "approvals"]) => is_uuid(id),
        ("POST", ["runs", id, "steer" | "cancel" | "reconcile"]) => is_uuid(id),
        ("POST", ["approvals", id, "resolve"]) => is_uuid(id),
        ("GET", ["channels" | "boards" | "members" | "keys"]) => true,
        ("GET", ["usage" | "settings" | "budget" | "policy" | "models"]) => true,
        ("PUT", ["budget" | "policy"]) => true,
        ("GET", ["channels" | "boards" | "notes", id]) => is_uuid(id),
        ("GET", ["channels", id, "messages"]) => is_uuid(id),
        ("GET", ["notes", id, "revisions"]) => is_uuid(id),
        ("GET", ["chat", "search"]) => true,
        ("POST", ["commands"]) => true,
        ("DELETE", ["integrations", id]) => is_uuid(id),
        _ => false,
    };
    if !allowed {
        bail!("Unsupported native API method or path");
    }
    let mut seen = std::collections::HashSet::new();
    for (key, value) in reqwest::Url::parse(&format!("https://native.invalid{path}"))?.query_pairs()
    {
        if !seen.insert(key.to_string()) {
            bail!("Duplicate query parameter");
        }
        let valid = match (method, rest, key.as_ref()) {
            ("GET", ["chat", "search"], "q") => !value.trim().is_empty() && value.len() <= 500,
            ("GET", ["chat", "search"], "channel_id" | "before") => is_uuid(&value),
            ("GET", ["chat", "search"], "limit") => {
                value.parse::<u32>().is_ok_and(|v| (1..=100).contains(&v))
            }
            (
                "GET",
                ["channels" | "boards" | "members" | "keys" | "integrations"],
                "after",
            ) => is_uuid(&value),
            (
                "GET",
                ["channels" | "boards" | "members" | "keys" | "integrations"],
                "limit",
            ) => value.parse::<u32>().is_ok_and(|v| (1..=100).contains(&v)),
            ("GET", ["runs", _, "approvals"], "after") => is_uuid(&value),
            ("GET", ["runs", _, "approvals"], "limit") => {
                value.parse::<u32>().is_ok_and(|v| (1..=100).contains(&v))
            }
            ("GET", ["sessions", "read-state"], "after") => is_uuid(&value),
            ("GET", ["sessions", "read-state"], "limit") => {
                value.parse::<u32>().is_ok_and(|v| (1..=100).contains(&v))
            }
            ("GET", ["boards", _], "before") => is_uuid(&value),
            ("GET", ["boards", _], "limit") => {
                value.parse::<u32>().is_ok_and(|v| (1..=200).contains(&v))
            }
            ("GET", ["channels", _, "messages"], "before") => {
                value.parse::<i64>().is_ok_and(|v| v >= 0)
            }
            ("GET", ["channels", _, "messages"], "reply_to") => is_uuid(&value),
            ("GET", ["channels", _, "messages"], "limit") => {
                value.parse::<u32>().is_ok_and(|v| (1..=100).contains(&v))
            }
            ("GET", ["sessions"], "after") | ("GET", ["sessions", _, "runs"], "after") => {
                is_uuid(&value)
            }
            ("GET", ["sessions", _, "messages"], "after")
            | ("GET", ["runs", _, "trace"], "after") => value.parse::<i64>().is_ok_and(|v| v >= 0),
            ("GET", ["sessions", _, "messages"], "before") => {
                value.parse::<i64>().is_ok_and(|v| v >= 0)
            }
            ("GET", ["sessions", _, "messages"], "tail") => value == "true",
            ("GET", ["sessions"], "limit")
            | ("GET", ["sessions", _, "runs" | "messages"], "limit")
            | ("GET", ["runs", _, "trace"], "limit") => {
                value.parse::<u32>().is_ok_and(|v| (1..=1000).contains(&v))
            }
            _ => false,
        };
        if !valid {
            bail!("Unsupported query parameter");
        }
    }
    if route.contains(['%', '#', '\\'])
        || path.contains('#')
        || (!query.is_empty() && method != "GET")
    {
        bail!("Invalid native API path");
    }
    Ok(Some(project))
}
async fn request(
    connection: &Connection,
    method: &str,
    path: &str,
    body: Option<Value>,
) -> Result<ApiResponse> {
    if let Some(project) = allow_request(method, path)? {
        if !connection.projects.contains(&project) {
            bail!("Project not authorized by verified profile");
        }
    }
    let mut request = connection
        .http
        .request(
            method.parse::<reqwest::Method>()?,
            format!("{}{path}", connection.base),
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
    let prev_cursor = response
        .headers()
        .get("x-prev-cursor")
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
        bail!("{}", encode_http_error(status.as_u16(), &bytes));
    }
    let data = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).context("Invalid API JSON")?
    };
    Ok(ApiResponse {
        data,
        next_cursor,
        prev_cursor,
    })
}
/// Invoke rejection is a string, so HTTP errors use an explicitly versionless
/// JSON envelope understood by the shared adapter. Transport/allowlist failures
/// remain ordinary errors; never reinterpret arbitrary server text as a draft.
fn encode_http_error(status: u16, bytes: &[u8]) -> String {
    let mut error = json!({"code":"http_error","message":format!("API returned HTTP {status}")});
    if let Ok(value) = serde_json::from_slice::<Value>(bytes) {
        if let Some(source) = value.get("error").filter(|value| {
            value.get("code").is_some_and(Value::is_string)
                && value.get("message").is_some_and(Value::is_string)
        }) {
            error["code"] = source["code"].clone();
            error["message"] = source["message"].clone();
            for field in ["current", "draft"] {
                if let Some(value) = source.get(field) {
                    error[field] = value.clone();
                }
            }
        }
    }
    json!({"status":status,"error":error}).to_string()
}
#[tauri::command]
async fn starkbot_connect(
    state: State<'_, NativeState>,
    base_url: String,
    api_key: String,
) -> Result<Value, String> {
    let result = async {
        let base = origin(&base_url)?;
        let key = api_key;
        if key.is_empty() || key.len() > 8192 || key.chars().any(char::is_whitespace) {
            bail!("Expected one API key");
        }
        let http = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .build()?;
        let mut connection = Connection {
            http,
            base,
            key,
            projects: Vec::new(),
        };
        let profile = request(&connection, "GET", "/api/v2/me", None).await?.data;
        connection.projects = profile["projects"]
            .as_array()
            .context("Invalid project membership profile")?
            .iter()
            .map(|item| {
                let id = item["id"].as_str().context("Invalid project ID")?;
                if !matches!(item["role"].as_str(), Some("admin" | "member" | "viewer")) {
                    bail!("Invalid project role");
                }
                Ok(Uuid::parse_str(id)?)
            })
            .collect::<Result<Vec<_>>>()?;
        let connection = Arc::new(connection);
        let mut inner = state
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("Native connection lock failed"))?;
        if let Some((_, cancel)) = inner.stream.take() {
            cancel.cancel();
        }
        if let Some((_, cancel, _)) = inner.socket.take() {
            cancel.cancel();
        }
        inner.connection = Some(connection);
        Ok::<_, anyhow::Error>(profile)
    }
    .await;
    result.map_err(|error| error.to_string())
}
#[tauri::command]
fn starkbot_disconnect(state: State<'_, NativeState>) -> Result<(), String> {
    let mut inner = state
        .inner
        .lock()
        .map_err(|_| "Native connection lock failed".to_owned())?;
    if let Some((_, cancel)) = inner.stream.take() {
        cancel.cancel();
    }
    if let Some((_, cancel, _)) = inner.socket.take() {
        cancel.cancel();
    }
    inner.connection = None;
    Ok(())
}
#[tauri::command]
async fn starkbot_api(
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
fn starkbot_stop_stream(state: State<'_, NativeState>, stream_id: String) -> Result<(), String> {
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
fn starkbot_stream(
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
    let project = state
        .inner
        .lock()
        .map_err(|_| "Native connection lock failed".to_owned())?
        .socket
        .as_ref()
        .map(|socket| socket.0)
        .ok_or_else(|| "Select a project first".to_owned())?;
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
        let result =
            stream_events(&app, &connection, project, run_id, after, &stream_id, &cancel).await;
        let error = if cancel.is_cancelled() {
            None
        } else {
            result.err().map(|error| error.to_string())
        };
        let _ = app.emit_to(
            "main",
            "starkbot-stream-state",
            json!({"stream_id":stream_id,"closed":true,"error":error}),
        );
    });
    Ok(())
}
async fn stream_events(
    app: &tauri::AppHandle,
    connection: &Connection,
    project: Uuid,
    run_id: Uuid,
    mut cursor: i64,
    stream_id: &str,
    cancel: &CancellationToken,
) -> Result<()> {
    let request = connection
        .http
        .get(format!(
            "{}/api/v2/projects/{project}/runs/{run_id}/events?after={cursor}",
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
                "starkbot-event",
                json!({"stream_id":stream_id,"event":event}),
            )?;
        }
    }
}
#[tauri::command]
async fn starkbot_realtime_connect(
    app: tauri::AppHandle,
    state: State<'_, NativeState>,
    project_id: Uuid,
) -> Result<(), String> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let connection = connection(&state)?;
    if !connection.projects.contains(&project_id) {
        return Err("Project is not authorized".into());
    }
    let cancel = CancellationToken::new();
    let (sender, mut receiver) = tokio::sync::mpsc::channel::<String>(64);
    {
        let mut inner = state
            .inner
            .lock()
            .map_err(|_| "Native connection lock failed".to_owned())?;
        if let Some((_, old, _)) = inner.socket.take() {
            old.cancel();
        }
        if let Some((_, old)) = inner.stream.take() {
            old.cancel();
        }
        inner.socket = Some((project_id, cancel.clone(), sender));
    }
    let result = async {
        let scheme = if connection.base.starts_with("https:") { "wss" } else { "ws" };
        let authority = connection.base.split_once("://").context("Invalid origin")?.1;
        let mut request = format!("{scheme}://{authority}/api/v2/projects/{project_id}/realtime").into_client_request()?;
        request.headers_mut().insert("authorization", format!("Bearer {}", connection.key).parse()?);
        let mut config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default();
        config.max_message_size = Some(1024 * 1024);
        config.max_frame_size = Some(1024 * 1024);
        let (socket, _) = tokio::select! {
            _ = cancel.cancelled() => bail!("Connection replaced"),
            result = tokio::time::timeout(Duration::from_secs(15), tokio_tungstenite::connect_async_with_config(request, Some(config), false)) => result.context("Realtime connection timed out")??,
        };
        Ok::<_, anyhow::Error>(socket)
    }.await;
    let socket = match result {
        Ok(socket) => socket,
        Err(error) => {
            cancel.cancel();
            return Err(error.to_string());
        }
    };
    tauri::async_runtime::spawn(async move {
        use tokio_tungstenite::tungstenite::Message;
        let (mut sink, mut source) = socket.split();
        let result = async {
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => { let _ = sink.close().await; return Ok::<_, anyhow::Error>(()); }
                    frame = receiver.recv() => {
                        let Some(frame) = frame else { return Ok(()); };
                        sink.send(Message::Text(frame.into())).await?;
                    }
                    frame = source.next() => {
                        match frame.context("Realtime connection closed")?? {
                            Message::Text(text) => {
                                if text.len() > 1024 * 1024 { bail!("Realtime frame exceeds 1 MiB"); }
                                let frame: Value = serde_json::from_str(&text)?;
                                if !cancel.is_cancelled() { app.emit_to("main", "starkbot-realtime", frame)?; }
                            }
                            Message::Ping(payload) => sink.send(Message::Pong(payload)).await?,
                            Message::Close(_) => return Ok(()),
                            Message::Binary(_) => bail!("Binary realtime frames are not supported"),
                            _ => {}
                        }
                    }
                }
            }
        }.await;
        if !cancel.is_cancelled() {
            let mut frame = json!({"type":"disconnected","project_id":project_id});
            if let Err(error) = result {
                frame["error"] = json!({"message":error.to_string()});
            }
            let _ = app.emit_to("main", "starkbot-realtime", frame);
        }
        cancel.cancel();
    });
    Ok(())
}
#[tauri::command]
fn starkbot_realtime_send(state: State<'_, NativeState>, frame: Value) -> Result<(), String> {
    let kind = frame["type"]
        .as_str()
        .ok_or_else(|| "Missing realtime frame type".to_owned())?;
    if !matches!(
        kind,
        "subscribe" | "unsubscribe" | "presence" | "typing" | "drag" | "command"
    ) {
        return Err("Unsupported realtime frame type".into());
    }
    let bytes = serde_json::to_string(&frame).map_err(|error| error.to_string())?;
    if bytes.len() > 64 * 1024 {
        return Err("Realtime frame exceeds 64 KiB".into());
    }
    let inner = state
        .inner
        .lock()
        .map_err(|_| "Native connection lock failed".to_owned())?;
    let (_, cancel, sender) = inner
        .socket
        .as_ref()
        .ok_or_else(|| "Connect realtime first".to_owned())?;
    if cancel.is_cancelled() {
        return Err("Realtime is disconnected".into());
    }
    sender
        .try_send(bytes)
        .map_err(|_| "Realtime output is full or disconnected".to_owned())
}
#[tauri::command]
fn starkbot_realtime_disconnect(state: State<'_, NativeState>) -> Result<(), String> {
    let mut inner = state
        .inner
        .lock()
        .map_err(|_| "Native connection lock failed".to_owned())?;
    if let Some((_, cancel, _)) = inner.socket.take() {
        cancel.cancel();
    }
    if let Some((_, cancel)) = inner.stream.take() {
        cancel.cancel();
    }
    Ok(())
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
            starkbot_connect,
            starkbot_disconnect,
            starkbot_api,
            starkbot_stream,
            starkbot_stop_stream,
            starkbot_realtime_connect,
            starkbot_realtime_send,
            starkbot_realtime_disconnect,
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
                    if let Some((_, cancel, _)) = inner.socket.take() {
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
    fn http_boundary_preserves_conflict_context_without_forwarding_unknown_fields() {
        let rejected = encode_http_error(409, br#"{"error":{"code":"conflict","message":"Task changed","current":{"id":"note","version":7,"body":"committed"},"draft":{"body":"local draft"},"provider_data":{"private":"not a supported error field"}}}"#);
        let envelope: Value = serde_json::from_str(&rejected).unwrap();
        assert_eq!(envelope["status"], 409);
        assert_eq!(envelope["error"]["code"], "conflict");
        assert_eq!(envelope["error"]["current"]["version"], 7);
        assert_eq!(envelope["error"]["draft"]["body"], "local draft");
        assert!(envelope["error"].get("provider_data").is_none());
        for body in [
            b"<html>upstream failure</html>".as_slice(),
            br#"{"error":{"message":42,"current":{"secret":"not a valid error"}}}"#.as_slice(),
        ] {
            let envelope: Value = serde_json::from_str(&encode_http_error(502, body)).unwrap();
            assert_eq!(envelope["status"], 502);
            assert_eq!(envelope["error"]["code"], "http_error");
            assert!(envelope["error"].get("current").is_none());
        }
    }
    #[test]
    fn bridge_restricts_origins_and_project_routes() {
        assert!(origin("https://agent.example").is_ok());
        assert!(origin("http://127.0.0.1:8080").is_ok());
        for value in [
            "http://agent.example",
            "file:///etc/passwd",
            "https://key@agent.example",
            "https://agent.example/?key=x",
        ] {
            assert!(origin(value).is_err());
        }
        let id = "11111111-1111-4111-8111-111111111111";
        let base = format!("/api/v2/projects/{id}");
        for path in [
            format!("{base}/runs/{id}/trace?after=2&limit=1000"),
            format!("{base}/sessions/{id}/runs?after={id}"),
            format!("{base}/channels/{id}/messages?before=2"),
            format!("{base}/chat/search?q=hello%20world"),
        ] {
            assert!(allow_request("GET", &path).is_ok(), "{path}");
        }
        for path in [
            format!("{base}/channels/{id}/messages?reply_to={id}&limit=100"),
            format!("{base}/runs/{id}/approvals?after={id}&limit=100"),
            format!("{base}/members?after={id}&limit=100"),
            format!("{base}/boards/{id}?before={id}&limit=200"),
            format!("{base}/chat/search?q=hello&channel_id={id}&before={id}&limit=100"),
            format!("{base}/notes/{id}/revisions"),
            format!("{base}/sessions/read-state?after={id}&limit=100"),
            format!("{base}/sessions/{id}/read"),
            format!("{base}/sessions/{id}/messages?tail=true&limit=100"),
            format!("{base}/sessions/{id}/messages?before=123&limit=100"),
            base.clone(),
            format!("/api/v2/projects?after={id}&limit=100"),
            format!("{base}/sessions?after={id}&limit=100"),
            format!("{base}/boards?after={id}&limit=100"),
            format!("{base}/sessions"),
            format!("{base}/boards"),
            format!("{base}/sessions/read-state"),
        ] {
            assert!(allow_request("GET", &path).is_ok(), "{path}");
        }
        for path in [
            format!("{base}/channels/{id}/messages?reply_to=123"),
            format!("{base}/runs/{id}/approvals?after=123"),
            format!("{base}/runs/{id}/approvals?limit=101"),
            format!("{base}/members?limit=101"),
            format!("{base}/boards/{id}?before=123"),
            format!("{base}/chat/search?q=hello&before=123"),
            format!("{base}/notes/{id}/revisions?token=secret"),
            format!("{base}/sessions/read-state?after=123"),
            format!("{base}/sessions/read-state?limit=101"),
            format!("{base}/sessions/{id}/messages?tail=arbitrary"),
            format!("{base}/sessions/{id}/messages?before=-1"),
            format!("{base}/sessions?project_id=invalid"),
            format!("{base}/boards?project_id=invalid"),
            format!("{base}/sessions/read-state?project_id=invalid"),
            format!("{base}/sessions?project_id={id}&project_id={id}"),
            format!("{base}/boards?project_id={id}&project_id={id}"),
            format!("{base}/sessions/read-state?project_id={id}&project_id={id}"),
            format!("{base}/projects/invalid"),
            format!("{base}/projects/{id}?project_id={id}"),
            format!("{base}/channels?project_id={id}"),
            format!("{base}/boards/{id}?project_id={id}"),
        ] {
            assert!(allow_request("GET", &path).is_err(), "{path}");
        }
        for path in [
            "/api/v1/sessions".to_owned(),
            format!("{base}/sessions?token=secret"),
            format!("{base}/sessions?limit=2&limit=3"),
            format!("{base}/sessions/{id}/messages?after={id}"),
            format!("{base}/sessions/../keys"),
            format!("{base}/sessions#x"),
            "https://evil.example".to_owned(),
        ] {
            assert!(allow_request("GET", &path).is_err(), "{path}");
        }
        assert!(allow_request("POST", &format!("{base}/sessions/{id}/release-workspace")).is_ok());
        assert!(allow_request("POST", &format!("{base}/sessions/{id}/read")).is_ok());
        assert!(allow_request("DELETE", &format!("{base}/runs/{id}")).is_err());
        for (method, path) in [
            ("POST", "/api/v2/projects".to_owned()),
            ("POST", format!("{base}/keys")),
            ("POST", format!("{base}/invitations")),
            ("PATCH", format!("{base}/members/{id}")),
            ("DELETE", format!("{base}/members/{id}")),
            ("GET", "/api/v2/projects?limit=0".to_owned()),
            ("GET", "/api/v2/projects?limit=2&limit=3".to_owned()),
            ("GET", "/api/v2/projects?token=secret".to_owned()),
        ] {
            assert!(allow_request(method, &path).is_err(), "{method} {path}");
        }
    }
}
