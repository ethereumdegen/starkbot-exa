//! PostgreSQL owns replay and command outcomes. Redis carries disposable wake hints and
//! connection-scoped TTL presence only; losing Redis never acknowledges an unwritten command.
use crate::{
    AppState,
    auth::{ApiError, ApiResult, Principal},
    collaboration::{self, Command},
};
use axum::{
    Router,
    extract::{
        State, WebSocketUpgrade,
        ws::{CloseFrame, Message, WebSocket},
    },
    http::{HeaderMap, StatusCode, header},
    response::Response,
    routing::get,
};
use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use redis::aio::ConnectionManager;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::{Postgres, Row, Transaction};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore, broadcast};
use uuid::Uuid;

const HINT_CHANNEL: &str = "starkbot:realtime:project:v3";
const MAX_INBOUND: usize = 65_536;
const MAX_EVENT: usize = 262_144;
const MAX_BATCH_BYTES: i64 = 524_288;
const MAX_SUBSCRIPTIONS: usize = 16;
const MAX_CONNECTIONS: usize = 512;
const REPLAY_BATCH: i64 = 16;
const REDIS_TIMEOUT: Duration = Duration::from_secs(1);
const DB_TIMEOUT: Duration = Duration::from_secs(5);
const SEND_TIMEOUT: Duration = Duration::from_secs(3);
const PRESENCE_TTL: u64 = 45;

