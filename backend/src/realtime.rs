//! Realtime for one process. SQLite owns replay and command outcomes: `outbox::emit` writes
//! each event (and its outbox row) inside the domain transaction. The publisher polls the
//! outbox and broadcasts in-process wake hints; every WebSocket then reads the events it is
//! missing from `realtime_events` in an authorized snapshot. A lost hint only delays
//! delivery: each socket re-reads its streams every 2 s. Presence, typing and drag are
//! process memory with TTLs; they are never durable.
use crate::{
    AppState,
    auth::{self, ApiError, ApiResult, Principal},
    collaboration::{self, Command},
    db::{self, Db, RowExt},
    outbox,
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
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{Row, SqliteConnection};
use std::{
    collections::{BTreeMap, HashMap},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, broadcast};
use uuid::Uuid;

const MAX_INBOUND: usize = 65_536;
const MAX_EVENT: usize = outbox::MAX_EVENT;
const MAX_BATCH_BYTES: i64 = 524_288;
const MAX_SUBSCRIPTIONS: usize = 16;
const MAX_CONNECTIONS: usize = 512;
const REPLAY_BATCH: i64 = 16;
const OUTBOX_BATCH: i64 = 128;
const DB_TIMEOUT: Duration = Duration::from_secs(5);
const SEND_TIMEOUT: Duration = Duration::from_secs(3);
/// How often a socket re-checks its credential and re-reads every subscribed stream.
const RECONCILE: Duration = Duration::from_secs(2);
const PRESENCE_TTL: u64 = 45;
const PRESENCE_LIMIT: usize = 512;
/// Events older than this are pruned; a cursor behind the pruned floor must resnapshot.
pub const RETENTION_DAYS: i64 = 7;

/// The in-process realtime hub: wake hints, socket capacity and presence leases.
pub struct Hub {
    hints: broadcast::Sender<Hint>,
    sockets: Arc<Semaphore>,
    started: AtomicBool,
    presence: std::sync::Mutex<Presence>,
}
impl Default for Hub {
    fn default() -> Self {
        Self::new()
    }
}
impl Hub {
    pub fn new() -> Self {
        let (hints, _) = broadcast::channel(256);
        Self {
            hints,
            sockets: Arc::new(Semaphore::new(MAX_CONNECTIONS)),
            started: AtomicBool::new(false),
            presence: std::sync::Mutex::new(Presence::default()),
        }
    }
    fn presence(&self) -> std::sync::MutexGuard<'_, Presence> {
        self.presence.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[derive(Clone, Debug)]
enum Hint {
    /// A stream has a new event (a wakeup for an authorized read, never the event itself).
    Head { stream: String, resource_id: Uuid },
    /// A presence/typing/drag update from one connection.
    Ephemeral {
        key: StreamKey,
        user_id: Uuid,
        connection_id: Uuid,
        kind: &'static str,
        data: Value,
        expires_at: DateTime<Utc>,
    },
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, PartialOrd, Ord)]
pub(crate) struct StreamKey {
    pub(crate) stream: String,
    pub(crate) resource_id: Uuid,
}

/// Connection leases per stream (`(user, connection) → expiry`), replacing the Redis
/// sorted sets: a connection renews its own lease and can only remove its own.
#[derive(Default)]
pub(crate) struct Presence {
    leases: HashMap<StreamKey, HashMap<(Uuid, Uuid), Instant>>,
}
impl Presence {
    /// Renews this connection's lease on each stream, drops expired leases and returns the
    /// live users per stream (`{user_id, connections}`) and whether the list was truncated.
    pub(crate) fn refresh(
        &mut self,
        user_id: Uuid,
        connection_id: Uuid,
        keys: &[StreamKey],
        now: Instant,
    ) -> Vec<(StreamKey, Vec<Value>, bool)> {
        let expiry = now + Duration::from_secs(PRESENCE_TTL);
        keys.iter()
            .map(|key| {
                let leases = self.leases.entry(key.clone()).or_default();
                leases.insert((user_id, connection_id), expiry);
                leases.retain(|_, until| *until > now);
                let truncated = leases.len() > PRESENCE_LIMIT;
                let mut users: BTreeMap<Uuid, u32> = BTreeMap::new();
                for (user, _) in leases.keys().take(PRESENCE_LIMIT) {
                    *users.entry(*user).or_default() += 1;
                }
                let users = users
                    .into_iter()
                    .map(|(id, connections)| json!({"user_id":id,"connections":connections}))
                    .collect();
                (key.clone(), users, truncated)
            })
            .collect()
    }
    pub(crate) fn remove(&mut self, user_id: Uuid, connection_id: Uuid, keys: &[StreamKey]) {
        for key in keys {
            if let Some(leases) = self.leases.get_mut(key) {
                leases.remove(&(user_id, connection_id));
                if leases.is_empty() {
                    self.leases.remove(key);
                }
            }
        }
    }
    /// Drops expired leases everywhere (connections that vanished without unsubscribing).
    pub(crate) fn sweep(&mut self, now: Instant) {
        self.leases.retain(|_, leases| {
            leases.retain(|_, until| *until > now);
            !leases.is_empty()
        });
    }
}

/// Starts the outbox publisher once per hub. Call from `lib::app`.
pub fn start(state: AppState) {
    if state.realtime.started.swap(true, Ordering::AcqRel) {
        return;
    }
    tokio::spawn(publisher(state));
}

async fn publisher(state: AppState) {
    let mut tick = tokio::time::interval(Duration::from_millis(250));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut last_prune = Instant::now();
    loop {
        tokio::select! { _ = state.shutdown.cancelled() => break, _ = tick.tick() => {} }
        if let Err(error) = publish_pending(&state).await {
            tracing::warn!(%error, "realtime outbox publish failed");
        }
        if last_prune.elapsed() >= Duration::from_secs(60) {
            if let Err(error) = prune(&state.db, db::now()).await {
                tracing::warn!(%error, "realtime retention prune failed");
            }
            state.realtime.presence().sweep(Instant::now());
            last_prune = Instant::now();
        }
    }
}

/// Broadcasts a wake hint for each unpublished outbox row (oldest first, at most 128) and
/// marks them published. Returns how many were published.
pub async fn publish_pending(state: &AppState) -> anyhow::Result<usize> {
    let rows = tokio::time::timeout(
        DB_TIMEOUT,
        sqlx::query("SELECT event_id,stream,resource_id FROM realtime_outbox WHERE published_at IS NULL ORDER BY created_at,event_id LIMIT $1")
            .bind(OUTBOX_BATCH)
            .fetch_all(&state.db.reader),
    )
    .await??;
    if rows.is_empty() {
        return Ok(0);
    }
    let mut ids = Vec::with_capacity(rows.len());
    for row in &rows {
        let stream: String = row.try_get("stream")?;
        let resource_id = row.uuid("resource_id")?;
        // Only a wakeup for a subsequent authorized read, not durable truth.
        let _ = state.realtime.hints.send(Hint::Head { stream, resource_id });
        ids.push(row.try_get::<String, _>("event_id")?);
    }
    tokio::time::timeout(DB_TIMEOUT, async {
        let mut tx = state.db.write().await?;
        sqlx::query("UPDATE realtime_outbox SET published_at=$1 WHERE published_at IS NULL AND event_id IN (SELECT value FROM json_each($2))")
            .bind(db::ts(db::now()))
            .bind(serde_json::to_string(&ids)?)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok::<_, anyhow::Error>(())
    })
    .await??;
    Ok(ids.len())
}

/// Retention: deletes events older than seven days (per stream, from its replay floor, at
/// most 1000 per stream and 32 streams per call, one short write transaction each) and
/// raises the stream's `replay_floor`; deletes published outbox rows after a day and
/// device logins that expired more than a day ago.
pub async fn prune(db: &Db, now: DateTime<Utc>) -> anyhow::Result<()> {
    let cutoff = db::ts(now - chrono::Duration::days(RETENTION_DAYS));
    let heads = sqlx::query(
        "SELECT r.stream,r.resource_id FROM realtime_heads r WHERE EXISTS(SELECT 1 FROM realtime_events e WHERE e.stream=r.stream AND e.resource_id=r.resource_id AND e.position=r.replay_floor AND e.created_at<$1) ORDER BY r.stream,r.resource_id LIMIT 32",
    )
    .bind(&cutoff)
    .fetch_all(&db.reader)
    .await?;
    for head in heads {
        let stream: String = head.try_get("stream")?;
        let resource: String = head.try_get("resource_id")?;
        let mut tx = db.write().await?;
        let Some(row) = sqlx::query("SELECT position,replay_floor FROM realtime_heads WHERE stream=$1 AND resource_id=$2")
            .bind(&stream)
            .bind(&resource)
            .fetch_optional(&mut *tx)
            .await?
        else {
            continue;
        };
        let (position, floor): (i64, i64) = (row.try_get("position")?, row.try_get("replay_floor")?);
        // The first retained position: the oldest event inside the retention window.
        let boundary: i64 = sqlx::query_scalar("SELECT COALESCE(min(position),$3+1) FROM realtime_events WHERE stream=$1 AND resource_id=$2 AND created_at>=$4")
            .bind(&stream)
            .bind(&resource)
            .bind(position)
            .bind(&cutoff)
            .fetch_one(&mut *tx)
            .await?;
        // Positions from the floor are contiguous, so the last removed one is known.
        let last = (boundary - 1).min(floor + 999);
        let removed = sqlx::query("DELETE FROM realtime_events WHERE stream=$1 AND resource_id=$2 AND position<=$3")
            .bind(&stream)
            .bind(&resource)
            .bind(last)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        if removed > 0 {
            sqlx::query("UPDATE realtime_heads SET replay_floor=$3 WHERE stream=$1 AND resource_id=$2")
                .bind(&stream)
                .bind(&resource)
                .bind(last + 1)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
    }
    let day_ago = db::ts(now - chrono::Duration::days(1));
    let mut tx = db.write().await?;
    sqlx::query("DELETE FROM realtime_outbox WHERE event_id IN (SELECT event_id FROM realtime_outbox WHERE published_at<$1 ORDER BY published_at,event_id LIMIT 1000)")
        .bind(&day_ago)
        .execute(&mut *tx)
        .await?;
    // Unauthenticated device starts insert a row each attempt; expired ones are waste.
    sqlx::query("DELETE FROM device_authorizations WHERE id IN (SELECT id FROM device_authorizations WHERE expires_at<$1 ORDER BY expires_at,id LIMIT 1000)")
        .bind(&day_ago)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

#[derive(Debug)]
pub struct Replay {
    pub head: i64,
    pub replay_floor: i64,
    pub events: Vec<Value>,
    pub resync_required: bool,
}
/// The events after `after` (at most `limit`, and at most 512 KiB of payload after the
/// first), in position order. The caller authorizes the stream in the same snapshot.
/// `resync_required` when the cursor is ahead of the head, behind the retained floor, or
/// the batch has a gap (retention ran concurrently).
pub async fn read_events(
    c: &mut SqliteConnection,
    stream: &str,
    resource_id: Uuid,
    after: i64,
    limit: i64,
) -> anyhow::Result<Replay> {
    anyhow::ensure!(outbox::valid_stream(stream, resource_id), "invalid realtime resource stream");
    let row = sqlx::query("SELECT position,replay_floor FROM realtime_heads WHERE stream=$1 AND resource_id=$2")
        .bind(stream)
        .bind(db::id(resource_id))
        .fetch_optional(&mut *c)
        .await?;
    let (position, floor) = match row {
        Some(row) => (row.try_get::<i64, _>("position")?, row.try_get::<i64, _>("replay_floor")?),
        None => (0, 1),
    };
    let resync = |events: Vec<Value>, resync_required| Replay { head: position, replay_floor: floor, events, resync_required };
    if after < floor - 1 || after > position || after < 0 {
        return Ok(resync(vec![], true));
    }
    let rows = sqlx::query(
        "WITH candidates AS (SELECT id,position,kind,data,created_at FROM realtime_events WHERE stream=$1 AND resource_id=$2 AND position>$3 AND position<=$4 ORDER BY position LIMIT $5),
         bounded AS (SELECT *,sum(length(CAST(data AS BLOB))+1024) OVER (ORDER BY position) AS bytes,row_number() OVER (ORDER BY position) AS ordinal FROM candidates)
         SELECT id,position,kind,data,created_at FROM bounded WHERE bytes<=$6 OR ordinal=1 ORDER BY position",
    )
    .bind(stream)
    .bind(db::id(resource_id))
    .bind(after)
    .bind(position)
    .bind(limit.clamp(1, REPLAY_BATCH))
    .bind(MAX_BATCH_BYTES)
    .fetch_all(&mut *c)
    .await?;
    let mut events = Vec::with_capacity(rows.len());
    let mut expected = after + 1;
    for row in rows {
        let event_position: i64 = row.try_get("position")?;
        if event_position != expected {
            return Ok(resync(vec![], true));
        }
        expected += 1;
        events.push(json!({"id":row.uuid("id")?,"stream":stream,"resource_id":resource_id,"position":event_position.to_string(),
            "kind":row.try_get::<String,_>("kind")?,"data":row.try_get::<Value,_>("data")?,"created_at":row.time("created_at")?}));
    }
    let missing = events.is_empty() && after < position;
    Ok(resync(events, missing))
}

pub fn router() -> Router<AppState> {
    Router::new().route("/api/v3/realtime", get(upgrade))
}

#[derive(utoipa::OpenApi)]
#[openapi(paths(upgrade))]
pub struct RealtimeDoc;

/// One WebSocket per client for the whole instance. Browser sessions (and any client sending
/// `Origin`) must send the exact `PUBLIC_URL` origin. Server frames: `hello`
/// `{user_id, version: 3, presence_available, durable_transport, replay_retention_seconds}`,
/// `subscribed`, `event` `{event: {id, stream, resource_id, position, kind, data, created_at}}`,
/// `resync_required`, `error`. Client frames: `subscribe` `{stream, resource_id, after}` (max 16),
/// `unsubscribe`, `command` (as `POST /api/v3/commands`), `presence`/`typing`/`drag`
/// `{stream, resource_id, data}`. Streams: `instance`, `bot`, `channel`, `board`, `session`.
/// The credential is re-checked every 2 s; revocation or role change closes with 1008.
#[utoipa::path(
    get, path="/api/v3/realtime",
    responses(
        (status=101,description="Switching Protocols: WebSocket upgrade accepted"),
        (status=401,description="Authentication required"),
        (status=403,description="WebSocket Origin must match PUBLIC_URL"),
        (status=503,description="Realtime capacity reached; retry with backoff")
    ),
    security(("cookie"=[]),("bearer"=[])),
    tag="Realtime"
)]
async fn upgrade(
    State(state): State<AppState>,
    principal: Principal,
    headers: HeaderMap,
    ws: WebSocketUpgrade,
) -> ApiResult<Response> {
    // Browsers must prove the exact configured origin. Native clients send a bearer
    // header and no Origin; a supplied Origin must still match (no null/file origins).
    let supplied_origin = headers.get(header::ORIGIN).map(|value| value.to_str().unwrap_or(""));
    if principal.credential_kind == "session" || supplied_origin.is_some() {
        let public_url = reqwest::Url::parse(auth::public_url(&state)?)
            .map_err(|_| ApiError::unavailable("PUBLIC_URL is invalid"))?;
        let expected = public_url.origin().ascii_serialization();
        if supplied_origin != Some(expected.as_str()) || !matches!(public_url.scheme(), "https" | "http") {
            return Err(ApiError::new(StatusCode::FORBIDDEN, "invalid_origin", "WebSocket Origin must match PUBLIC_URL"));
        }
    }
    let permit = state.realtime.sockets.clone().try_acquire_owned().map_err(|_| {
        ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "realtime_capacity", "realtime capacity reached; retry with backoff")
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
    Subscribe { stream: String, resource_id: Uuid, after: String },
    Unsubscribe { stream: String, resource_id: Uuid },
    Command { id: Uuid, operation: String, resource_id: Uuid, payload: Value },
    Presence { stream: String, resource_id: Uuid, #[serde(default)] data: Value },
    Typing { stream: String, resource_id: Uuid, #[serde(default)] data: Value },
    Drag { stream: String, resource_id: Uuid, #[serde(default)] data: Value },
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
        socket.send(Message::Close(Some(CloseFrame { code, reason: reason.into() }))),
    )
    .await;
}
fn parse_cursor(value: &str) -> ApiResult<i64> {
    if value.is_empty()
        || value.len() > 19
        || !value.bytes().all(|byte| byte.is_ascii_digit())
        || (value.len() > 1 && value.starts_with('0'))
    {
        return Err(ApiError::bad("after must be a nonnegative canonical decimal-string cursor"));
    }
    value.parse::<i64>().map_err(|_| ApiError::bad("after cursor exceeds signed 64-bit range"))
}

/// One socket for the instance. The principal is pinned for the connection's lifetime:
/// every 2 s (and before each command, subscription and ephemeral delivery) it is
/// re-checked, and a revoked, disabled or downgraded credential closes the socket (1008).
async fn connection(state: AppState, principal: Principal, mut socket: WebSocket, _permit: OwnedSemaphorePermit) {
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
    let hello = json!({"type":"hello","user_id":principal.user_id,"version":3,"presence_available":true,
        "durable_transport":"sqlite","replay_retention_seconds":RETENTION_DAYS*86_400});
    if send(&mut socket, hello).await.is_err() {
        return;
    }
    'connected: loop {
        tokio::select! {
            _ = state.shutdown.cancelled() => { close(&mut socket, 1012, "server restarting; reconnect and replay").await; break; }
            incoming = socket.recv() => {
                let Some(Ok(message)) = incoming else { break; };
                last_received = Instant::now();
                if rate_epoch.elapsed() >= Duration::from_secs(1) { rate_epoch = Instant::now(); rate_count = 0; }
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
                            if !outbox::valid_stream(&stream, resource_id) { return Err(ApiError::bad("invalid resource stream")); }
                            let after = parse_cursor(&after)?;
                            let key = StreamKey { stream, resource_id };
                            if !subscriptions.contains_key(&key) && subscriptions.len() >= MAX_SUBSCRIPTIONS { return Err(ApiError::bad("maximum 16 subscriptions per connection")); }
                            authorize_current(&state, &principal, &key).await?;
                            subscriptions.insert(key.clone(), Subscription { position: after, dirty: true });
                            Ok::<_, ApiError>((key, after))
                        }.await;
                        match result {
                            Ok((key, after)) => {
                                if send(&mut socket, json!({"type":"subscribed","stream":key.stream,"resource_id":key.resource_id,"position":after.to_string()})).await.is_err() { break; }
                                last_presence = Instant::now() - Duration::from_secs(10);
                            }
                            Err(error) => {
                                if send_error(&mut socket, None, &error).await.is_err() { break; }
                                if revoked(&error) { close(&mut socket, 1008, "authority revoked; authenticate again").await; break; }
                            }
                        }
                    }
                    ClientFrame::Unsubscribe { stream, resource_id } => {
                        let key = StreamKey { stream, resource_id };
                        subscriptions.remove(&key);
                        ephemeral.retain(|(candidate, _), _| candidate != &key);
                        state.realtime.presence().remove(principal.user_id, connection_id, &[key]);
                    }
                    ClientFrame::Command { id, operation, resource_id, payload } => {
                        let result = tokio::time::timeout(DB_TIMEOUT, collaboration::execute(&state, &principal, Command { id, operation, resource_id, payload }))
                            .await
                            .unwrap_or_else(|_| Err(ApiError::new(StatusCode::SERVICE_UNAVAILABLE, "command_outcome_unknown", "command timed out; retry the identical command ID to reconcile its durable outcome")));
                        match result {
                            Ok(result) => { if send(&mut socket, json!({"type":"ack","id":id,"result":result})).await.is_err() { break; } }
                            Err(error) => {
                                if send_error(&mut socket, Some(id), &error).await.is_err() { break; }
                                if revoked(&error) {
                                    close(&mut socket, 1008, "authority revoked; authenticate again").await; break;
                                }
                            }
                        }
                    }
                    ClientFrame::Presence { stream, resource_id, data } => queue_ephemeral(&mut ephemeral, &subscriptions, stream, resource_id, "presence", data),
                    ClientFrame::Typing { stream, resource_id, data } => queue_ephemeral(&mut ephemeral, &subscriptions, stream, resource_id, "typing", data),
                    ClientFrame::Drag { stream, resource_id, data } => queue_ephemeral(&mut ephemeral, &subscriptions, stream, resource_id, "drag", data),
                }
            }
            hint = hints.recv() => {
                match hint {
                    Ok(Hint::Head { stream, resource_id }) => {
                        if let Some(subscription) = subscriptions.get_mut(&StreamKey { stream, resource_id }) { subscription.dirty = true; }
                    }
                    Ok(Hint::Ephemeral { key, user_id, connection_id: source, kind, data, expires_at }) => {
                        if subscriptions.contains_key(&key) && source != connection_id && expires_at > Utc::now() {
                            if authorize_current(&state, &principal, &key).await.is_err() {
                                close(&mut socket, 1008, "subscription authority revoked or unavailable").await; break;
                            }
                            if expires_at > Utc::now() && send(&mut socket, json!({"type":"ephemeral","stream":key.stream,"resource_id":key.resource_id,"user_id":user_id,"connection_id":source,"kind":kind,"data":data,"expires_at":expires_at})).await.is_err() { break; }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => { for subscription in subscriptions.values_mut() { subscription.dirty = true; } }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = poll.tick() => {
                if last_received.elapsed() > Duration::from_secs(60) { close(&mut socket, 1001, "heartbeat expired; reconnect and replay").await; break; }
                if last_ping.elapsed() >= Duration::from_secs(20) {
                    if !matches!(tokio::time::timeout(SEND_TIMEOUT, socket.send(Message::Ping(Vec::new().into()))).await, Ok(Ok(()))) { break; }
                    last_ping = Instant::now();
                }
                if last_reconcile.elapsed() >= RECONCILE {
                    if current_authority(&state, &principal).await.is_err() {
                        close(&mut socket, 1008, "authority revoked or changed; authenticate again").await; break;
                    }
                    // Catch up even when a wake hint was lost.
                    for subscription in subscriptions.values_mut() { subscription.dirty = true; }
                    last_reconcile = Instant::now();
                }
                let keys: Vec<_> = subscriptions.iter().filter(|(_, sub)| sub.dirty).map(|(key, _)| key.clone()).collect();
                for key in keys {
                    let after = subscriptions[&key].position;
                    let replay = match tokio::time::timeout(DB_TIMEOUT, authorized_replay(&state, &principal, &key, after)).await {
                        Ok(Ok(replay)) => replay,
                        Ok(Err(error)) => {
                            if send_error(&mut socket, None, &error).await.is_err() { break 'connected; }
                            close(&mut socket, if revoked(&error) { 1008 } else { 1013 }, "replay unavailable or authority revoked; reconnect").await;
                            break 'connected;
                        }
                        Err(_) => { close(&mut socket, 1013, "replay database timeout; reconnect").await; break 'connected; }
                    };
                    let (replay, snapshot_url) = replay;
                    if replay.resync_required {
                        if send(&mut socket, json!({"type":"resync_required","stream":key.stream,"resource_id":key.resource_id,"position":replay.head.to_string(),"replay_floor":replay.replay_floor.to_string(),"reason":"cursor_unknown_or_expired","snapshot_url":snapshot_url})).await.is_err() { break 'connected; }
                        subscriptions.remove(&key);
                        state.realtime.presence().remove(principal.user_id, connection_id, &[key]);
                        continue;
                    }
                    for event in replay.events {
                        let position = event["position"].as_str().and_then(|value| value.parse::<i64>().ok());
                        if send(&mut socket, json!({"type":"event","event":event})).await.is_err() { close(&mut socket, 1013, "slow subscriber; reconnect and replay").await; break 'connected; }
                        if let (Some(position), Some(sub)) = (position, subscriptions.get_mut(&key)) { sub.position = position; }
                    }
                    if let Some(sub) = subscriptions.get_mut(&key) { sub.dirty = sub.position < replay.head; }
                }
                let pending: Vec<_> = ephemeral.drain().map(|(_, pending)| pending).collect();
                for pending in pending {
                    if authorize_current(&state, &principal, &pending.key).await.is_err() {
                        close(&mut socket, 1008, "subscription authority revoked or unavailable").await; break 'connected;
                    }
                    // Viewers announce presence; typing and drag are contributions.
                    if pending.kind != "presence" && principal.control().is_err() { continue; }
                    publish_ephemeral(&state, &principal, connection_id, pending);
                }
                if last_presence.elapsed() >= Duration::from_secs(10) {
                    let keys: Vec<_> = subscriptions.keys().cloned().collect();
                    for key in &keys {
                        if authorize_current(&state, &principal, key).await.is_err() {
                            close(&mut socket, 1008, "subscription authority revoked or unavailable").await; break 'connected;
                        }
                    }
                    let presence = state.realtime.presence().refresh(principal.user_id, connection_id, &keys, Instant::now());
                    for (key, users, truncated) in presence {
                        if send(&mut socket, json!({"type":"presence","stream":key.stream,"resource_id":key.resource_id,"users":users,"truncated":truncated,"available":true,"ttl_seconds":PRESENCE_TTL})).await.is_err() { break 'connected; }
                    }
                    last_presence = Instant::now();
                }
            }
        }
    }
    let keys: Vec<_> = subscriptions.into_keys().collect();
    state.realtime.presence().remove(principal.user_id, connection_id, &keys);
}

fn revoked(error: &ApiError) -> bool {
    matches!(error.0, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)
}
/// Fails unless the pinned credential still resolves to the same user, version, role and
/// scope: a revoked, expired, disabled or downgraded credential ends the socket.
async fn current_authority(state: &AppState, principal: &Principal) -> ApiResult<()> {
    let current = tokio::time::timeout(DB_TIMEOUT, principal.refresh(state))
        .await
        .map_err(|_| ApiError::unavailable("authority verification timed out"))??;
    if current != *principal {
        return Err(ApiError::forbidden());
    }
    Ok(())
}
async fn authorize_current(state: &AppState, principal: &Principal, key: &StreamKey) -> ApiResult<()> {
    tokio::time::timeout(DB_TIMEOUT, collaboration::authorize_stream(state, principal, &key.stream, key.resource_id))
        .await
        .map_err(|_| ApiError::unavailable("resource authorization timed out"))?
}
/// Authority, stream existence and the replay batch read in one snapshot; the snapshot
/// URL accompanies a required resync.
async fn authorized_replay(state: &AppState, principal: &Principal, key: &StreamKey, after: i64) -> ApiResult<(Replay, Option<String>)> {
    let mut tx = principal.read(state).await?;
    collaboration::stream_exists(&mut tx, &key.stream, key.resource_id).await?;
    let replay = read_events(&mut tx, &key.stream, key.resource_id, after, REPLAY_BATCH)
        .await
        .map_err(|error| {
            tracing::warn!(%error, "realtime replay read failed");
            ApiError::unavailable("replay is temporarily unavailable")
        })?;
    let url = if replay.resync_required { Some(snapshot_url(&mut tx, key).await?) } else { None };
    tx.commit().await?;
    Ok((replay, url))
}
/// Where a client reloads canonical state for a stream after `resync_required`.
async fn snapshot_url(c: &mut SqliteConnection, key: &StreamKey) -> ApiResult<String> {
    let id = key.resource_id;
    Ok(match key.stream.as_str() {
        "channel" => format!("/api/v3/channels/{id}"),
        "board" => format!("/api/v3/boards/{id}"),
        "bot" => format!("/api/v3/bots/{id}/sessions"),
        "session" => {
            let bot = sqlx::query("SELECT bot_id FROM sessions WHERE id=$1")
                .bind(db::id(id))
                .fetch_optional(&mut *c)
                .await?
                .ok_or_else(ApiError::not_found)?
                .uuid("bot_id")?;
            format!("/api/v3/bots/{bot}/sessions/{id}")
        }
        _ => "/api/v3/channels".into(),
    })
}
fn queue_ephemeral(
    pending: &mut HashMap<(StreamKey, &'static str), PendingEphemeral>,
    subscriptions: &HashMap<StreamKey, Subscription>,
    stream: String,
    resource_id: Uuid,
    kind: &'static str,
    data: Value,
) {
    let key = StreamKey { stream, resource_id };
    if !subscriptions.contains_key(&key) || serde_json::to_vec(&data).map_or(true, |bytes| bytes.len() > 2048) {
        return;
    }
    pending.insert((key.clone(), kind), PendingEphemeral { key, kind, data });
}
/// Broadcasts a presence/typing/drag update; receivers drop it once `expires_at` passes.
fn publish_ephemeral(state: &AppState, principal: &Principal, connection_id: Uuid, pending: PendingEphemeral) {
    let ttl = match pending.kind {
        "typing" => 6,
        "drag" => 3,
        _ => PRESENCE_TTL,
    };
    let _ = state.realtime.hints.send(Hint::Ephemeral {
        key: pending.key,
        user_id: principal.user_id,
        connection_id,
        kind: pending.kind,
        data: json!({"value":pending.data,"ttl_seconds":ttl}),
        expires_at: Utc::now() + chrono::Duration::seconds(ttl as i64),
    });
}

#[cfg(test)]
mod tests {
    //! Realtime on SQLite: outbox order and catch-up without hints, retention and resync,
    //! presence leases, and the socket's authority re-check.
    use super::*;
    use crate::auth_tests::{Auth, Browser, Fixture, PUBLIC_URL};
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::{self, client::IntoClientRequest};

    const GENERAL: Uuid = Uuid::from_u128(1);
    type Socket = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

    async fn serve(f: &Fixture) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let app = f.app.clone();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        format!("ws://{address}/api/v3/realtime")
    }
    async fn connect(url: &str, browser: &Browser) -> Socket {
        let mut request = url.into_client_request().unwrap();
        request.headers_mut().insert("cookie", format!("starkbot_session={}", browser.token).parse().unwrap());
        request.headers_mut().insert("origin", PUBLIC_URL.parse().unwrap());
        let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
        let hello = next(&mut socket, |frame| frame["type"] == "hello", 5).await;
        assert_eq!(hello["presence_available"], true);
        socket
    }
    /// The next text frame matching `pred` within `secs` (other frames are skipped).
    async fn next(socket: &mut Socket, pred: impl Fn(&Value) -> bool, secs: u64) -> Value {
        tokio::time::timeout(Duration::from_secs(secs), async {
            loop {
                match socket.next().await {
                    Some(Ok(tungstenite::Message::Text(text))) => {
                        let frame: Value = serde_json::from_str(&text).unwrap();
                        if pred(&frame) {
                            return frame;
                        }
                    }
                    Some(Ok(_)) => {}
                    other => panic!("socket ended: {other:?}"),
                }
            }
        })
        .await
        .expect("frame within the deadline")
    }
    async fn subscribe(socket: &mut Socket, stream: &str, id: Uuid, after: &str) {
        let frame = json!({"type":"subscribe","stream":stream,"resource_id":id,"after":after});
        socket.send(tungstenite::Message::Text(frame.to_string().into())).await.unwrap();
    }
    /// Commits `count` events on the General channel with their outbox rows already marked
    /// published, so the publisher never hints them (a missed hint).
    async fn emit_unhinted(f: &Fixture, count: usize) {
        let mut tx = f.state.db.write().await.unwrap();
        for n in 0..count {
            outbox::emit(&mut tx, "channel", GENERAL, "test.event", json!({"n":n})).await.unwrap();
        }
        sqlx::query("UPDATE realtime_outbox SET published_at=$1 WHERE published_at IS NULL")
            .bind(db::ts(db::now()))
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }

    #[tokio::test]
    async fn outbox_positions_follow_commit_order_and_publish_hints() {
        let f = Fixture::new(&[]).await;
        let mut hints = f.state.realtime.hints.subscribe();
        // Concurrent writers: the single writer serializes them, so positions are unique,
        // contiguous and in commit order.
        let mut tasks = Vec::new();
        for n in 0..12 {
            let db = f.state.db.clone();
            tasks.push(tokio::spawn(async move {
                let mut tx = db.write().await.unwrap();
                let event = outbox::emit(&mut tx, "channel", GENERAL, "test.event", json!({"n":n})).await.unwrap();
                tokio::time::sleep(Duration::from_millis(2)).await;
                tx.commit().await.unwrap();
                event["position"].as_str().unwrap().parse::<i64>().unwrap()
            }));
        }
        let mut positions = Vec::new();
        for task in tasks {
            positions.push(task.await.unwrap());
        }
        positions.sort();
        assert_eq!(positions, (1..=12).collect::<Vec<_>>());
        let rows = sqlx::query("SELECT position,created_at FROM realtime_events WHERE stream='channel' AND resource_id=$1 ORDER BY position")
            .bind(db::id(GENERAL))
            .fetch_all(&f.state.db.reader)
            .await
            .unwrap();
        let stamps: Vec<String> = rows.iter().map(|r| r.get("created_at")).collect();
        assert!(stamps.windows(2).all(|w| w[0] <= w[1]), "positions follow commit (time) order: {stamps:?}");
        // The publisher hints every outbox row once and marks it published (test fixtures
        // run no background publisher).
        assert_eq!(publish_pending(&f.state).await.unwrap(), 12);
        assert_eq!(publish_pending(&f.state).await.unwrap(), 0);
        let pending: i64 = sqlx::query_scalar("SELECT count(*) FROM realtime_outbox WHERE published_at IS NULL").fetch_one(&f.state.db.reader).await.unwrap();
        assert_eq!(pending, 0);
        let mut hinted = 0;
        while let Ok(hint) = hints.try_recv() {
            if let Hint::Head { stream, resource_id } = hint {
                assert_eq!((stream.as_str(), resource_id), ("channel", GENERAL));
                hinted += 1;
            }
        }
        assert_eq!(hinted, 12);
        // Replay reads the batch in position order from any cursor.
        let mut tx = f.state.db.read().await.unwrap();
        let replay = read_events(&mut tx, "channel", GENERAL, 4, 16).await.unwrap();
        assert!(!replay.resync_required);
        assert_eq!(replay.head, 12);
        let replayed: Vec<String> = replay.events.iter().map(|e| e["position"].as_str().unwrap().to_owned()).collect();
        assert_eq!(replayed, (5..=12).map(|p| p.to_string()).collect::<Vec<_>>());
        assert!(read_events(&mut tx, "channel", GENERAL, 13, 16).await.unwrap().resync_required, "a cursor ahead of the head");
    }

    #[tokio::test]
    async fn sockets_replay_events_whose_hint_was_missed() {
        let f = Fixture::new(&[]).await;
        let admin = f.admin().await;
        let url = serve(&f).await;
        let mut socket = connect(&url, &admin).await;
        subscribe(&mut socket, "channel", GENERAL, "0").await;
        next(&mut socket, |frame| frame["type"] == "subscribed", 5).await;
        emit_unhinted(&f, 3).await;
        // No hint arrives; the 2 s reconcile reads the stream and delivers in order.
        for position in ["1", "2", "3"] {
            let frame = next(&mut socket, |frame| frame["type"] == "event", 5).await;
            assert_eq!(frame["event"]["position"], position);
            assert_eq!(frame["event"]["kind"], "test.event");
            assert_eq!(frame["event"]["resource_id"], GENERAL.to_string());
        }
        // A command over the socket acknowledges and its event follows at the next position.
        let command = json!({"type":"command","id":Uuid::new_v4(),"operation":"chat.send","resource_id":GENERAL,"payload":{"body":"hello"}});
        socket.send(tungstenite::Message::Text(command.to_string().into())).await.unwrap();
        let ack = next(&mut socket, |frame| frame["type"] == "ack", 5).await;
        assert_eq!(ack["result"]["message"]["position"], "4");
        let event = next(&mut socket, |frame| frame["type"] == "event", 5).await;
        assert_eq!(event["event"]["position"], "4");
        assert_eq!(event["event"]["data"]["message"]["body"], "hello");
        // A reconnecting client resumes from its cursor.
        let mut again = connect(&url, &admin).await;
        subscribe(&mut again, "channel", GENERAL, "3").await;
        let event = next(&mut again, |frame| frame["type"] == "event", 5).await;
        assert_eq!(event["event"]["position"], "4");
    }

    #[tokio::test]
    async fn a_cursor_behind_retention_requires_a_resnapshot() {
        let f = Fixture::new(&[]).await;
        let admin = f.admin().await;
        emit_unhinted(&f, 3).await;
        // The first two events are older than the retention window.
        let old = db::ts(db::now() - chrono::Duration::days(RETENTION_DAYS + 1));
        sqlx::query("UPDATE realtime_events SET created_at=$1 WHERE stream='channel' AND position<=2")
            .bind(&old)
            .execute(&f.state.db.writer)
            .await
            .unwrap();
        prune(&f.state.db, db::now()).await.unwrap();
        let floor: i64 = sqlx::query_scalar("SELECT replay_floor FROM realtime_heads WHERE stream='channel' AND resource_id=$1")
            .bind(db::id(GENERAL))
            .fetch_one(&f.state.db.reader)
            .await
            .unwrap();
        assert_eq!(floor, 3);
        let mut tx = f.state.db.read().await.unwrap();
        let expired = read_events(&mut tx, "channel", GENERAL, 0, 16).await.unwrap();
        assert!(expired.resync_required && expired.events.is_empty());
        assert_eq!((expired.head, expired.replay_floor), (3, 3));
        let retained = read_events(&mut tx, "channel", GENERAL, 2, 16).await.unwrap();
        assert!(!retained.resync_required);
        assert_eq!(retained.events.len(), 1);
        tx.commit().await.unwrap();
        // Pruning again removes nothing more.
        prune(&f.state.db, db::now()).await.unwrap();
        let events: i64 = sqlx::query_scalar("SELECT count(*) FROM realtime_events WHERE stream='channel'").fetch_one(&f.state.db.reader).await.unwrap();
        assert_eq!(events, 1);
        // The socket tells the client to reload the channel snapshot.
        let url = serve(&f).await;
        let mut socket = connect(&url, &admin).await;
        subscribe(&mut socket, "channel", GENERAL, "1").await;
        let frame = next(&mut socket, |frame| frame["type"] == "resync_required", 5).await;
        assert_eq!(frame["position"], "3");
        assert_eq!(frame["replay_floor"], "3");
        assert_eq!(frame["snapshot_url"], format!("/api/v3/channels/{GENERAL}"));
    }

    #[test]
    fn presence_leases_expire_and_are_removed_per_connection() {
        let mut presence = Presence::default();
        let key = StreamKey { stream: "channel".into(), resource_id: GENERAL };
        let (alice, bob) = (Uuid::new_v4(), Uuid::new_v4());
        let (alice_tab, alice_other_tab, bob_tab) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let start = Instant::now();
        presence.refresh(alice, alice_tab, std::slice::from_ref(&key), start);
        presence.refresh(alice, alice_other_tab, std::slice::from_ref(&key), start + Duration::from_secs(20));
        let (_, users, truncated) = presence.refresh(bob, bob_tab, std::slice::from_ref(&key), start + Duration::from_secs(30)).remove(0);
        assert!(!truncated);
        let count = |users: &[Value], user: Uuid| users.iter().find(|u| u["user_id"] == user.to_string()).map(|u| u["connections"].as_u64().unwrap());
        assert_eq!(count(&users, alice), Some(2));
        assert_eq!(count(&users, bob), Some(1));
        // Alice's first tab stops renewing: its 45 s lease lapses, her other tab remains.
        let (_, users, _) = presence.refresh(bob, bob_tab, std::slice::from_ref(&key), start + Duration::from_secs(50)).remove(0);
        assert_eq!(count(&users, alice), Some(1));
        // Then her other tab lapses too.
        let (_, users, _) = presence.refresh(bob, bob_tab, std::slice::from_ref(&key), start + Duration::from_secs(70)).remove(0);
        assert_eq!(count(&users, alice), None);
        assert_eq!(count(&users, bob), Some(1));
        // A connection removes only its own lease.
        presence.remove(alice, bob_tab, std::slice::from_ref(&key));
        assert_eq!(presence.leases[&key].len(), 1);
        presence.remove(bob, bob_tab, std::slice::from_ref(&key));
        assert!(presence.leases.is_empty());
        // Sweeping drops leases of connections that vanished.
        presence.refresh(alice, alice_tab, std::slice::from_ref(&key), start);
        presence.sweep(start + Duration::from_secs(44));
        assert_eq!(presence.leases.len(), 1);
        presence.sweep(start + Duration::from_secs(46));
        assert!(presence.leases.is_empty());
    }

    #[tokio::test]
    async fn sockets_share_presence_and_typing() {
        let f = Fixture::new(&[("ALLOWED_EMAIL_DOMAINS", "example.com")]).await;
        let admin = f.admin().await;
        let (_, body, member) = f.sign_in("member@example.com").await;
        let member_id = body["user"]["id"].as_str().unwrap().to_owned();
        let url = serve(&f).await;
        let mut first = connect(&url, &admin).await;
        let mut second = connect(&url, &member.unwrap()).await;
        subscribe(&mut first, "channel", GENERAL, "0").await;
        next(&mut first, |frame| frame["type"] == "subscribed", 5).await;
        // The first connection holds its lease before the second refreshes.
        let alone = next(&mut first, |frame| frame["type"] == "presence", 5).await;
        assert_eq!(alone["users"].as_array().unwrap().len(), 1);
        subscribe(&mut second, "channel", GENERAL, "0").await;
        next(&mut second, |frame| frame["type"] == "subscribed", 5).await;
        let presence = next(&mut second, |frame| frame["type"] == "presence" && frame["users"].as_array().unwrap().len() == 2, 5).await;
        assert_eq!(presence["ttl_seconds"], PRESENCE_TTL);
        let typing = json!({"type":"typing","stream":"channel","resource_id":GENERAL,"data":{"name":"Member"}});
        second.send(tungstenite::Message::Text(typing.to_string().into())).await.unwrap();
        let frame = next(&mut first, |frame| frame["type"] == "ephemeral", 5).await;
        assert_eq!(frame["kind"], "typing");
        assert_eq!(frame["user_id"], member_id);
        assert_eq!(frame["data"]["ttl_seconds"], 6);
    }

    #[tokio::test]
    async fn downgraded_and_revoked_users_are_disconnected() {
        let f = Fixture::new(&[("ALLOWED_EMAIL_DOMAINS", "example.com")]).await;
        let admin = f.admin().await;
        let (_, body, member) = f.sign_in("member@example.com").await;
        let member = member.unwrap();
        let member_id = body["user"]["id"].as_str().unwrap().to_owned();
        let url = serve(&f).await;
        let mut socket = connect(&url, &member).await;
        // Downgrading the member to viewer closes their socket within the 2 s re-check.
        let (status, _, body) = f.call("PATCH", &format!("/api/v3/members/{member_id}"), Auth::Browser(&admin), Some(json!({"role":"viewer"}))).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let closed = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match socket.next().await {
                    Some(Ok(tungstenite::Message::Close(frame))) => return frame.map(|f| u16::from(f.code)),
                    Some(Ok(_)) => {}
                    _ => return None,
                }
            }
        })
        .await
        .expect("socket closed within the deadline");
        assert_eq!(closed, Some(1008));
        // The (still valid) viewer session reconnects; disabling the user closes it again.
        let mut socket = connect(&url, &member).await;
        let (status, _, body) = f.call("PATCH", &format!("/api/v3/members/{member_id}"), Auth::Browser(&admin), Some(json!({"disabled":true}))).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        let closed = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match socket.next().await {
                    Some(Ok(tungstenite::Message::Close(frame))) => return frame.map(|f| u16::from(f.code)),
                    Some(Ok(_)) => {}
                    _ => return None,
                }
            }
        })
        .await
        .expect("socket closed within the deadline");
        assert_eq!(closed, Some(1008));
    }
}
