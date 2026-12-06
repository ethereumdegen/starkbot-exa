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
}
#[derive(Default)]
struct Inner {
    connection: Option<Arc<Connection>>,
    stream: Option<(String, CancellationToken)>,
    socket: Option<(CancellationToken, tokio::sync::mpsc::Sender<String>)>,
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
    stream_cursor: Option<String>,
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

fn is_limit(value: &str, max: u32) -> bool {
    value.parse::<u32>().is_ok_and(|v| (1..=max).contains(&v))
}
fn is_position(value: &str) -> bool {
    value.parse::<i64>().is_ok_and(|v| v >= 0)
}

/// Only enumerated v3 routes on the verified server are exposed. No shell,
/// filesystem, arbitrary URL, URL credentials or bearer query transport exists.
fn allow_request(method: &str, path: &str) -> Result<()> {
    let (route, query) = path.split_once('?').unwrap_or((path, ""));
    if route.contains(['%', '#', '\\'])
        || path.contains('#')
        || (!query.is_empty() && method != "GET")
    {
        bail!("Invalid native API path");
    }
    let parts: Vec<_> = route.split('/').collect();
    // Bot-scoped routes (`/api/v3/bots/{bot_id}/...`) carry `true`; instance routes `false`.
    let (bot, rest) = match parts.as_slice() {
        ["", "api", "v3", "bots", bot, rest @ ..] => {
            Uuid::parse_str(bot)?;
            (true, rest)
        }
        ["", "api", "v3", rest @ ..] => (false, rest),
        _ => bail!("Unsupported native API path"),
    };
    let allowed = match (bot, method, rest) {
        (false, "GET", ["me" | "bots"]) => true,
        (true, "GET", []) => true,
        (true, "GET" | "POST", ["sessions"]) => true,
        (true, "GET", ["sessions", "read-state"]) => true,
        (true, "GET" | "POST", ["sessions", id, "read"]) => is_uuid(id),
        (true, "GET" | "PATCH", ["sessions", id]) => is_uuid(id),
        (true, "GET", ["workspace" | "skills" | "evals"]) => true,
        (true, "GET", ["evals", id]) => is_uuid(id),
        // Unsticking a session: its unresolved remote operations, resolving one, and
        // releasing a shared-workspace checkout lease.
        (true, "GET", ["sessions", id, "unresolved"]) => is_uuid(id),
        (true, "POST", ["runs", id, "resolve"]) => is_uuid(id),
        (true, "POST", ["workspace", "release-lease"]) => true,
        (
            true,
            "GET",
            [
                "sessions",
                id,
                "messages" | "runs" | "diff" | "inputs" | "skills" | "checkouts" | "todo" | "plans",
            ],
        ) => is_uuid(id),
        (true, "PUT", ["sessions", id, "todo"]) => is_uuid(id),
        (true, "POST", ["sessions", id, "messages" | "release-workspace" | "inputs"]) => {
            is_uuid(id)
        }
        (true, "DELETE", ["sessions", id, "inputs", input]) => is_uuid(id) && is_uuid(input),
        (true, "GET", ["runs", id]) => is_uuid(id),
        (true, "GET", ["runs", id, "trace" | "approvals"]) => is_uuid(id),
        (true, "POST", ["runs", id, "steer" | "cancel" | "reconcile"]) => is_uuid(id),
        (true, "POST", ["approvals", id, "resolve"]) => is_uuid(id),
        (false, "GET" | "POST", ["integrations"]) => true,
        (false, "GET", ["channels" | "boards" | "members" | "keys" | "invitations"]) => true,
        (false, "GET", ["usage" | "settings" | "budget" | "policy" | "models"]) => true,
        (false, "PUT", ["budget" | "policy"]) => true,
        (false, "GET", ["channels" | "boards" | "notes", id]) => is_uuid(id),
        (false, "GET", ["channels", id, "messages"]) => is_uuid(id),
        (false, "GET", ["notes", id, "revisions"]) => is_uuid(id),
        (false, "GET", ["chat", "search"]) => true,
        (false, "POST", ["commands"]) => true,
        (false, "DELETE", ["integrations", id]) => is_uuid(id),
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
        let valid = match (bot, rest, key.as_ref()) {
            (false, ["chat", "search"], "q") => !value.trim().is_empty() && value.len() <= 500,
            (false, ["chat", "search"], "channel_id" | "before") => is_uuid(&value),
            (false, ["chat", "search"], "limit") => is_limit(&value, 100),
            (false, ["channels" | "boards"], "after") => is_uuid(&value),
            (false, ["channels" | "boards"], "limit") => is_limit(&value, 100),
            (false, ["boards", _], "before") => is_uuid(&value),
            (false, ["boards", _], "limit") => is_limit(&value, 200),
            (false, ["channels", _, "messages"], "before") => is_position(&value),
            (false, ["channels", _, "messages"], "reply_to") => is_uuid(&value),
            (false, ["channels", _, "messages"], "limit") => is_limit(&value, 100),
            (true, ["evals"], "limit") => is_limit(&value, 100),
            (true, ["sessions", _, "diff"], "repo") => !value.is_empty() && value.len() <= 201,
            (true, ["runs", _, "approvals"], "after") => is_uuid(&value),
            (true, ["runs", _, "approvals"], "limit") => is_limit(&value, 100),
            (true, ["runs", _, "approvals"], "status") => value == "pending",
            (true, ["sessions", "read-state"], "after") => is_uuid(&value),
            (true, ["sessions", "read-state"], "limit") => is_limit(&value, 100),
            (true, ["sessions"] | ["sessions", _, "runs"], "after") => is_uuid(&value),
            (true, ["sessions", _, "messages"] | ["runs", _, "trace"], "after") => {
                is_position(&value)
            }
            (true, ["sessions", _, "messages"], "before") => is_position(&value),
            (true, ["sessions", _, "messages"], "tail") => value == "true",
            (true, ["sessions"] | ["sessions", _, "runs" | "messages"] | ["runs", _, "trace"], "limit") => {
                is_limit(&value, 1000)
            }
            _ => false,
        };
        if !valid {
            bail!("Unsupported query parameter");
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
            format!("{}{path}", connection.base),
        )
        .bearer_auth(&connection.key)
        .timeout(Duration::from_secs(60));
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request.send().await.context("API request failed")?;
    let status = response.status();
    let header = |name: &str| {
        response
            .headers()
            .get(name)
            .map(|value| value.to_str().map(str::to_owned))
            .transpose()
    };
    let next_cursor = header("x-next-cursor")?;
    let prev_cursor = header("x-prev-cursor")?;
    let stream_cursor = header("x-stream-cursor")?;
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
        stream_cursor,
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
        let connection = Connection { http, base, key };
        let profile = request(&connection, "GET", "/api/v3/me", None).await?.data;
        let user = &profile["user"];
        if !user["id"].as_str().is_some_and(is_uuid)
            || !matches!(user["role"].as_str(), Some("admin" | "member" | "viewer"))
        {
            bail!("Invalid verified profile");
        }
        let connection = Arc::new(connection);
        let mut inner = state
            .inner
            .lock()
            .map_err(|_| anyhow::anyhow!("Native connection lock failed"))?;
        if let Some((_, cancel)) = inner.stream.take() {
            cancel.cancel();
        }
        if let Some((cancel, _)) = inner.socket.take() {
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
    if let Some((cancel, _)) = inner.socket.take() {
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
    bot_id: Uuid,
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
        let result =
            stream_events(&app, &connection, bot_id, run_id, after, &stream_id, &cancel).await;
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
    bot_id: Uuid,
    run_id: Uuid,
    mut cursor: i64,
    stream_id: &str,
    cancel: &CancellationToken,
) -> Result<()> {
    let request = connection
        .http
        .get(format!(
            "{}/api/v3/bots/{bot_id}/runs/{run_id}/events?after={cursor}",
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
) -> Result<(), String> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let connection = connection(&state)?;
    let cancel = CancellationToken::new();
    let (sender, mut receiver) = tokio::sync::mpsc::channel::<String>(64);
    {
        let mut inner = state
            .inner
            .lock()
            .map_err(|_| "Native connection lock failed".to_owned())?;
        if let Some((old, _)) = inner.socket.take() {
            old.cancel();
        }
        if let Some((_, old)) = inner.stream.take() {
            old.cancel();
        }
        inner.socket = Some((cancel.clone(), sender));
    }
    let result = async {
        let scheme = if connection.base.starts_with("https:") { "wss" } else { "ws" };
        let authority = connection.base.split_once("://").context("Invalid origin")?.1;
        let mut request = format!("{scheme}://{authority}/api/v3/realtime").into_client_request()?;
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
            let mut frame = json!({"type":"disconnected"});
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
    let (cancel, sender) = inner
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
    if let Some((cancel, _)) = inner.socket.take() {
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
                    if let Some((cancel, _)) = inner.socket.take() {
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
    fn bridge_restricts_origins_and_v3_routes() {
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
        let bot = format!("/api/v3/bots/{id}");
        let api = "/api/v3";
        for path in [
            "/api/v3/me".to_owned(),
            "/api/v3/bots".to_owned(),
            bot.clone(),
            format!("{bot}/runs/{id}/trace?after=2&limit=1000"),
            format!("{bot}/sessions/{id}/runs?after={id}"),
            format!("{bot}/runs/{id}/approvals?after={id}&limit=100"),
            format!("{bot}/sessions/read-state?after={id}&limit=100"),
            format!("{bot}/sessions/{id}/read"),
            format!("{bot}/sessions/{id}/messages?tail=true&limit=100"),
            format!("{bot}/sessions/{id}/messages?before=123&limit=100"),
            format!("{bot}/sessions?after={id}&limit=100"),
            format!("{bot}/sessions"),
            format!("{bot}/sessions/read-state"),
            format!("{api}/channels/{id}/messages?before=2"),
            format!("{bot}/workspace"),
            format!("{bot}/skills"),
            format!("{bot}/evals?limit=50"),
            format!("{bot}/evals/{id}"),
            format!("{bot}/sessions/{id}/skills"),
            format!("{bot}/sessions/{id}/todo"),
            format!("{bot}/sessions/{id}/diff?repo=web"),
            format!("{api}/invitations"),
            format!("{api}/channels/{id}/messages?reply_to={id}&limit=100"),
            format!("{api}/chat/search?q=hello%20world"),
            format!("{api}/chat/search?q=hello&channel_id={id}&before={id}&limit=100"),
            format!("{api}/members"),
            format!("{api}/keys"),
            format!("{api}/integrations"),
            format!("{api}/boards/{id}?before={id}&limit=200"),
            format!("{api}/boards?after={id}&limit=100"),
            format!("{api}/boards"),
            format!("{api}/channels?after={id}&limit=100"),
            format!("{api}/notes/{id}/revisions"),
            format!("{api}/usage"),
        ] {
            assert!(allow_request("GET", &path).is_ok(), "{path}");
        }
        for path in [
            "/api/v3/me?token=secret".to_owned(),
            format!("/api/v3/bots?after={id}&limit=100"),
            format!("/api/v3/bots/invalid/sessions"),
            format!("{bot}?limit=1"),
            format!("{bot}/channels"),
            format!("{bot}/members"),
            format!("{api}/sessions"),
            format!("{api}/runs/{id}"),
            format!("{api}/channels/{id}/messages?reply_to=123"),
            format!("{bot}/runs/{id}/approvals?after=123"),
            format!("{bot}/runs/{id}/approvals?limit=101"),
            format!("{api}/members?limit=100"),
            format!("{api}/keys?after={id}"),
            format!("{api}/integrations?limit=1"),
            format!("{api}/boards/{id}?before=123"),
            format!("{api}/chat/search?q=hello&before=123"),
            format!("{api}/notes/{id}/revisions?token=secret"),
            format!("{bot}/sessions/read-state?after=123"),
            format!("{bot}/sessions/read-state?limit=101"),
            format!("{bot}/sessions/{id}/messages?tail=arbitrary"),
            format!("{bot}/sessions/{id}/messages?before=-1"),
            format!("{bot}/sessions?bot_id={id}"),
            format!("{api}/channels?bot_id={id}"),
            format!("{api}/boards/{id}?bot_id={id}"),
            "/api/v1/sessions".to_owned(),
            format!("{bot}/sessions?token=secret"),
            format!("{bot}/sessions?limit=2&limit=3"),
            format!("{bot}/sessions/{id}/messages?after={id}"),
            format!("{bot}/sessions/../keys"),
            format!("{bot}/sessions/%2e%2e/keys"),
            format!("{bot}/sessions#x"),
            format!("{api}/realtime"),
            format!("{bot}/runs/{id}/events"),
            "https://evil.example".to_owned(),
        ] {
            assert!(allow_request("GET", &path).is_err(), "{path}");
        }
        for (method, path) in [
            ("POST", format!("{bot}/sessions/{id}/release-workspace")),
            ("POST", format!("{bot}/sessions/{id}/read")),
            ("POST", format!("{bot}/sessions/{id}/messages")),
            ("POST", format!("{bot}/runs/{id}/steer")),
            ("POST", format!("{bot}/approvals/{id}/resolve")),
            ("DELETE", format!("{bot}/sessions/{id}/inputs/{id}")),
            ("PATCH", format!("{bot}/sessions/{id}")),
            ("POST", format!("{api}/commands")),
            ("PUT", format!("{api}/policy")),
            ("DELETE", format!("{api}/integrations/{id}")),
        ] {
            assert!(allow_request(method, &path).is_ok(), "{method} {path}");
        }
        for (method, path) in [
            ("DELETE", format!("{bot}/runs/{id}")),
            ("POST", "/api/v3/bots".to_owned()),
            ("PATCH", bot.clone()),
            ("POST", format!("{api}/keys")),
            ("POST", format!("{api}/invitations")),
            ("PATCH", format!("{api}/members/{id}")),
            ("DELETE", format!("{api}/members/{id}")),
            ("POST", format!("{api}/commands?id={id}")),
            ("POST", format!("{api}/approvals/{id}/resolve")),
        ] {
            assert!(allow_request(method, &path).is_err(), "{method} {path}");
        }
    }

    /// Every API path template the web app builds (`{x}` = a path parameter), with
    /// the requests desktop must proxy for it: (method, concrete path incl. the queries
    /// the web sends). An empty list keeps the route out of desktop, for the reason given.
    const WEB_ROUTES: &[(&str, &[(&str, &str)], &str)] = &[
        ("/api/v3/me", &[("GET", "/api/v3/me")], ""),
        ("/api/v3/bots", &[("GET", "/api/v3/bots")], "creating bots stays in the browser"),
        ("/api/v3/bots/{x}", &[("GET", "/api/v3/bots/{x}")], "bot settings stay in the browser"),
        ("/api/v3/bots/{x}/{x}", &[("POST", "/api/v3/bots/{x}/sessions/{x}/messages"), ("POST", "/api/v3/bots/{x}/sessions/{x}/inputs"), ("POST", "/api/v3/bots/{x}/runs/{x}/steer")], ""),
        ("/api/v3/bots/{x}/approvals/{x}/resolve", &[("POST", "/api/v3/bots/{x}/approvals/{x}/resolve")], ""),
        ("/api/v3/bots/{x}/evals", &[("GET", "/api/v3/bots/{x}/evals?limit=100")], ""),
        ("/api/v3/bots/{x}/evals/{x}", &[("GET", "/api/v3/bots/{x}/evals/{x}")], ""),
        ("/api/v3/bots/{x}/runs/{x}/approvals", &[("GET", "/api/v3/bots/{x}/runs/{x}/approvals?limit=100"), ("GET", "/api/v3/bots/{x}/runs/{x}/approvals?limit=100&after={x}"), ("GET", "/api/v3/bots/{x}/runs/{x}/approvals?status=pending&limit=100")], ""),
        ("/api/v3/bots/{x}/runs/{x}/cancel", &[("POST", "/api/v3/bots/{x}/runs/{x}/cancel")], ""),
        ("/api/v3/bots/{x}/runs/{x}/reconcile", &[("POST", "/api/v3/bots/{x}/runs/{x}/reconcile")], ""),
        ("/api/v3/bots/{x}/runs/{x}/resolve", &[("POST", "/api/v3/bots/{x}/runs/{x}/resolve")], ""),
        ("/api/v3/bots/{x}/runs/{x}/trace", &[("GET", "/api/v3/bots/{x}/runs/{x}/trace?limit=100"), ("GET", "/api/v3/bots/{x}/runs/{x}/trace?limit=1000&after=7")], ""),
        ("/api/v3/bots/{x}/secrets/grant", &[], "secret grants stay in the browser"),
        ("/api/v3/bots/{x}/sessions", &[("GET", "/api/v3/bots/{x}/sessions?limit=100"), ("GET", "/api/v3/bots/{x}/sessions?limit=100&after={x}"), ("POST", "/api/v3/bots/{x}/sessions")], ""),
        ("/api/v3/bots/{x}/sessions/read-state", &[("GET", "/api/v3/bots/{x}/sessions/read-state?limit=100"), ("GET", "/api/v3/bots/{x}/sessions/read-state?limit=100&after={x}")], ""),
        ("/api/v3/bots/{x}/sessions/{x}", &[("GET", "/api/v3/bots/{x}/sessions/{x}"), ("PATCH", "/api/v3/bots/{x}/sessions/{x}")], ""),
        ("/api/v3/bots/{x}/sessions/{x}/checkouts", &[("GET", "/api/v3/bots/{x}/sessions/{x}/checkouts")], ""),
        ("/api/v3/bots/{x}/sessions/{x}/diff", &[("GET", "/api/v3/bots/{x}/sessions/{x}/diff")], ""),
        ("/api/v3/bots/{x}/sessions/{x}/inputs", &[("GET", "/api/v3/bots/{x}/sessions/{x}/inputs"), ("POST", "/api/v3/bots/{x}/sessions/{x}/inputs")], ""),
        ("/api/v3/bots/{x}/sessions/{x}/inputs/{x}", &[("DELETE", "/api/v3/bots/{x}/sessions/{x}/inputs/{x}")], ""),
        ("/api/v3/bots/{x}/sessions/{x}/messages", &[("GET", "/api/v3/bots/{x}/sessions/{x}/messages?tail=true&limit=100"), ("GET", "/api/v3/bots/{x}/sessions/{x}/messages?tail=true&limit=100&before=7"), ("POST", "/api/v3/bots/{x}/sessions/{x}/messages")], ""),
        ("/api/v3/bots/{x}/sessions/{x}/plans", &[("GET", "/api/v3/bots/{x}/sessions/{x}/plans")], ""),
        ("/api/v3/bots/{x}/sessions/{x}/read", &[("GET", "/api/v3/bots/{x}/sessions/{x}/read"), ("POST", "/api/v3/bots/{x}/sessions/{x}/read")], ""),
        ("/api/v3/bots/{x}/sessions/{x}/runs", &[("GET", "/api/v3/bots/{x}/sessions/{x}/runs?limit=100"), ("GET", "/api/v3/bots/{x}/sessions/{x}/runs?limit=100&after={x}")], ""),
        ("/api/v3/bots/{x}/sessions/{x}/skills", &[("GET", "/api/v3/bots/{x}/sessions/{x}/skills")], ""),
        ("/api/v3/bots/{x}/sessions/{x}/todo", &[("GET", "/api/v3/bots/{x}/sessions/{x}/todo"), ("PUT", "/api/v3/bots/{x}/sessions/{x}/todo")], ""),
        ("/api/v3/bots/{x}/sessions/{x}/unresolved", &[("GET", "/api/v3/bots/{x}/sessions/{x}/unresolved")], ""),
        ("/api/v3/bots/{x}/skills", &[("GET", "/api/v3/bots/{x}/skills")], ""),
        ("/api/v3/bots/{x}/skills/{x}", &[], "skill toggles stay in the browser"),
        ("/api/v3/bots/{x}/workspace", &[("GET", "/api/v3/bots/{x}/workspace")], ""),
        ("/api/v3/bots/{x}/workspace/release-lease", &[("POST", "/api/v3/bots/{x}/workspace/release-lease")], ""),
        ("/api/v3/boards", &[("GET", "/api/v3/boards?limit=100"), ("GET", "/api/v3/boards?limit=100&after={x}")], ""),
        ("/api/v3/boards/{x}", &[("GET", "/api/v3/boards/{x}"), ("GET", "/api/v3/boards/{x}?before={x}")], ""),
        ("/api/v3/notes/{x}", &[("GET", "/api/v3/notes/{x}")], ""),
        ("/api/v3/channels", &[("GET", "/api/v3/channels?limit=100"), ("GET", "/api/v3/channels?limit=100&after={x}")], ""),
        ("/api/v3/channels/{x}", &[("GET", "/api/v3/channels/{x}")], ""),
        ("/api/v3/channels/{x}/messages", &[("GET", "/api/v3/channels/{x}/messages?before=7")], ""),
        ("/api/v3/chat/search", &[("GET", "/api/v3/chat/search?q=term&before={x}&limit=50")], ""),
        ("/api/v3/commands", &[("POST", "/api/v3/commands")], ""),
        ("/api/v3/integrations", &[("GET", "/api/v3/integrations"), ("POST", "/api/v3/integrations")], ""),
        ("/api/v3/integrations/{x}", &[("DELETE", "/api/v3/integrations/{x}")], ""),
        ("/api/v3/integrations/chatgpt/start", &[], "connecting the ChatGPT plan stays in the browser"),
        ("/api/v3/integrations/chatgpt/complete", &[], "connecting the ChatGPT plan stays in the browser"),
        ("/api/v3/budget", &[("GET", "/api/v3/budget"), ("PUT", "/api/v3/budget")], ""),
        ("/api/v3/policy", &[("GET", "/api/v3/policy"), ("PUT", "/api/v3/policy")], ""),
        ("/api/v3/settings", &[("GET", "/api/v3/settings")], ""),
        ("/api/v3/usage", &[("GET", "/api/v3/usage")], ""),
        ("/api/v3/models", &[("GET", "/api/v3/models")], ""),
        ("/api/v3/members", &[("GET", "/api/v3/members")], ""),
        ("/api/v3/members/{x}", &[], "role changes stay in the browser"),
        ("/api/v3/invitations", &[("GET", "/api/v3/invitations")], "inviting stays in the browser"),
        ("/api/v3/invitations/{x}", &[], "invitations stay in the browser"),
        ("/api/v3/keys", &[("GET", "/api/v3/keys")], "issuing keys stays in the browser"),
        ("/api/v3/keys/{x}", &[], "revoking keys stays in the browser"),
        ("/api/v3/secrets", &[], "secrets stay in the browser"),
        ("/api/v3/secrets/{x}", &[], "secrets stay in the browser"),
        ("/api/v3/skills", &[], "account skills stay in the browser"),
        ("/api/v3/skills/{x}", &[], "account skills stay in the browser"),
        ("/api/v3/admin/backup", &[], "backups stay in the browser"),
        ("/api/v3/device/approve", &[], "an API key cannot approve devices"),
        ("/api/v3/realtime", &[], "proxied by starkbot_realtime_connect, not starkbot_api"),
        ("/api/v3/auth/{x}", &[], "browser sign-in"),
        ("/api/v3/auth/code/verify", &[], "browser sign-in"),
        ("/api/v3/auth/csrf", &[], "browser sign-in"),
        ("/api/v3/auth/magic-link/preview", &[], "browser sign-in"),
        ("/api/v3/auth/magic-link/verify", &[], "browser sign-in"),
        ("/api/v3/auth/sessions", &[], "browser sessions"),
        ("/api/v3/auth/sessions/{x}", &[], "browser sessions"),
        ("/api/v3/auth/sessions/revoke-all", &[], "browser sessions"),
        ("/api/v3/auth/sign-out", &[], "browser sign-in"),
    ];

    /// The path (before any query) of each API string literal in `web/src`: template
    /// literals and quoted strings starting with `${base}`, `${API}`, a skills path
    /// helper or `/api/v3`, with every interpolation or `{name}` reduced to `{x}`.
    fn web_api_templates() -> std::collections::BTreeMap<String, String> {
        fn scan(directory: &std::path::Path, found: &mut std::collections::BTreeMap<String, String>) {
            for entry in std::fs::read_dir(directory).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    scan(&path, found);
                    continue;
                }
                if !matches!(path.extension().and_then(|e| e.to_str()), Some("ts" | "tsx")) {
                    continue;
                }
                let text = std::fs::read_to_string(&path).unwrap();
                for (index, quote) in text.char_indices().filter(|(_, c)| matches!(c, '`' | '\'' | '"')) {
                    if let Some(template) = template_at(&text[index + 1..], quote) {
                        found.entry(template).or_insert_with(|| path.display().to_string());
                    }
                }
            }
        }
        let mut found = std::collections::BTreeMap::new();
        scan(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../web/src"), &mut found);
        found
    }
    fn template_at(text: &str, quote: char) -> Option<String> {
        let mut out = String::new();
        let mut chars = text.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                c if c == quote || c == '?' || c.is_whitespace() => break,
                '$' | '{' => {
                    if c == '$' && chars.next() != Some('{') {
                        return None;
                    }
                    let (mut depth, mut expression) = (1, String::new());
                    for c in chars.by_ref() {
                        depth += match c {
                            '{' => 1,
                            '}' => -1,
                            _ => 0,
                        };
                        if depth == 0 {
                            break;
                        }
                        expression.push(c);
                    }
                    out.push_str(match expression.as_str() {
                        _ if !out.is_empty() => "{x}",
                        "base" => "/api/v3/bots/{x}",
                        "API" => "/api/v3",
                        "accountSkillsPath" => "/api/v3/skills",
                        e if e.starts_with("botSkillsPath(") => "/api/v3/bots/{x}/skills",
                        _ => return None,
                    });
                }
                c => out.push(c),
            }
        }
        let out = out.trim_end_matches('/');
        (out.starts_with("/api/v3/")).then(|| out.to_owned())
    }

    /// The web app and desktop share one UI: every API route the web calls is either
    /// proxied natively or deliberately kept in the browser. A new web call fails here
    /// until it is classified, so the allow-list cannot silently drift behind the UI.
    #[test]
    fn every_web_api_route_is_classified_and_native_ones_are_allowed() {
        let id = Uuid::new_v4().to_string();
        let known: std::collections::HashSet<&str> = WEB_ROUTES.iter().map(|(t, ..)| *t).collect();
        let used = web_api_templates();
        let unclassified: Vec<String> = used
            .iter()
            .filter(|(template, _)| !known.contains(template.as_str()))
            .map(|(template, file)| format!("{template} ({file})"))
            .collect();
        assert!(unclassified.is_empty(), "classify these web API routes in WEB_ROUTES: {unclassified:#?}");
        for (template, native, reason) in WEB_ROUTES {
            assert!(used.contains_key(*template), "{template} is no longer called by web/src; remove it");
            assert!(!native.is_empty() || !reason.is_empty(), "{template}: give a reason it is browser-only");
            for (method, path) in *native {
                let path = path.replace("{x}", &id);
                if let Err(error) = allow_request(method, &path) {
                    panic!("desktop refuses {method} {path}, which the web calls: {error}");
                }
            }
        }
    }
}