pub struct Hub {
    client: Option<redis::Client>,
    manager: Mutex<Option<ConnectionManager>>,
    hints: broadcast::Sender<Hint>,
    sockets: Arc<Semaphore>,
    available: AtomicBool,
    started: AtomicBool,
}
impl Hub {
    pub fn new(redis_url: Option<String>) -> Self {
        let client = redis_url.and_then(|url| match redis::Client::open(url) {
            Ok(client) => Some(client),
            Err(_) => {
                tracing::warn!("Redis URL is invalid; realtime will reconcile PostgreSQL");
                None
            }
        });
        let (hints, _) = broadcast::channel(256);
        Self {
            client,
            manager: Mutex::new(None),
            hints,
            sockets: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
            available: AtomicBool::new(false),
            started: AtomicBool::new(false),
        }
    }
    pub fn presence_available(&self) -> bool {
        self.available.load(Ordering::Relaxed)
    }
    async fn connection(&self) -> Option<ConnectionManager> {
        self.manager.lock().await.clone()
    }
    async fn disconnected(&self) {
        self.available.store(false, Ordering::Relaxed);
        *self.manager.lock().await = None;
    }
    async fn connect(&self) {
        if self.connection().await.is_some() {
            return;
        }
        let Some(client) = &self.client else {
            return;
        };
        if let Ok(Ok(connection)) =
            tokio::time::timeout(REDIS_TIMEOUT, client.get_connection_manager()).await
        {
            *self.manager.lock().await = Some(connection);
            self.available.store(true, Ordering::Relaxed);
        }
    }
    async fn publish(&self, hint: &Hint) -> bool {
        let Some(mut connection) = self.connection().await else {
            return false;
        };
        let Ok(payload) = serde_json::to_string(hint) else {
            return false;
        };
        let result = tokio::time::timeout(
            REDIS_TIMEOUT,
            redis::cmd("PUBLISH")
                .arg(HINT_CHANNEL)
                .arg(payload)
                .query_async::<i64>(&mut connection),
        )
        .await;
        if matches!(result, Ok(Ok(_))) {
            true
        } else {
            self.disconnected().await;
            false
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Hint {
    Head {
        project_id: Uuid,
        stream: String,
        resource_id: Uuid,
        position: String,
    },
    Ephemeral {
        project_id: Uuid,
        stream: String,
        resource_id: Uuid,
        user_id: Uuid,
        connection_id: Uuid,
        kind: String,
        data: Value,
        expires_at: DateTime<Utc>,
    },
}

/// Start exactly one shared Redis publisher/subscriber pair for this AppState.
pub fn start(state: AppState) {
    if state.realtime.started.swap(true, Ordering::AcqRel) {
        return;
    }
    tokio::spawn(publisher(state.clone()));
    tokio::spawn(redis_subscriber(state));
}

async fn publisher(state: AppState) {
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_prune = Instant::now();
    let mut last_redis_check = Instant::now() - Duration::from_secs(2);
    loop {
        tokio::select! { _ = state.shutdown.cancelled() => break, _ = tick.tick() => {} }
        state.realtime.connect().await;
        if last_redis_check.elapsed() >= Duration::from_secs(2) {
            if let Some(mut connection) = state.realtime.connection().await {
                match tokio::time::timeout(
                    REDIS_TIMEOUT,
                    redis::cmd("PING").query_async::<String>(&mut connection),
                )
                .await
                {
                    Ok(Ok(_)) => state.realtime.available.store(true, Ordering::Relaxed),
                    _ => state.realtime.disconnected().await,
                }
            }
            last_redis_check = Instant::now();
        }
        let Ok(pool) = state.pool() else {
            continue;
        };
        let rows = match tokio::time::timeout(
            DB_TIMEOUT,
            sqlx::query("SELECT * FROM realtime_outbox_batch(128)").fetch_all(pool),
        )
        .await
        {
            Ok(Ok(rows)) => rows,
            _ => continue,
        };
        let mut ids = Vec::with_capacity(rows.len());
        let mut pipeline = redis::pipe();
        for row in rows {
            let decoded = (
                row.try_get::<Uuid, _>("event_id"),
                row.try_get::<Uuid, _>("project_id"),
                row.try_get::<String, _>("stream"),
                row.try_get::<Uuid, _>("resource_id"),
                row.try_get::<i64, _>("position"),
            );
            let (Ok(event_id), Ok(project_id), Ok(stream), Ok(resource_id), Ok(position)) = decoded
            else {
                continue;
            };
            let hint = Hint::Head {
                project_id,
                stream,
                resource_id,
                position: position.to_string(),
            };
            // This is only a wakeup for a subsequent authorized PG read, not durable truth.
            let _ = state.realtime.hints.send(hint.clone());
            if let Ok(encoded) = serde_json::to_string(&hint) {
                pipeline
                    .cmd("PUBLISH")
                    .arg(HINT_CHANNEL)
                    .arg(encoded)
                    .ignore();
                ids.push(event_id);
            }
        }
        if !ids.is_empty() {
            if let Some(mut connection) = state.realtime.connection().await {
                match tokio::time::timeout(
                    REDIS_TIMEOUT,
                    pipeline.query_async::<()>(&mut connection),
                )
                .await
                {
                    Ok(Ok(())) => {
                        state.realtime.available.store(true, Ordering::Relaxed);
                        let _ = tokio::time::timeout(
                            DB_TIMEOUT,
                            sqlx::query("SELECT realtime_outbox_delivered($1)")
                                .bind(&ids)
                                .execute(pool),
                        )
                        .await;
                    }
                    _ => state.realtime.disconnected().await,
                }
            }
        }
        if last_prune.elapsed() >= Duration::from_secs(60) {
            let _ = tokio::time::timeout(
                DB_TIMEOUT,
                sqlx::query("SELECT realtime_prune(16)").execute(pool),
            )
            .await;
            // Unauthenticated login/device starts insert a row each attempt; expired ones
            // are authorization waste, so bounded batches keep them from growing forever.
            let _ = tokio::time::timeout(
                DB_TIMEOUT,
                sqlx::query("DELETE FROM oauth_attempts WHERE state_hash IN(SELECT state_hash FROM oauth_attempts WHERE expires_at<clock_timestamp()-interval '1 hour' ORDER BY expires_at,state_hash LIMIT 1000)").execute(pool),
            )
            .await;
            let _ = tokio::time::timeout(
                DB_TIMEOUT,
                sqlx::query("DELETE FROM device_authorizations WHERE id IN(SELECT id FROM device_authorizations WHERE expires_at<clock_timestamp()-interval '1 day' ORDER BY expires_at,id LIMIT 1000)").execute(pool),
            )
            .await;
            last_prune = Instant::now();
        }
    }
}

async fn redis_subscriber(state: AppState) {
    let Some(client) = state.realtime.client.clone() else {
        return;
    };
    loop {
        if state.shutdown.is_cancelled() {
            break;
        }
        let connection = tokio::time::timeout(REDIS_TIMEOUT, client.get_async_pubsub()).await;
        if let Ok(Ok(mut pubsub)) = connection {
            if matches!(
                tokio::time::timeout(REDIS_TIMEOUT, pubsub.subscribe(HINT_CHANNEL)).await,
                Ok(Ok(()))
            ) {
                let mut messages = pubsub.on_message();
                loop {
                    // Rotate even a silent/half-open Pub/Sub connection. A lost
                    // hint during reconnection is repaired by the PG head poll.
                    let message = tokio::select! { _ = state.shutdown.cancelled() => return, message = tokio::time::timeout(Duration::from_secs(60),messages.next()) => message };
                    let Ok(Some(message)) = message else {
                        break;
                    };
                    let Ok(payload) = message.get_payload::<String>() else {
                        continue;
                    };
                    if payload.len() > 8192 {
                        continue;
                    }
                    if let Ok(hint) = serde_json::from_str::<Hint>(&payload) {
                        let _ = state.realtime.hints.send(hint);
                    }
                }
            }
        }
        // Reconciliation is independent of this loop, including a final lost notification.
        tokio::select! { _ = state.shutdown.cancelled() => break, _ = tokio::time::sleep(Duration::from_secs(1)) => {} }
    }
}

fn valid_stream(stream: &str, project_id: Uuid, resource_id: Uuid) -> bool {
    matches!(stream, "project" | "channel" | "board" | "session")
        && (stream != "project" || project_id == resource_id)
}

/// Call inside the domain transaction. The head row lock is held through COMMIT, so
/// positions establish resource commit order (unlike a global sequence).
/// Multi-resource writers must acquire heads in (stream,resource_id) order.
pub async fn emit(
    tx: &mut Transaction<'_, Postgres>,
    project_id: Uuid,
    stream: &str,
    resource_id: Uuid,
    kind: &str,
    data: Value,
) -> anyhow::Result<Value> {
    anyhow::ensure!(
        valid_stream(stream, project_id, resource_id),
        "invalid realtime resource stream"
    );
    anyhow::ensure!(
        !kind.is_empty() && kind.len() <= 120,
        "invalid realtime event kind"
    );
    let id = Uuid::new_v4();
    let created_at = Utc::now();
    // Reserve space for the envelope before any durable mutation in this helper.
    anyhow::ensure!(
        serde_json::to_vec(&data)?.len() <= MAX_EVENT - 1024,
        "realtime event payload exceeds frame limit"
    );
    sqlx::query("INSERT INTO realtime_heads(project_id,stream,resource_id) VALUES($1,$2,$3) ON CONFLICT DO NOTHING")
        .bind(project_id).bind(stream).bind(resource_id).execute(&mut **tx).await?;
    let position: i64 = sqlx::query_scalar("UPDATE realtime_heads SET position=position+1 WHERE project_id=$1 AND stream=$2 AND resource_id=$3 AND position<9223372036854775806 RETURNING position")
        .bind(project_id).bind(stream).bind(resource_id).fetch_one(&mut **tx).await?;
    sqlx::query("INSERT INTO realtime_events(id,project_id,stream,resource_id,position,kind,data,created_at) VALUES($1,$2,$3,$4,$5,$6,$7,$8)")
        .bind(id).bind(project_id).bind(stream).bind(resource_id).bind(position).bind(kind).bind(&data).bind(created_at).execute(&mut **tx).await?;
    sqlx::query("INSERT INTO realtime_outbox(event_id,project_id,stream,resource_id,position) VALUES($1,$2,$3,$4,$5)")
        .bind(id).bind(project_id).bind(stream).bind(resource_id).bind(position).execute(&mut **tx).await?;
    Ok(
        json!({"id":id,"project_id":project_id,"stream":stream,"resource_id":resource_id,"position":position.to_string(),"kind":kind,"data":data,"created_at":created_at}),
    )
}

/// Read a watermark in the same REPEATABLE READ transaction as a domain snapshot.
pub async fn head(
    tx: &mut Transaction<'_, Postgres>,
    project_id: Uuid,
    stream: &str,
    resource_id: Uuid,
) -> anyhow::Result<i64> {
    anyhow::ensure!(
        valid_stream(stream, project_id, resource_id),
        "invalid realtime resource stream"
    );
    Ok(sqlx::query_scalar(
        "SELECT position FROM realtime_heads WHERE project_id=$1 AND stream=$2 AND resource_id=$3",
    )
    .bind(project_id)
    .bind(stream)
    .bind(resource_id)
    .fetch_optional(&mut **tx)
    .await?
    .unwrap_or(0))
}

#[derive(Debug)]
pub struct Replay {
    pub head: i64,
    pub replay_floor: i64,
    pub events: Vec<Value>,
    pub resync_required: bool,
}
/// Caller establishes tenant/actor context and authorizes the resource first. Reads
/// are bounded by count AND encoded payload bytes. Decimal cursors are never floats.
pub async fn read_events(
    tx: &mut Transaction<'_, Postgres>,
    project_id: Uuid,
    stream: &str,
    resource_id: Uuid,
    after: i64,
    limit: i64,
) -> anyhow::Result<Replay> {
    anyhow::ensure!(
        valid_stream(stream, project_id, resource_id),
        "invalid realtime resource stream"
    );
    let row = sqlx::query("SELECT position,replay_floor FROM realtime_heads WHERE project_id=$1 AND stream=$2 AND resource_id=$3")
        .bind(project_id).bind(stream).bind(resource_id).fetch_optional(&mut **tx).await?;
    let (position, floor) = match row {
        Some(row) => (
            row.try_get::<i64, _>("position")?,
            row.try_get::<i64, _>("replay_floor")?,
        ),
        None => (0, 1),
    };
    if after < floor - 1 || after > position || after < 0 {
        return Ok(Replay {
            head: position,
            replay_floor: floor,
            events: vec![],
            resync_required: true,
        });
    }
    let rows = sqlx::query("WITH candidates AS (SELECT * FROM realtime_events WHERE project_id=$1 AND stream=$2 AND resource_id=$3 AND position>$4 AND position<=$5 ORDER BY position LIMIT $6), bounded AS (SELECT *,sum(octet_length(data::text)+1024) OVER (ORDER BY position) AS bytes,row_number() OVER (ORDER BY position) AS ordinal FROM candidates) SELECT id,project_id,stream,resource_id,position,kind,data,created_at FROM bounded WHERE bytes<=$7 OR ordinal=1 ORDER BY position")
        .bind(project_id).bind(stream).bind(resource_id).bind(after).bind(position).bind(limit.clamp(1, REPLAY_BATCH)).bind(MAX_BATCH_BYTES).fetch_all(&mut **tx).await?;
    let mut events = Vec::with_capacity(rows.len());
    let mut expected = after + 1;
    for row in rows {
        let event_position: i64 = row.try_get("position")?;
        if event_position != expected {
            return Ok(Replay {
                head: position,
                replay_floor: floor,
                events: vec![],
                resync_required: true,
            });
        }
        expected += 1;
        events.push(json!({"id":row.try_get::<Uuid,_>("id")?,"project_id":project_id,"stream":stream,"resource_id":resource_id,"position":event_position.to_string(),"kind":row.try_get::<String,_>("kind")?,"data":row.try_get::<Value,_>("data")?,"created_at":row.try_get::<DateTime<Utc>,_>("created_at")?}));
    }
    let missing = events.is_empty() && after < position;
    Ok(Replay {
        head: position,
        replay_floor: floor,
        events,
        resync_required: missing,
    })
}

pub fn router() -> Router<AppState> {
    Router::new().route("/api/v2/projects/{project_id}/realtime", get(upgrade))
}
async fn upgrade(
    State(state): State<AppState>,
    principal: Principal,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> ApiResult<Response> {
    // Browsers must prove the exact configured origin. Native clients send a bearer
    // header and no Origin; a supplied Origin must still match (no null/file origins).
    let supplied_origin = headers
        .get(header::ORIGIN)
        .map(|value| value.to_str().unwrap_or(""));
    if principal.credential_kind == "session" || supplied_origin.is_some() {
        let public_url = reqwest::Url::parse(&state.config.public_url)
            .map_err(|_| ApiError::unavailable("PUBLIC_URL is invalid"))?;
        let expected = public_url.origin().ascii_serialization();
        if supplied_origin != Some(expected.as_str())
            || !matches!(public_url.scheme(), "https" | "http")
        {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "invalid_origin",
                "WebSocket Origin must match PUBLIC_URL",
            ));
        }
    }
    let principal = current_authority(&state, &principal).await?;
    let permit = state
        .realtime
        .sockets
        .clone()
        .try_acquire_owned()
        .map_err(|_| {
            ApiError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "realtime_capacity",
                "realtime capacity reached; retry with backoff",
            )
        })?;
    Ok(ws
        .max_message_size(MAX_INBOUND)
        .max_frame_size(MAX_INBOUND)
        .write_buffer_size(16_384)
        .max_write_buffer_size(MAX_EVENT * 2)
        .on_upgrade(move |socket| connection(state, principal, socket, permit)))
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ClientFrame {
    Subscribe {
        stream: String,
        resource_id: Uuid,
        after: String,
    },
    Unsubscribe {
        stream: String,
        resource_id: Uuid,
    },
    Command {
        id: Uuid,
        operation: String,
        resource_id: Uuid,
        payload: Value,
    },
    Presence {
        stream: String,
        resource_id: Uuid,
        #[serde(default)]
        data: Value,
    },
    Typing {
        stream: String,
        resource_id: Uuid,
        #[serde(default)]
        data: Value,
    },
    Drag {
        stream: String,
        resource_id: Uuid,
        #[serde(default)]
        data: Value,
    },
}
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct StreamKey {
    stream: String,
    resource_id: Uuid,
}
struct Subscription {
    position: i64,
    dirty: bool,
}
struct PendingEphemeral {
    key: StreamKey,
    kind: &'static str,
    data: Value,
}

async fn send(socket: &mut WebSocket, frame: Value) -> Result<(), ()> {
    let text = serde_json::to_string(&frame).map_err(|_| ())?;
    if text.len() > MAX_EVENT + 2048 {
        return Err(());
    }
    tokio::time::timeout(SEND_TIMEOUT, socket.send(Message::Text(text.into())))
        .await
        .map_err(|_| ())?
        .map_err(|_| ())
}
async fn send_error(socket: &mut WebSocket, id: Option<Uuid>, error: &ApiError) -> Result<(), ()> {
    let mut frame = json!({"type":"error","error":error.body()["error"]});
    if let Some(id) = id {
        frame["id"] = json!(id);
    }
    send(socket, frame).await
}
async fn close(socket: &mut WebSocket, code: u16, reason: &'static str) {
    let _ = tokio::time::timeout(
        Duration::from_millis(500),
        socket.send(Message::Close(Some(CloseFrame {
            code,
            reason: reason.into(),
        }))),
    )
    .await;
}
fn parse_cursor(value: &str) -> ApiResult<i64> {
    if value.is_empty()
        || value.len() > 19
        || !value.bytes().all(|byte| byte.is_ascii_digit())
        || (value.len() > 1 && value.starts_with('0'))
    {
        return Err(ApiError::bad(
            "after must be a nonnegative canonical decimal-string cursor",
        ));
    }
    value
        .parse::<i64>()
        .map_err(|_| ApiError::bad("after cursor exceeds signed 64-bit range"))
}

async fn connection(
    state: AppState,
    mut principal: Principal,
    mut socket: WebSocket,
    _permit: OwnedSemaphorePermit,
) {
    let connection_id = Uuid::new_v4();
    let mut hints = state.realtime.hints.subscribe();
    let mut subscriptions: HashMap<StreamKey, Subscription> = HashMap::new();
    // At most one coalesced update per stream/kind; durable commands are processed
    // serially, never spawned into an unbounded pending-command queue.
    let mut ephemeral: HashMap<(StreamKey, &'static str), PendingEphemeral> = HashMap::new();
    let mut poll = tokio::time::interval(Duration::from_millis(250));
    poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_reconcile = Instant::now();
    let mut last_presence = Instant::now() - Duration::from_secs(10);
    let mut last_ping = Instant::now();
    let mut last_received = Instant::now();
    let mut rate_epoch = Instant::now();
    let mut rate_count = 0_u32;
    let mut announced_available = state.realtime.presence_available();
    if send(&mut socket, json!({"type":"hello","project_id":principal.project_id,"user_id":principal.user_id,"version":2,"presence_available":announced_available,"replay_retention_seconds":604800})).await.is_err() { return; }
    'connected: loop {
        tokio::select! {
            _ = state.shutdown.cancelled() => { close(&mut socket, 1012, "server restarting; reconnect and replay").await; break; }
            incoming = socket.recv() => {
                let Some(Ok(message)) = incoming else { break; };
                last_received = Instant::now();
                if rate_epoch.elapsed() >= Duration::from_secs(1) { rate_epoch=Instant::now(); rate_count=0; }
                rate_count += 1;
                if rate_count > 80 { close(&mut socket, 1008, "frame rate exceeded; reconnect with backoff").await; break; }
                let text = match message {
                    Message::Text(text) => text,
                    Message::Ping(data) => {
                        if !matches!(tokio::time::timeout(SEND_TIMEOUT, socket.send(Message::Pong(data))).await, Ok(Ok(()))) { break; }
                        continue;
                    }
                    Message::Pong(_) => continue,
                    Message::Close(_) => break,
                    Message::Binary(_) => { close(&mut socket, 1003, "JSON text frames required").await; break; }
                };
                let frame = match serde_json::from_str::<ClientFrame>(&text) {
                    Ok(frame) => frame,
                    Err(_) => { if send_error(&mut socket, None, &ApiError::bad("invalid realtime frame")).await.is_err() { break; } continue; }
                };
                match frame {
                    ClientFrame::Subscribe { stream, resource_id, after } => {
                        let result = async {
                            if !valid_stream(&stream, principal.project_id, resource_id) { return Err(ApiError::bad("invalid resource stream")); }
                            let after = parse_cursor(&after)?;
                            let key = StreamKey { stream, resource_id };
                            if !subscriptions.contains_key(&key) && subscriptions.len() >= MAX_SUBSCRIPTIONS { return Err(ApiError::bad("maximum 16 subscriptions per connection")); }
                            principal = authorize_current(&state,&principal,&key).await?;
                            subscriptions.insert(key.clone(), Subscription { position: after, dirty: true });
                            Ok::<_,ApiError>((key,after))
                        }.await;
                        match result {
                            Ok((key,after)) => {
                                if send(&mut socket,json!({"type":"subscribed","stream":key.stream,"resource_id":key.resource_id,"position":after.to_string()})).await.is_err() { break; }
                                last_presence=Instant::now()-Duration::from_secs(10);
                            }
                            Err(error) => { if send_error(&mut socket,None,&error).await.is_err() { break; } }
                        }
                    }
                    ClientFrame::Unsubscribe { stream, resource_id } => {
                        let key=StreamKey{stream,resource_id};
                        subscriptions.remove(&key);
                        ephemeral.retain(|(candidate,_),_| candidate != &key);
                        remove_presence(&state, principal.project_id, principal.user_id, connection_id, &[key]).await;
                    }
                    ClientFrame::Command { id, operation, resource_id, payload } => {
                        let result = tokio::time::timeout(DB_TIMEOUT, async {
                            principal = principal.refresh(&state).await?;
                            collaboration::execute(&state,&principal,Command{id,operation,resource_id,payload}).await
                        }).await.unwrap_or_else(|_| Err(ApiError::new(StatusCode::SERVICE_UNAVAILABLE,"command_outcome_unknown","command timed out; retry the identical command ID to reconcile its durable outcome")));
                        match result {
                            Ok(result) => { if send(&mut socket,json!({"type":"ack","id":id,"result":result})).await.is_err() { break; } }
                            Err(error) => {
                                if send_error(&mut socket,Some(id),&error).await.is_err() { break; }
                                if matches!(error.0,StatusCode::UNAUTHORIZED|StatusCode::FORBIDDEN) { close(&mut socket,1008,"authority revoked; authenticate again").await; break; }
                            }
                        }
                    }
                    ClientFrame::Presence {stream,resource_id,data} => { queue_ephemeral(&mut ephemeral,&subscriptions,stream,resource_id,"presence",data); }
                    ClientFrame::Typing {stream,resource_id,data} => { queue_ephemeral(&mut ephemeral,&subscriptions,stream,resource_id,"typing",data); }
                    ClientFrame::Drag {stream,resource_id,data} => { queue_ephemeral(&mut ephemeral,&subscriptions,stream,resource_id,"drag",data); }
                }
            }
            hint = hints.recv() => {
                match hint {
                    Ok(Hint::Head { project_id,stream,resource_id,.. }) if project_id == principal.project_id => {
                        if let Some(subscription)=subscriptions.get_mut(&StreamKey{stream,resource_id}) { subscription.dirty=true; }
                    }
                    Ok(Hint::Ephemeral {project_id,stream,resource_id,user_id,connection_id:source,kind,data,expires_at}) if project_id == principal.project_id => {
                        let key=StreamKey{stream,resource_id};
                        if subscriptions.contains_key(&key) && source != connection_id && expires_at>Utc::now() {
                            // Recheck real authority before protected delivery; Redis is never an ACL.
                            match authorize_current(&state,&principal,&key).await {
                                Ok(current) => principal=current,
                                Err(_) => { close(&mut socket,1008,"subscription authority revoked or unavailable").await; break; }
                            }
                            if expires_at>Utc::now() && send(&mut socket,json!({"type":"ephemeral","stream":key.stream,"resource_id":key.resource_id,"user_id":user_id,"connection_id":source,"kind":kind,"data":data,"expires_at":expires_at})).await.is_err() { break; }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => { for subscription in subscriptions.values_mut() { subscription.dirty=true; } }
                    Err(broadcast::error::RecvError::Closed) => break,
                    _ => {}
                }
            }
            _ = poll.tick() => {
                if last_received.elapsed()>Duration::from_secs(60) { close(&mut socket,1001,"heartbeat expired; reconnect and replay").await; break; }
                if last_ping.elapsed()>=Duration::from_secs(20) {
                    if !matches!(tokio::time::timeout(SEND_TIMEOUT,socket.send(Message::Ping(Vec::new().into()))).await,Ok(Ok(()))) { break; }
                    last_ping=Instant::now();
                }
                let reconcile=last_reconcile.elapsed()>=Duration::from_secs(2);
                if reconcile {
                    match current_authority(&state,&principal).await {
                        Ok(current) => principal=current,
                        Err(_) => { close(&mut socket,1008,"authority revoked or unavailable; authenticate again").await; break; }
                    }
                    for subscription in subscriptions.values_mut() { subscription.dirty=true; }
                    last_reconcile=Instant::now();
                }
                let keys:Vec<_>=subscriptions.iter().filter(|(_,sub)|sub.dirty).map(|(key,_)|key.clone()).collect();
                for key in keys {
                    let after=subscriptions[&key].position;
                    let result=tokio::time::timeout(DB_TIMEOUT,authorized_replay(&state,&principal,&key,after)).await;
                    let replay=match result {
                        Ok(Ok(replay))=>replay,
                        Ok(Err(error))=>{
                            if send_error(&mut socket,None,&error).await.is_err(){break 'connected;}
                            close(&mut socket,1013,"replay unavailable or authority revoked; reconnect").await;break 'connected;
                        }
                        Err(_)=>{close(&mut socket,1013,"replay database timeout; reconnect").await;break 'connected;}
                    };
                    if replay.resync_required {
                        if send(&mut socket,json!({"type":"resync_required","stream":key.stream,"resource_id":key.resource_id,"position":replay.head.to_string(),"replay_floor":replay.replay_floor.to_string(),"reason":"cursor_unknown_or_expired","snapshot_url":snapshot_url(principal.project_id,&key)})).await.is_err(){break 'connected;}
                        subscriptions.remove(&key);
                        remove_presence(&state,principal.project_id,principal.user_id,connection_id,&[key]).await;
                        continue;
                    }
                    for event in replay.events {
                        let position=event["position"].as_str().and_then(|value|value.parse::<i64>().ok());
                        if send(&mut socket,json!({"type":"event","event":event})).await.is_err(){close(&mut socket,1013,"slow subscriber; reconnect and replay").await;break 'connected;}
                        if let Some(position)=position { if let Some(sub)=subscriptions.get_mut(&key){sub.position=position;} }
                    }
                    if let Some(sub)=subscriptions.get_mut(&key){sub.dirty=sub.position<replay.head;}
                }
                let pending:Vec<_>=ephemeral.drain().map(|(_,pending)|pending).collect();
                for pending in pending {
                    let Ok(current)=authorize_current(&state,&principal,&pending.key).await else {close(&mut socket,1008,"subscription authority revoked or unavailable").await;break 'connected;};
                    principal=current;
                    if pending.kind!="presence" && principal.control().is_err() {continue;}
                    let _=publish_ephemeral(&state,&principal,connection_id,pending).await;
                }
                let available=state.realtime.presence_available();
                if available!=announced_available {
                    announced_available=available;
                    if send(&mut socket,json!({"type":"status","presence_available":available,"durable_transport":"postgres"})).await.is_err(){break;}
                }
                if last_presence.elapsed()>=Duration::from_secs(10) {
                    let keys:Vec<_>=subscriptions.keys().cloned().collect();
                    for key in &keys {
                        match authorize_current(&state,&principal,key).await {
                            Ok(current)=>principal=current,
                            Err(_)=>{close(&mut socket,1008,"subscription authority revoked or unavailable").await;break 'connected;}
                        }
                    }
                    let presence=refresh_presence(&state,principal.project_id,principal.user_id,connection_id,&keys).await;
                    for (key,users,truncated) in presence {
                        if send(&mut socket,json!({"type":"presence","stream":key.stream,"resource_id":key.resource_id,"users":users,"truncated":truncated,"available":true,"ttl_seconds":PRESENCE_TTL})).await.is_err(){break 'connected;}
                    }
                    last_presence=Instant::now();
                }
            }
        }
    }
    let keys: Vec<_> = subscriptions.into_keys().collect();
    remove_presence(
        &state,
        principal.project_id,
        principal.user_id,
        connection_id,
        &keys,
    )
    .await;
}

async fn current_authority(state: &AppState, principal: &Principal) -> ApiResult<Principal> {
    tokio::time::timeout(DB_TIMEOUT, principal.refresh(state))
        .await
        .map_err(|_| ApiError::unavailable("authority verification timed out"))?
}
async fn authorize_current(
    state: &AppState,
    principal: &Principal,
    key: &StreamKey,
) -> ApiResult<Principal> {
    tokio::time::timeout(DB_TIMEOUT, async {
        let current = principal.refresh(state).await?;
        collaboration::authorize_stream(state, &current, &key.stream, key.resource_id).await?;
        Ok(current)
    })
    .await
    .map_err(|_| ApiError::unavailable("resource authorization timed out"))?
}
async fn authorized_replay(
    state: &AppState,
    principal: &Principal,
    key: &StreamKey,
    after: i64,
) -> ApiResult<Replay> {
    let current = principal.refresh(state).await?;
    collaboration::authorize_stream(state, &current, &key.stream, key.resource_id).await?;
    let mut tx = current.transaction(state).await?;
    // The head bounds this batch even if a new event commits between the two
    // READ COMMITTED reads. Concurrent retention is detected as a cursor gap.
    let result = read_events(
        &mut tx,
        current.project_id,
        &key.stream,
        key.resource_id,
        after,
        REPLAY_BATCH,
    )
    .await
    .map_err(|error| {
        tracing::warn!(%error,"realtime replay read failed");
        ApiError::unavailable("replay is temporarily unavailable")
    })?;
    tx.commit().await?;
    Ok(result)
}
fn snapshot_url(project_id: Uuid, key: &StreamKey) -> String {
    match key.stream.as_str() {
        "channel" => format!("/api/v2/projects/{project_id}/channels/{}", key.resource_id),
        "board" => format!("/api/v2/projects/{project_id}/boards/{}", key.resource_id),
        "session" => format!("/api/v2/projects/{project_id}/sessions/{}", key.resource_id),
        _ => format!("/api/v2/projects/{project_id}/channels"),
    }
}
fn queue_ephemeral(
    pending: &mut HashMap<(StreamKey, &'static str), PendingEphemeral>,
    subscriptions: &HashMap<StreamKey, Subscription>,
    stream: String,
    resource_id: Uuid,
    kind: &'static str,
    data: Value,
) {
    let key = StreamKey {
        stream,
        resource_id,
    };
    if !subscriptions.contains_key(&key)
        || serde_json::to_vec(&data).map_or(true, |bytes| bytes.len() > 2048)
    {
        return;
    }
    pending.insert((key.clone(), kind), PendingEphemeral { key, kind, data });
}
fn presence_keys(project_id: Uuid, key: &StreamKey, connection_id: Uuid) -> (String, String) {
    let prefix = format!(
        "starkbot:presence:project:v3:{project_id}:{}:{}",
        key.stream, key.resource_id
    );
    (
        format!("{prefix}:connections"),
        format!("{prefix}:connection:{connection_id}"),
    )
}
async fn publish_ephemeral(
    state: &AppState,
    principal: &Principal,
    connection_id: Uuid,
    pending: PendingEphemeral,
) -> bool {
    let Some(mut connection) = state.realtime.connection().await else {
        return false;
    };
    let (_, connection_key) = presence_keys(principal.project_id, &pending.key, connection_id);
    let ttl = match pending.kind {
        "typing" => 6,
        "drag" => 3,
        _ => PRESENCE_TTL,
    };
    let key = format!("{connection_key}:{}", pending.kind);
    let Ok(encoded) = serde_json::to_string(&pending.data) else {
        return false;
    };
    let stored = tokio::time::timeout(
        REDIS_TIMEOUT,
        redis::cmd("SET")
            .arg(key)
            .arg(encoded)
            .arg("EX")
            .arg(ttl)
            .query_async::<()>(&mut connection),
    )
    .await;
    if !matches!(stored, Ok(Ok(()))) {
        state.realtime.disconnected().await;
        return false;
    }
    state
        .realtime
        .publish(&Hint::Ephemeral {
            project_id: principal.project_id,
            stream: pending.key.stream,
            resource_id: pending.key.resource_id,
            user_id: principal.user_id,
            connection_id,
            kind: pending.kind.into(),
            data: json!({"value":pending.data,"ttl_seconds":ttl}),
            expires_at: Utc::now() + chrono::Duration::seconds(ttl as i64),
        })
        .await
}

// Redis TIME makes TTL aggregation independent of application-server clock skew.
// Sorted sets index individual connection leases; a tab can only remove its own.
const PRESENCE_REFRESH: &str = r#"
local t=redis.call('TIME')
local now=tonumber(t[1])*1000+math.floor(tonumber(t[2])/1000)
redis.call('SET',KEYS[2],ARGV[1],'EX',ARGV[3])
redis.call('ZADD',KEYS[1],now+tonumber(ARGV[3])*1000,ARGV[1]..':'..ARGV[2])
redis.call('ZREMRANGEBYSCORE',KEYS[1],'-inf',now)
redis.call('EXPIRE',KEYS[1],tonumber(ARGV[3])*2)
return redis.call('ZRANGEBYSCORE',KEYS[1],now+1,'+inf','LIMIT',0,513)
"#;
async fn refresh_presence(
    state: &AppState,
    project_id: Uuid,
    user_id: Uuid,
    connection_id: Uuid,
    keys: &[StreamKey],
) -> Vec<(StreamKey, Vec<Value>, bool)> {
    if keys.is_empty() {
        return vec![];
    }
    let Some(mut connection) = state.realtime.connection().await else {
        return vec![];
    };
    let mut pipeline = redis::pipe();
    for key in keys {
        let (index, lease) = presence_keys(project_id, key, connection_id);
        pipeline
            .cmd("EVAL")
            .arg(PRESENCE_REFRESH)
            .arg(2)
            .arg(index)
            .arg(lease)
            .arg(user_id.to_string())
            .arg(connection_id.to_string())
            .arg(PRESENCE_TTL);
    }
    let result = tokio::time::timeout(
        REDIS_TIMEOUT,
        pipeline.query_async::<Vec<Vec<String>>>(&mut connection),
    )
    .await;
    let rows = match result {
        Ok(Ok(rows)) => rows,
        _ => {
            state.realtime.disconnected().await;
            return vec![];
        }
    };
    let mut output = Vec::with_capacity(keys.len());
    for (key, members) in keys.iter().zip(rows) {
        let truncated = members.len() > 512;
        let mut users: BTreeMap<Uuid, u32> = BTreeMap::new();
        for member in members.into_iter().take(512) {
            if let Some((user, _)) = member.split_once(':') {
                if let Ok(user_id) = Uuid::parse_str(user) {
                    *users.entry(user_id).or_default() += 1;
                }
            }
        }
        output.push((
            key.clone(),
            users
                .into_iter()
                .map(|(id, connections)| json!({"user_id":id,"connections":connections}))
                .collect(),
            truncated,
        ));
    }
    output
}
async fn remove_presence(
    state: &AppState,
    project_id: Uuid,
    user_id: Uuid,
    connection_id: Uuid,
    keys: &[StreamKey],
) {
    if keys.is_empty() {
        return;
    }
    let Some(mut connection) = state.realtime.connection().await else {
        return;
    };
    let mut pipeline = redis::pipe();
    for key in keys {
        let (index, lease) = presence_keys(project_id, key, connection_id);
        pipeline
            .cmd("ZREM")
            .arg(index)
            .arg(format!("{user_id}:{connection_id}"))
            .ignore();
        pipeline
            .cmd("DEL")
            .arg(&lease)
            .arg(format!("{lease}:presence"))
            .arg(format!("{lease}:typing"))
            .arg(format!("{lease}:drag"))
            .ignore();
    }
    if !matches!(
        tokio::time::timeout(REDIS_TIMEOUT, pipeline.query_async::<()>(&mut connection)).await,
        Ok(Ok(()))
    ) {
        state.realtime.disconnected().await;
    }
}
