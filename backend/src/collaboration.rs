//! Instance-wide team chat and task boards. HTTP and WebSocket commands share one durable
//! write transaction: the single SQLite writer (`BEGIN IMMEDIATE`) serializes every command,
//! so revision checks (`expected_version`, `expected_placement_version`), the command receipt
//! and the realtime events all commit together. Reads use one snapshot (`Principal::read`),
//! so a returned `cursor` matches the returned state.
use crate::{
    AppState,
    auth::{ApiError, ApiResult, Principal},
    db::{self, RowExt},
    outbox,
};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, post},
};
use serde::{Deserialize, Serialize, Serializer};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{Row, SqliteConnection, sqlite::SqliteRow};
use uuid::Uuid;

const RANK_STEP: i64 = 1_048_576;
const MESSAGE_SELECT: &str = "SELECT m.id,m.channel_id,m.author_id,m.body,m.reply_to,m.version,m.position,m.created_at,m.edited_at,m.deleted_at,u.display_name AS author_name FROM chat_messages m JOIN users u ON u.id=m.author_id";
const NOTE_SELECT: &str = "SELECT n.id,n.board_id,n.column_id,n.title,n.body,n.color,n.x,n.y,n.width,n.height,n.rank,n.version,n.placement_version,n.assignee_id,n.due_date,n.labels,n.checklist,n.archived,n.created_by,n.created_at,n.updated_at FROM notes n";
/// Board cards: a 160-character body preview and the checklist length instead of the list.
const CARD_SELECT: &str = "SELECT n.id,n.board_id,n.column_id,n.title,substr(n.body,1,160) AS body,n.color,n.x,n.y,n.width,n.height,n.rank,n.version,n.placement_version,n.assignee_id,n.due_date,n.labels,'[]' AS checklist,json_array_length(n.checklist) AS checklist_count,n.archived,n.created_by,n.created_at,n.updated_at FROM notes n";
const CHANNEL_SELECT: &str = "SELECT c.id,c.name,c.created_by,c.created_at,c.is_default,COALESCE(r.position,0) AS read_position,COALESCE((SELECT max(m.position) FROM chat_messages m WHERE m.channel_id=c.id),0) AS last_position,(SELECT count(*) FROM chat_messages m WHERE m.channel_id=c.id AND m.position>COALESCE(r.position,0) AND m.deleted_at IS NULL AND m.author_id<>$1) AS unread_count FROM channels c LEFT JOIN chat_read_positions r ON r.channel_id=c.id AND r.user_id=$1";
const BOARD_SELECT: &str = "SELECT id,name,version,created_by,created_at FROM boards";
const COLUMN_SELECT: &str = "SELECT id,board_id,name,rank,version FROM board_columns";
const COMMENT_SELECT: &str = "SELECT c.id,c.note_id,c.author_id,c.body,c.created_at,u.display_name AS author_name FROM note_comments c JOIN users u ON u.id=c.author_id";

/// Positions, ranks and counters are decimal strings in JSON (never floats).
fn decimal<S: Serializer>(value: &i64, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.collect_str(value)
}

// ── response shapes (the JSON field names clients read) ───────────────────────

#[derive(Debug, Clone, Serialize)]
pub struct Channel {
    pub id: Uuid,
    pub name: String,
    pub created_by: Option<Uuid>,
    pub created_at: String,
    pub is_default: bool,
    #[serde(serialize_with = "decimal")]
    pub read_position: i64,
    #[serde(serialize_with = "decimal")]
    pub last_position: i64,
    #[serde(serialize_with = "decimal")]
    pub unread_count: i64,
}
impl Channel {
    fn from_row(row: &SqliteRow) -> sqlx::Result<Self> {
        Ok(Self {
            id: row.uuid("id")?,
            name: row.try_get("name")?,
            created_by: row.opt_uuid("created_by")?,
            created_at: row.try_get("created_at")?,
            is_default: row.try_get("is_default")?,
            read_position: row.try_get("read_position")?,
            last_position: row.try_get("last_position")?,
            unread_count: row.try_get("unread_count")?,
        })
    }
}
#[derive(Debug, Clone, Serialize)]
pub struct ChatMessage {
    pub id: Uuid,
    pub channel_id: Uuid,
    pub author_id: Uuid,
    pub author_name: String,
    pub body: String,
    pub reply_to: Option<Uuid>,
    pub version: i64,
    #[serde(serialize_with = "decimal")]
    pub position: i64,
    pub created_at: String,
    pub edited_at: Option<String>,
    pub deleted_at: Option<String>,
}
impl ChatMessage {
    fn from_row(row: &SqliteRow) -> sqlx::Result<Self> {
        Ok(Self {
            id: row.uuid("id")?,
            channel_id: row.uuid("channel_id")?,
            author_id: row.uuid("author_id")?,
            author_name: row.try_get("author_name")?,
            body: row.try_get("body")?,
            reply_to: row.opt_uuid("reply_to")?,
            version: row.try_get("version")?,
            position: row.try_get("position")?,
            created_at: row.try_get("created_at")?,
            edited_at: row.try_get("edited_at")?,
            deleted_at: row.try_get("deleted_at")?,
        })
    }
}
#[derive(Debug, Clone, Serialize)]
pub struct Board {
    pub id: Uuid,
    pub name: String,
    pub version: i64,
    pub created_by: Uuid,
    pub created_at: String,
}
impl Board {
    fn from_row(row: &SqliteRow) -> sqlx::Result<Self> {
        Ok(Self {
            id: row.uuid("id")?,
            name: row.try_get("name")?,
            version: row.try_get("version")?,
            created_by: row.uuid("created_by")?,
            created_at: row.try_get("created_at")?,
        })
    }
}
#[derive(Debug, Clone, Serialize)]
pub struct Column {
    pub id: Uuid,
    pub board_id: Uuid,
    pub name: String,
    #[serde(serialize_with = "decimal")]
    pub rank: i64,
    pub version: i64,
}
impl Column {
    fn from_row(row: &SqliteRow) -> sqlx::Result<Self> {
        Ok(Self {
            id: row.uuid("id")?,
            board_id: row.uuid("board_id")?,
            name: row.try_get("name")?,
            rank: row.try_get("rank")?,
            version: row.try_get("version")?,
        })
    }
}
#[derive(Debug, Clone, Serialize)]
pub struct Note {
    pub id: Uuid,
    pub board_id: Uuid,
    pub column_id: Uuid,
    pub title: String,
    pub body: String,
    pub color: String,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    #[serde(serialize_with = "decimal")]
    pub rank: i64,
    pub version: i64,
    pub placement_version: i64,
    pub assignee_id: Option<Uuid>,
    pub due_date: Option<String>,
    pub labels: Value,
    pub checklist: Value,
    pub archived: bool,
    pub created_by: Uuid,
    pub created_at: String,
    pub updated_at: String,
    /// Board cards only: the full checklist length (the card carries an empty checklist).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub checklist_count: Option<i64>,
    /// Board cards only: the body is a 160-character preview.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<bool>,
}
impl Note {
    fn from_row(row: &SqliteRow) -> sqlx::Result<Self> {
        Ok(Self {
            id: row.uuid("id")?,
            board_id: row.uuid("board_id")?,
            column_id: row.uuid("column_id")?,
            title: row.try_get("title")?,
            body: row.try_get("body")?,
            color: row.try_get("color")?,
            x: row.try_get("x")?,
            y: row.try_get("y")?,
            width: row.try_get("width")?,
            height: row.try_get("height")?,
            rank: row.try_get("rank")?,
            version: row.try_get("version")?,
            placement_version: row.try_get("placement_version")?,
            assignee_id: row.opt_uuid("assignee_id")?,
            due_date: row.try_get("due_date")?,
            labels: row.try_get("labels")?,
            checklist: row.try_get("checklist")?,
            archived: row.try_get("archived")?,
            created_by: row.uuid("created_by")?,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
            checklist_count: None,
            summary: None,
        })
    }
    /// A board card read with `CARD_SELECT`.
    fn card_from_row(row: &SqliteRow) -> sqlx::Result<Self> {
        let mut note = Self::from_row(row)?;
        note.checklist_count = Some(row.try_get("checklist_count")?);
        note.summary = Some(true);
        Ok(note)
    }
}
#[derive(Debug, Clone, Serialize)]
pub struct Comment {
    pub id: Uuid,
    pub note_id: Uuid,
    pub author_id: Uuid,
    pub author_name: String,
    pub body: String,
    pub created_at: String,
}
impl Comment {
    fn from_row(row: &SqliteRow) -> sqlx::Result<Self> {
        Ok(Self {
            id: row.uuid("id")?,
            note_id: row.uuid("note_id")?,
            author_id: row.uuid("author_id")?,
            author_name: row.try_get("author_name")?,
            body: row.try_get("body")?,
            created_at: row.try_get("created_at")?,
        })
    }
}
#[derive(Debug, Clone, Serialize)]
pub struct NoteRevision {
    pub note_id: Uuid,
    pub version: i64,
    pub placement_version: i64,
    pub snapshot: Value,
    pub actor_id: Uuid,
    pub created_at: String,
}
#[derive(Debug, Clone, Serialize)]
pub struct LinkedSession {
    pub id: Uuid,
    pub title: String,
    pub bot_id: Uuid,
    pub created_at: String,
}

// ── requests ──────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Command {
    /// Stable client-generated idempotency key; reuse only for an identical retry.
    pub id: Uuid,
    /// channel.create, chat.send/edit/delete/read, board.create/update, column.create/update/move/delete,
    /// note.create/update/move/archive/comment, or link.create.
    pub operation: String,
    /// The instance (nil UUID) for channel.create/board.create, the channel for chat, the
    /// board for columns, notes and links.
    pub resource_id: Uuid,
    /// Operation-specific fields. Conditional writes require the corresponding expected revision.
    pub payload: Value,
}
#[derive(Default, Deserialize, utoipa::IntoParams)]
struct Page {
    before: Option<String>,
    limit: Option<i64>,
    reply_to: Option<Uuid>,
}
#[derive(Deserialize, utoipa::IntoParams)]
struct Search {
    q: String,
    channel_id: Option<Uuid>,
    before: Option<String>,
    limit: Option<i64>,
}
#[derive(Default, Deserialize, utoipa::IntoParams)]
#[serde(deny_unknown_fields)]
struct DirectoryPage {
    after: Option<Uuid>,
    limit: Option<i64>,
}
#[derive(Default, Deserialize, utoipa::IntoParams)]
struct BoardPage {
    before: Option<Uuid>,
    limit: Option<i64>,
}

#[derive(utoipa::OpenApi)]
#[openapi(
    paths(command, channels, channel, messages, search, boards, board, note, note_revisions),
    components(schemas(Command))
)]
pub struct CollaborationDoc;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/v3/commands", post(command))
        .route("/api/v3/channels", get(channels))
        .route("/api/v3/channels/{id}", get(channel))
        .route("/api/v3/channels/{id}/messages", get(messages))
        .route("/api/v3/chat/search", get(search))
        .route("/api/v3/boards", get(boards))
        .route("/api/v3/boards/{id}", get(board))
        .route("/api/v3/notes/{id}", get(note))
        .route("/api/v3/notes/{id}/revisions", get(note_revisions))
}
#[utoipa::path(post,path="/api/v3/commands",request_body=Command,responses((status=200,body=Value),(status=409,description="Version conflict includes error.current and error.draft; command retries return original receipt")),tag="Chat and boards",security(("cookie"=[]),("bearer"=[])))]
async fn command(State(state): State<AppState>, principal: Principal, Json(cmd): Json<Command>) -> ApiResult<Json<Value>> {
    Ok(Json(execute(&state, &principal, cmd).await?))
}
fn forbidden(message: &str) -> ApiError {
    ApiError::new(StatusCode::FORBIDDEN, "forbidden", message)
}
fn event_store(error: anyhow::Error) -> ApiError {
    tracing::warn!(%error, "realtime event store");
    ApiError::unavailable("event store unavailable")
}

/// Fails with 404 unless the resource of `kind` exists (`instance` is the nil UUID).
async fn exists(c: &mut SqliteConnection, kind: &str, id: Uuid) -> ApiResult<()> {
    let table = match kind {
        "instance" if id == db::INSTANCE => return Ok(()),
        "instance" => return Err(ApiError::not_found()),
        "bot" => "bots",
        "channel" => "channels",
        "board" => "boards",
        "session" => "sessions",
        "note" => "notes",
        _ => return Err(ApiError::bad("invalid resource stream")),
    };
    let found: bool = sqlx::query_scalar(&format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE id=$1)"))
        .bind(db::id(id))
        .fetch_one(&mut *c)
        .await?;
    if found { Ok(()) } else { Err(ApiError::not_found()) }
}
/// Every enabled user may read every stream; the principal is re-verified in the snapshot.
pub async fn authorize_stream(state: &AppState, principal: &Principal, stream: &str, id: Uuid) -> ApiResult<()> {
    let mut tx = principal.read(state).await?;
    exists(&mut tx, stream, id).await?;
    tx.commit().await?;
    Ok(())
}
/// `exists` on an open connection (the realtime replay snapshot).
pub(crate) async fn stream_exists(c: &mut SqliteConnection, stream: &str, id: Uuid) -> ApiResult<()> {
    exists(c, stream, id).await
}
async fn head(c: &mut SqliteConnection, stream: &str, id: Uuid) -> ApiResult<i64> {
    outbox::head(c, stream, id).await.map_err(event_store)
}
async fn message_value(c: &mut SqliteConnection, id: Uuid) -> ApiResult<ChatMessage> {
    let row = sqlx::query(&format!("{MESSAGE_SELECT} WHERE m.id=$1"))
        .bind(db::id(id))
        .fetch_optional(&mut *c)
        .await?
        .ok_or_else(ApiError::not_found)?;
    Ok(ChatMessage::from_row(&row)?)
}
async fn note_value(c: &mut SqliteConnection, id: Uuid) -> ApiResult<Note> {
    let row = sqlx::query(&format!("{NOTE_SELECT} WHERE n.id=$1"))
        .bind(db::id(id))
        .fetch_optional(&mut *c)
        .await?
        .ok_or_else(ApiError::not_found)?;
    Ok(Note::from_row(&row)?)
}
async fn column_value(c: &mut SqliteConnection, id: Uuid) -> ApiResult<Column> {
    let row = sqlx::query(&format!("{COLUMN_SELECT} WHERE id=$1"))
        .bind(db::id(id))
        .fetch_optional(&mut *c)
        .await?
        .ok_or_else(ApiError::not_found)?;
    Ok(Column::from_row(&row)?)
}
async fn board_value(c: &mut SqliteConnection, id: Uuid) -> ApiResult<Board> {
    let row = sqlx::query(&format!("{BOARD_SELECT} WHERE id=$1"))
        .bind(db::id(id))
        .fetch_optional(&mut *c)
        .await?
        .ok_or_else(ApiError::not_found)?;
    Ok(Board::from_row(&row)?)
}
async fn board_columns(c: &mut SqliteConnection, board: Uuid) -> ApiResult<Vec<Column>> {
    let rows = sqlx::query(&format!("{COLUMN_SELECT} WHERE board_id=$1 ORDER BY rank,id"))
        .bind(db::id(board))
        .fetch_all(&mut *c)
        .await?;
    Ok(rows.iter().map(Column::from_row).collect::<sqlx::Result<_>>()?)
}
async fn channel_value(c: &mut SqliteConnection, p: &Principal, id: Uuid) -> ApiResult<Channel> {
    let row = sqlx::query(&format!("{CHANNEL_SELECT} WHERE c.id=$2"))
        .bind(db::id(p.user_id))
        .bind(db::id(id))
        .fetch_optional(&mut *c)
        .await?
        .ok_or_else(ApiError::not_found)?;
    Ok(Channel::from_row(&row)?)
}

#[utoipa::path(get,path="/api/v3/channels",params(DirectoryPage),responses((status=200,body=Value)),tag="Chat and boards",security(("cookie"=[]),("bearer"=[])))]
async fn channels(State(state): State<AppState>, p: Principal, Query(page): Query<DirectoryPage>) -> ApiResult<Json<Value>> {
    let mut tx = p.read(&state).await?;
    // One snapshot gives directory entries and unread counters together.
    let limit = page.limit.unwrap_or(50).clamp(1, 100);
    let rows = sqlx::query(&format!("{CHANNEL_SELECT} WHERE ($2 IS NULL OR (c.created_at,c.id)>(SELECT created_at,id FROM channels WHERE id=$2)) ORDER BY c.created_at,c.id LIMIT $3"))
        .bind(db::id(p.user_id))
        .bind(db::opt_id(page.after))
        .bind(limit + 1)
        .fetch_all(&mut *tx)
        .await?;
    let mut values = rows.iter().map(Channel::from_row).collect::<sqlx::Result<Vec<_>>>()?;
    let has_more = values.len() > limit as usize;
    values.truncate(limit as usize);
    let next_after = if has_more { values.last().map(|v| v.id) } else { None };
    tx.commit().await?;
    Ok(Json(json!({"channels":values,"has_more":has_more,"next_after":next_after})))
}
fn page_values(page: &Page) -> ApiResult<(Option<i64>, i64)> {
    let before = page
        .before
        .as_deref()
        .map(|s| s.parse::<i64>().map_err(|_| ApiError::bad("before must be a decimal position")))
        .transpose()?;
    if before.is_some_and(|v| v < 0) {
        return Err(ApiError::bad("before must be nonnegative"));
    }
    Ok((before, page.limit.unwrap_or(50).clamp(1, 100)))
}
async fn message_page(c: &mut SqliteConnection, id: Uuid, page: &Page) -> ApiResult<Value> {
    exists(c, "channel", id).await?;
    let (before, limit) = page_values(page)?;
    let rows = sqlx::query(&format!("{MESSAGE_SELECT} WHERE m.channel_id=$1 AND ($2 IS NULL OR m.position<$2) AND ($3 IS NULL OR m.reply_to=$3 OR m.id=$3) ORDER BY m.position DESC LIMIT $4"))
        .bind(db::id(id))
        .bind(before)
        .bind(db::opt_id(page.reply_to))
        .bind(limit + 1)
        .fetch_all(&mut *c)
        .await?;
    let mut values = rows.iter().map(ChatMessage::from_row).collect::<sqlx::Result<Vec<_>>>()?;
    let has_more = values.len() > limit as usize;
    values.truncate(limit as usize);
    values.reverse();
    let next_before = if has_more { values.first().map(|m| m.position.to_string()) } else { None };
    let cursor = head(c, "channel", id).await?.to_string();
    Ok(json!({"messages":values,"cursor":cursor,"has_more":has_more,"next_before":next_before}))
}
#[utoipa::path(get,path="/api/v3/channels/{id}",params(("id"=Uuid,Path)),responses((status=200,body=Value)),tag="Chat and boards",security(("cookie"=[]),("bearer"=[])))]
async fn channel(State(state): State<AppState>, p: Principal, Path(id): Path<Uuid>) -> ApiResult<Json<Value>> {
    let mut tx = p.read(&state).await?;
    let ch = channel_value(&mut tx, &p, id).await?;
    let mut value = message_page(&mut tx, id, &Page::default()).await?;
    value["channel"] = json!(ch);
    tx.commit().await?;
    Ok(Json(value))
}
#[utoipa::path(get,path="/api/v3/channels/{id}/messages",params(("id"=Uuid,Path),Page),responses((status=200,body=Value)),tag="Chat and boards",security(("cookie"=[]),("bearer"=[])))]
async fn messages(State(state): State<AppState>, p: Principal, Path(id): Path<Uuid>, Query(page): Query<Page>) -> ApiResult<Json<Value>> {
    let mut tx = p.read(&state).await?;
    let value = message_page(&mut tx, id, &page).await?;
    tx.commit().await?;
    Ok(Json(value))
}
/// Full-text search over live messages (FTS5; deleted messages are excluded), newest first.
pub async fn search_messages(
    c: &mut SqliteConnection,
    q: &str,
    channel_id: Option<Uuid>,
    before: Option<Uuid>,
    limit: i64,
) -> ApiResult<Vec<ChatMessage>> {
    if q.trim().is_empty() || q.len() > 500 {
        return Err(ApiError::bad("search must contain 1 to 500 bytes"));
    }
    let query = db::fts_query(q).ok_or_else(|| ApiError::bad("search must contain 1 to 500 bytes"))?;
    if let Some(id) = channel_id {
        exists(c, "channel", id).await?;
    }
    let rows = sqlx::query("SELECT m.id,m.channel_id,m.author_id,m.body,m.reply_to,m.version,m.position,m.created_at,m.edited_at,m.deleted_at,u.display_name AS author_name FROM chat_messages_fts f JOIN chat_messages m ON m.seq=f.rowid JOIN users u ON u.id=m.author_id WHERE chat_messages_fts MATCH $1 AND m.deleted_at IS NULL AND ($2 IS NULL OR m.channel_id=$2) AND ($3 IS NULL OR (m.created_at,m.id)<(SELECT created_at,id FROM chat_messages WHERE id=$3)) ORDER BY m.created_at DESC,m.id DESC LIMIT $4")
        .bind(query)
        .bind(db::opt_id(channel_id))
        .bind(db::opt_id(before))
        .bind(limit.clamp(1, 100))
        .fetch_all(&mut *c)
        .await?;
    Ok(rows.iter().map(ChatMessage::from_row).collect::<sqlx::Result<_>>()?)
}
#[utoipa::path(get,path="/api/v3/chat/search",params(Search),responses((status=200,body=Value)),tag="Chat and boards",security(("cookie"=[]),("bearer"=[])))]
async fn search(State(state): State<AppState>, p: Principal, Query(query): Query<Search>) -> ApiResult<Json<Value>> {
    let before = query
        .before
        .as_deref()
        .map(|s| s.parse::<Uuid>().map_err(|_| ApiError::bad("search before must be a message UUID")))
        .transpose()?;
    let mut tx = p.read(&state).await?;
    let values = search_messages(&mut tx, &query.q, query.channel_id, before, query.limit.unwrap_or(50)).await?;
    tx.commit().await?;
    Ok(Json(json!(values)))
}
#[utoipa::path(get,path="/api/v3/boards",params(DirectoryPage),responses((status=200,body=Value)),tag="Chat and boards",security(("cookie"=[]),("bearer"=[])))]
async fn boards(State(state): State<AppState>, p: Principal, Query(page): Query<DirectoryPage>) -> ApiResult<Json<Value>> {
    let mut tx = p.read(&state).await?;
    let limit = page.limit.unwrap_or(50).clamp(1, 100);
    let rows = sqlx::query(&format!("{BOARD_SELECT} WHERE ($1 IS NULL OR (created_at,id)>(SELECT created_at,id FROM boards WHERE id=$1)) ORDER BY created_at,id LIMIT $2"))
        .bind(db::opt_id(page.after))
        .bind(limit + 1)
        .fetch_all(&mut *tx)
        .await?;
    let mut values = rows.iter().map(Board::from_row).collect::<sqlx::Result<Vec<_>>>()?;
    let has_more = values.len() > limit as usize;
    values.truncate(limit as usize);
    let next_after = if has_more { values.last().map(|v| v.id) } else { None };
    tx.commit().await?;
    Ok(Json(json!({"boards":values,"has_more":has_more,"next_after":next_after})))
}
#[utoipa::path(get,path="/api/v3/boards/{id}",params(("id"=Uuid,Path),BoardPage),responses((status=200,body=Value)),tag="Chat and boards",security(("cookie"=[]),("bearer"=[])))]
async fn board(State(state): State<AppState>, p: Principal, Path(id): Path<Uuid>, Query(page): Query<BoardPage>) -> ApiResult<Json<Value>> {
    let mut tx = p.read(&state).await?;
    let board = board_value(&mut tx, id).await?;
    let columns = board_columns(&mut tx, id).await?;
    let limit = page.limit.unwrap_or(100).clamp(1, 200);
    // Cards carry only a short preview; full Markdown and checklists are fetched on demand.
    // Immutable creation order keeps a concurrent rank change from skipping a later page.
    let rows = sqlx::query(&format!("{CARD_SELECT} WHERE n.board_id=$1 AND ($2 IS NULL OR (n.created_at,n.id)<(SELECT created_at,id FROM notes WHERE board_id=$1 AND id=$2)) ORDER BY n.created_at DESC,n.id DESC LIMIT $3"))
        .bind(db::id(id))
        .bind(db::opt_id(page.before))
        .bind(limit + 1)
        .fetch_all(&mut *tx)
        .await?;
    let mut notes = rows.iter().map(Note::card_from_row).collect::<sqlx::Result<Vec<_>>>()?;
    let has_more = notes.len() > limit as usize;
    notes.truncate(limit as usize);
    let next_before = if has_more { notes.last().map(|n| n.id) } else { None };
    let cursor = head(&mut tx, "board", id).await?.to_string();
    tx.commit().await?;
    Ok(Json(json!({"board":board,"columns":columns,"notes":notes,"cursor":cursor,"has_more":has_more,"next_before":next_before})))
}
#[utoipa::path(get,path="/api/v3/notes/{id}",params(("id"=Uuid,Path)),responses((status=200,body=Value)),tag="Chat and boards",security(("cookie"=[]),("bearer"=[])))]
async fn note(State(state): State<AppState>, p: Principal, Path(id): Path<Uuid>) -> ApiResult<Json<Value>> {
    let mut tx = p.read(&state).await?;
    let note = note_value(&mut tx, id).await?;
    let comments = sqlx::query(&format!("{COMMENT_SELECT} WHERE c.note_id=$1 ORDER BY c.created_at,c.id"))
        .bind(db::id(id))
        .fetch_all(&mut *tx)
        .await?
        .iter()
        .map(Comment::from_row)
        .collect::<sqlx::Result<Vec<_>>>()?;
    let linked_messages = sqlx::query(&format!("{MESSAGE_SELECT} JOIN chat_note_links l ON l.chat_message_id=m.id WHERE l.note_id=$1 ORDER BY m.created_at,m.id"))
        .bind(db::id(id))
        .fetch_all(&mut *tx)
        .await?
        .iter()
        .map(ChatMessage::from_row)
        .collect::<sqlx::Result<Vec<_>>>()?;
    let sessions = sqlx::query("SELECT s.id,s.title,s.bot_id,s.created_at FROM sessions s JOIN note_session_links l ON l.session_id=s.id WHERE l.note_id=$1 ORDER BY s.created_at,s.id")
        .bind(db::id(id))
        .fetch_all(&mut *tx)
        .await?
        .iter()
        .map(|row| {
            Ok(LinkedSession {
                id: row.uuid("id")?,
                title: row.try_get("title")?,
                bot_id: row.uuid("bot_id")?,
                created_at: row.try_get("created_at")?,
            })
        })
        .collect::<sqlx::Result<Vec<_>>>()?;
    // This cursor covers note state, comments and link membership. Linked chat/session
    // bodies and titles are reference enrichment governed by their own streams.
    let cursor = head(&mut tx, "board", note.board_id).await?.to_string();
    tx.commit().await?;
    Ok(Json(json!({"note":note,"comments":comments,"links":{"messages":linked_messages,"sessions":sessions},"cursor":cursor})))
}
#[utoipa::path(get,path="/api/v3/notes/{id}/revisions",params(("id"=Uuid,Path)),responses((status=200,body=Value)),tag="Chat and boards",security(("cookie"=[]),("bearer"=[])))]
async fn note_revisions(State(state): State<AppState>, p: Principal, Path(id): Path<Uuid>) -> ApiResult<Json<Value>> {
    let mut tx = p.read(&state).await?;
    exists(&mut tx, "note", id).await?;
    let values = sqlx::query("SELECT note_id,version,placement_version,snapshot,actor_id,created_at FROM note_revisions WHERE note_id=$1 ORDER BY created_at DESC,version DESC,placement_version DESC LIMIT 100")
        .bind(db::id(id))
        .fetch_all(&mut *tx)
        .await?
        .iter()
        .map(|row| {
            Ok(NoteRevision {
                note_id: row.uuid("note_id")?,
                version: row.try_get("version")?,
                placement_version: row.try_get("placement_version")?,
                snapshot: row.try_get("snapshot")?,
                actor_id: row.uuid("actor_id")?,
                created_at: row.try_get("created_at")?,
            })
        })
        .collect::<sqlx::Result<Vec<_>>>()?;
    tx.commit().await?;
    Ok(Json(json!(values)))
}

// ── commands ──────────────────────────────────────────────────────────────────

fn text<'a>(value: &'a Value, key: &str, max: usize) -> ApiResult<&'a str> {
    let s = value
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::bad(format!("{key} must be text")))?;
    if s.trim().is_empty() || s.chars().count() > max {
        return Err(ApiError::bad(format!("{key} must contain 1 to {max} characters")));
    }
    Ok(s)
}
fn uuid(value: &Value, key: &str) -> ApiResult<Uuid> {
    value
        .get(key)
        .and_then(Value::as_str)
        .and_then(|v| v.parse().ok())
        .ok_or_else(|| ApiError::bad(format!("{key} must be a UUID")))
}
fn optional_uuid(value: &Value, key: &str) -> ApiResult<Option<Uuid>> {
    match value.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(_) => uuid(value, key).map(Some),
    }
}
fn optional_text<'a>(body: &'a Value, key: &str, fallback: &'a str, max: usize) -> ApiResult<&'a str> {
    match body.get(key) {
        None => Ok(fallback),
        Some(Value::String(s)) if s.chars().count() <= max => Ok(s),
        _ => Err(ApiError::bad(format!("{key} must be text with at most {max} characters"))),
    }
}
fn expected(value: &Value, key: &str) -> ApiResult<i64> {
    value
        .get(key)
        .and_then(Value::as_i64)
        .filter(|v| *v > 0)
        .ok_or_else(|| ApiError::bad(format!("{key} must be a positive revision")))
}
/// Compare-and-set: the payload's `expected_key` must equal the current revision; a
/// mismatch is a 409 carrying the current state and the draft.
fn cas(current_revision: i64, current: &impl Serialize, payload: &Value, expected_key: &str) -> ApiResult<()> {
    if current_revision != expected(payload, expected_key)? {
        return Err(ApiError::conflict_data(
            "resource changed; compare the current state with your draft",
            serde_json::to_value(current)?,
            payload.clone(),
        ));
    }
    Ok(())
}
fn coordinate(value: &Value, key: &str, fallback: f64, min: f64, max: f64) -> ApiResult<f64> {
    match value.get(key) {
        None => Ok(fallback),
        Some(v) => v
            .as_f64()
            .filter(|v| v.is_finite() && *v >= min && *v <= max)
            .ok_or_else(|| ApiError::bad(format!("{key} must be finite and between {min} and {max}"))),
    }
}
async fn revision(c: &mut SqliteConnection, p: &Principal, current: &Note, stamp: &str) -> ApiResult<()> {
    sqlx::query("INSERT INTO note_revisions(note_id,version,placement_version,snapshot,actor_id,created_at) VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT DO NOTHING")
        .bind(db::id(current.id))
        .bind(current.version)
        .bind(current.placement_version)
        .bind(serde_json::to_value(current)?)
        .bind(db::id(p.user_id))
        .bind(stamp)
        .execute(&mut *c)
        .await?;
    Ok(())
}
async fn emit(c: &mut SqliteConnection, stream: &str, id: Uuid, kind: &str, data: Value) -> ApiResult<Value> {
    outbox::emit(c, stream, id, kind, data).await.map_err(event_store)
}
// Receipts acknowledge the entity once. Durable envelopes are replayed independently;
// embedding their payloads again can turn a valid entity into an oversized WS ACK.
fn event_reference(mut event: Value) -> Value {
    if let Some(envelope) = event.as_object_mut() {
        envelope.remove("data");
    }
    event
}
/// Emits the resource event plus the instance activity event; returns the command result.
async fn event_result(
    c: &mut SqliteConnection,
    p: &Principal,
    cmd: &Command,
    stream: &str,
    resource: Uuid,
    kind: &str,
    mut result: Value,
) -> ApiResult<Value> {
    result["command_id"] = json!(cmd.id);
    result["actor_id"] = json!(p.user_id);
    let event = emit(c, stream, resource, kind, result.clone()).await?;
    let activity = emit(
        c,
        "instance",
        db::INSTANCE,
        "instance.activity",
        json!({"action":cmd.operation,"actor_id":p.user_id,"resource_id":resource,"data":result}),
    )
    .await?;
    result["events"] = json!([event_reference(event), event_reference(activity)]);
    Ok(result)
}

/// Runs one command in one write transaction. The first result for (actor, command id) is
/// stored as a receipt bound to the request digest: an identical retry returns it again,
/// a different request under the same id is a conflict.
pub async fn execute(state: &AppState, p: &Principal, cmd: Command) -> ApiResult<Value> {
    if !cmd.payload.is_object() || serde_json::to_vec(&cmd.payload)?.len() > 96_000 {
        return Err(ApiError::bad("command payload must be an object of at most 96000 bytes"));
    }
    if cmd.operation != "chat.read" {
        p.control()?;
    }
    let digest = hex::encode(Sha256::digest(serde_json::to_vec(
        &json!({"operation":cmd.operation,"resource_id":cmd.resource_id,"payload":cmd.payload}),
    )?));
    // The writer serializes commands: the receipt check, the revision checks and the
    // writes below cannot interleave with another command.
    let mut tx = p.write(state).await?;
    if let Some(row) = sqlx::query("SELECT request_digest,result FROM command_receipts WHERE actor_id=$1 AND command_id=$2")
        .bind(db::id(p.user_id))
        .bind(db::id(cmd.id))
        .fetch_optional(&mut *tx)
        .await?
    {
        if row.try_get::<String, _>("request_digest")? != digest {
            return Err(ApiError::conflict("command ID was already used with a different request"));
        }
        let result: Value = row.try_get("result")?;
        tx.commit().await?;
        return Ok(result);
    }
    let stamp = db::ts(db::now());
    let result = apply(&mut tx, p, &cmd, &stamp).await?;
    sqlx::query("INSERT INTO command_receipts(actor_id,command_id,request_digest,result,created_at) VALUES($1,$2,$3,$4,$5)")
        .bind(db::id(p.user_id))
        .bind(db::id(cmd.id))
        .bind(&digest)
        .bind(&result)
        .bind(&stamp)
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO collaboration_audit(id,actor_id,credential_id,action,resource_id,data,created_at) VALUES($1,$2,$3,$4,$5,$6,$7)")
        .bind(db::id(Uuid::new_v4()))
        .bind(db::id(p.user_id))
        .bind(db::id(p.credential_id))
        .bind(&cmd.operation)
        .bind(db::id(cmd.resource_id))
        .bind(json!({"command_id":cmd.id}))
        .bind(&stamp)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(result)
}

async fn apply(c: &mut SqliteConnection, p: &Principal, cmd: &Command, stamp: &str) -> ApiResult<Value> {
    let body = &cmd.payload;
    let resource = cmd.resource_id;
    match cmd.operation.as_str() {
        "channel.create" => {
            exists(c, "instance", resource).await?;
            let name = text(body, "name", 100)?;
            let id = Uuid::new_v4();
            sqlx::query("INSERT INTO channels(id,name,created_by,created_at) VALUES($1,$2,$3,$4)")
                .bind(db::id(id))
                .bind(name)
                .bind(db::id(p.user_id))
                .bind(stamp)
                .execute(&mut *c)
                .await?;
            let value = channel_value(c, p, id).await?;
            event_result(c, p, cmd, "instance", db::INSTANCE, "instance.channel_created", json!({"channel":value})).await
        }
        "chat.send" => {
            exists(c, "channel", resource).await?;
            let message_body = text(body, "body", 32000)?;
            let reply = optional_uuid(body, "reply_to")?;
            if let Some(reply) = reply
                && message_value(c, reply).await?.channel_id != resource
            {
                return Err(ApiError::not_found());
            }
            let id = Uuid::new_v4();
            // The message position is the channel position of its creation event.
            let position = head(c, "channel", resource)
                .await?
                .checked_add(1)
                .ok_or_else(|| ApiError::conflict("channel position exhausted"))?;
            sqlx::query("INSERT INTO chat_messages(id,channel_id,author_id,body,reply_to,position,created_at) VALUES($1,$2,$3,$4,$5,$6,$7)")
                .bind(db::id(id))
                .bind(db::id(resource))
                .bind(db::id(p.user_id))
                .bind(message_body)
                .bind(db::opt_id(reply))
                .bind(position)
                .bind(stamp)
                .execute(&mut *c)
                .await?;
            let value = message_value(c, id).await?;
            event_result(c, p, cmd, "channel", resource, "chat.message_created", json!({"message":value})).await
        }
        "chat.edit" | "chat.delete" => {
            exists(c, "channel", resource).await?;
            let id = uuid(body, "message_id")?;
            let current = message_value(c, id).await?;
            if current.channel_id != resource {
                return Err(ApiError::not_found());
            }
            let author = current.author_id;
            if author != p.user_id && p.role != "admin" {
                return Err(forbidden("only the author or an administrator can edit this message"));
            }
            cas(current.version, &current, body, "expected_version")?;
            if current.deleted_at.is_some() {
                return Err(ApiError::conflict_data("message was deleted", serde_json::to_value(&current)?, body.clone()));
            }
            let deleting = cmd.operation == "chat.delete";
            let new_body = if deleting { "" } else { text(body, "body", 32000)? };
            sqlx::query("INSERT INTO chat_message_revisions(message_id,version,body,actor_id,created_at) SELECT id,version,body,$2,$3 FROM chat_messages WHERE id=$1")
                .bind(db::id(id))
                .bind(db::id(p.user_id))
                .bind(stamp)
                .execute(&mut *c)
                .await?;
            sqlx::query("UPDATE chat_messages SET body=$2,version=version+1,edited_at=$3,deleted_at=CASE WHEN $4 THEN $3 ELSE NULL END WHERE id=$1")
                .bind(db::id(id))
                .bind(new_body)
                .bind(stamp)
                .bind(deleting)
                .execute(&mut *c)
                .await?;
            let value = message_value(c, id).await?;
            let kind = if deleting { "chat.message_deleted" } else { "chat.message_updated" };
            let moderated_by = (author != p.user_id).then_some(p.user_id);
            event_result(c, p, cmd, "channel", resource, kind, json!({"message":value,"moderated_by":moderated_by})).await
        }
        "chat.read" => {
            exists(c, "channel", resource).await?;
            let requested = match body.get("position") {
                Some(Value::String(s)) => s.parse::<i64>().ok(),
                Some(v) => v.as_i64(),
                None => None,
            }
            .filter(|v| *v >= 0)
            .ok_or_else(|| ApiError::bad("position must be a nonnegative decimal integer"))?;
            if requested > head(c, "channel", resource).await? {
                return Err(ApiError::bad("read position exceeds channel head"));
            }
            let position: i64 = sqlx::query_scalar("INSERT INTO chat_read_positions(channel_id,user_id,position,updated_at) VALUES($1,$2,$3,$4) ON CONFLICT(channel_id,user_id) DO UPDATE SET position=max(chat_read_positions.position,excluded.position),updated_at=excluded.updated_at RETURNING position")
                .bind(db::id(resource))
                .bind(db::id(p.user_id))
                .bind(requested)
                .bind(stamp)
                .fetch_one(&mut *c)
                .await?;
            let value = json!({"channel_id":resource,"user_id":p.user_id,"position":position.to_string()});
            // Read cursors are actor-private state, never shared replay or unread activity.
            Ok(json!({"read_position":value,"command_id":cmd.id,"actor_id":p.user_id,"events":[]}))
        }
        "board.create" => {
            exists(c, "instance", resource).await?;
            let id = Uuid::new_v4();
            sqlx::query("INSERT INTO boards(id,name,created_by,created_at) VALUES($1,$2,$3,$4)")
                .bind(db::id(id))
                .bind(text(body, "name", 100)?)
                .bind(db::id(p.user_id))
                .bind(stamp)
                .execute(&mut *c)
                .await?;
            for (index, name) in ["Backlog", "Ready", "In Progress", "Review", "Done"].into_iter().enumerate() {
                sqlx::query("INSERT INTO board_columns(id,board_id,name,rank) VALUES($1,$2,$3,$4)")
                    .bind(db::id(Uuid::new_v4()))
                    .bind(db::id(id))
                    .bind(name)
                    .bind((index as i64 + 1) * RANK_STEP)
                    .execute(&mut *c)
                    .await?;
            }
            let value = board_value(c, id).await?;
            let columns = board_columns(c, id).await?;
            event_result(c, p, cmd, "board", id, "board.created", json!({"board":value,"columns":columns})).await
        }
        "board.update" => {
            let current = board_value(c, resource).await?;
            cas(current.version, &current, body, "expected_version")?;
            let row = sqlx::query("UPDATE boards SET name=$2,version=version+1 WHERE id=$1 RETURNING id,name,version,created_by,created_at")
                .bind(db::id(resource))
                .bind(text(body, "name", 100)?)
                .fetch_one(&mut *c)
                .await?;
            let value = Board::from_row(&row)?;
            event_result(c, p, cmd, "board", resource, "board.updated", json!({"board":value})).await
        }
        "column.create" => {
            exists(c, "board", resource).await?;
            let count: i64 = sqlx::query_scalar("SELECT count(*) FROM board_columns WHERE board_id=$1")
                .bind(db::id(resource))
                .fetch_one(&mut *c)
                .await?;
            if count >= 100 {
                return Err(ApiError::conflict("a board supports at most 100 columns"));
            }
            let id = Uuid::new_v4();
            let rank = rank_for(c, resource, None, id, body, true).await?;
            sqlx::query("INSERT INTO board_columns(id,board_id,name,rank) VALUES($1,$2,$3,$4)")
                .bind(db::id(id))
                .bind(db::id(resource))
                .bind(text(body, "name", 100)?)
                .bind(rank)
                .execute(&mut *c)
                .await?;
            let value = column_value(c, id).await?;
            event_result(c, p, cmd, "board", resource, "board.column_created", json!({"column":value})).await
        }
        "column.update" | "column.move" | "column.delete" => {
            exists(c, "board", resource).await?;
            let id = uuid(body, "column_id")?;
            let current = column_value(c, id).await?;
            if current.board_id != resource {
                return Err(ApiError::not_found());
            }
            cas(current.version, &current, body, "expected_version")?;
            if cmd.operation == "column.delete" {
                let count: i64 = sqlx::query_scalar("SELECT count(*) FROM board_columns WHERE board_id=$1")
                    .bind(db::id(resource))
                    .fetch_one(&mut *c)
                    .await?;
                if count <= 1 {
                    return Err(ApiError::conflict("a board must retain at least one column"));
                }
                let target = optional_uuid(body, "move_to_column_id")?;
                loop {
                    // Moving removes these rows from the source column; the next bounded
                    // batch therefore starts at the same index without an OFFSET scan.
                    let notes = sqlx::query(&format!("{NOTE_SELECT} WHERE n.board_id=$1 AND n.column_id=$2 ORDER BY n.rank,n.id LIMIT 10"))
                        .bind(db::id(resource))
                        .bind(db::id(id))
                        .fetch_all(&mut *c)
                        .await?
                        .iter()
                        .map(Note::from_row)
                        .collect::<sqlx::Result<Vec<_>>>()?;
                    if notes.is_empty() {
                        break;
                    }
                    let target = target.ok_or_else(|| ApiError::conflict("move_to_column_id is required for a nonempty column"))?;
                    valid_column(c, resource, target).await?;
                    if target == id {
                        return Err(ApiError::bad("destination must be a different column"));
                    }
                    for note in notes {
                        revision(c, p, &note, stamp).await?;
                        let rank = rank_for(c, resource, Some(target), note.id, &json!({}), false).await?;
                        sqlx::query("UPDATE notes SET column_id=$2,rank=$3,placement_version=placement_version+1,updated_at=$4 WHERE id=$1")
                            .bind(db::id(note.id))
                            .bind(db::id(target))
                            .bind(rank)
                            .bind(stamp)
                            .execute(&mut *c)
                            .await?;
                        let moved = note_value(c, note.id).await?;
                        emit(c, "board", resource, "board.note_moved", json!({"note":moved})).await?;
                    }
                }
                sqlx::query("DELETE FROM board_columns WHERE id=$1").bind(db::id(id)).execute(&mut *c).await?;
                return event_result(c, p, cmd, "board", resource, "board.column_deleted", json!({"column":current,"deleted_column_id":id})).await;
            }
            if cmd.operation == "column.update" {
                sqlx::query("UPDATE board_columns SET name=$2,version=version+1 WHERE id=$1")
                    .bind(db::id(id))
                    .bind(text(body, "name", 100)?)
                    .execute(&mut *c)
                    .await?;
            } else {
                let rank = rank_for(c, resource, None, id, body, true).await?;
                sqlx::query("UPDATE board_columns SET rank=$2,version=version+1 WHERE id=$1")
                    .bind(db::id(id))
                    .bind(rank)
                    .execute(&mut *c)
                    .await?;
            }
            let value = column_value(c, id).await?;
            let kind = if cmd.operation == "column.move" { "board.column_moved" } else { "board.column_updated" };
            event_result(c, p, cmd, "board", resource, kind, json!({"column":value})).await
        }
        "note.create" => {
            exists(c, "board", resource).await?;
            let id = Uuid::new_v4();
            let column = match optional_uuid(body, "column_id")? {
                Some(id) => id,
                None => sqlx::query("SELECT id FROM board_columns WHERE board_id=$1 ORDER BY rank,id LIMIT 1")
                    .bind(db::id(resource))
                    .fetch_one(&mut *c)
                    .await?
                    .uuid("id")?,
            };
            valid_column(c, resource, column).await?;
            let title = text(body, "title", 300)?;
            let note_body = optional_text(body, "body", "", 64000)?;
            let color = optional_text(body, "color", "yellow", 32)?;
            if color.trim().is_empty() {
                return Err(ApiError::bad("color cannot be empty"));
            }
            let x = coordinate(body, "x", 0.0, -1_000_000.0, 1_000_000.0)?;
            let y = coordinate(body, "y", 0.0, -1_000_000.0, 1_000_000.0)?;
            let rank = rank_for(c, resource, Some(column), id, body, false).await?;
            sqlx::query("INSERT INTO notes(id,board_id,column_id,title,body,color,x,y,rank,created_by,created_at,updated_at) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$11)")
                .bind(db::id(id))
                .bind(db::id(resource))
                .bind(db::id(column))
                .bind(title)
                .bind(note_body)
                .bind(color)
                .bind(x)
                .bind(y)
                .bind(rank)
                .bind(db::id(p.user_id))
                .bind(stamp)
                .execute(&mut *c)
                .await?;
            let value = note_value(c, id).await?;
            event_result(c, p, cmd, "board", resource, "board.note_created", json!({"note":value})).await
        }
        "note.update" | "note.move" | "note.archive" | "note.comment" | "link.create" => {
            let id = uuid(body, "note_id")?;
            let current = note_value(c, id).await?;
            if current.board_id != resource {
                return Err(ApiError::not_found());
            }
            match cmd.operation.as_str() {
                "note.update" => {
                    cas(current.version, &current, body, "expected_version")?;
                    revision(c, p, &current, stamp).await?;
                    update_note(c, &current, body, stamp).await?;
                    let value = note_value(c, id).await?;
                    event_result(c, p, cmd, "board", resource, "board.note_updated", json!({"note":value})).await
                }
                "note.move" => {
                    cas(current.placement_version, &current, body, "expected_placement_version")?;
                    // Every note belongs to a column; an explicit null is a client error,
                    // never a silent no-op that reports the unchanged column as success.
                    if body.get("column_id").is_some_and(Value::is_null) {
                        return Err(ApiError::bad("column_id must be a column UUID; omit it to keep the current column"));
                    }
                    let column = optional_uuid(body, "column_id")?.unwrap_or(current.column_id);
                    valid_column(c, resource, column).await?;
                    let x = coordinate(body, "x", current.x, -1_000_000.0, 1_000_000.0)?;
                    let y = coordinate(body, "y", current.y, -1_000_000.0, 1_000_000.0)?;
                    let width = coordinate(body, "width", current.width, 80.0, 4000.0)?;
                    let height = coordinate(body, "height", current.height, 60.0, 4000.0)?;
                    let rank = if column != current.column_id || body.get("before_id").is_some() || body.get("after_id").is_some() {
                        rank_for(c, resource, Some(column), id, body, false).await?
                    } else {
                        current.rank
                    };
                    revision(c, p, &current, stamp).await?;
                    sqlx::query("UPDATE notes SET column_id=$2,x=$3,y=$4,width=$5,height=$6,rank=$7,placement_version=placement_version+1,updated_at=$8 WHERE id=$1")
                        .bind(db::id(id))
                        .bind(db::id(column))
                        .bind(x)
                        .bind(y)
                        .bind(width)
                        .bind(height)
                        .bind(rank)
                        .bind(stamp)
                        .execute(&mut *c)
                        .await?;
                    let value = note_value(c, id).await?;
                    event_result(c, p, cmd, "board", resource, "board.note_moved", json!({"note":value})).await
                }
                "note.archive" => {
                    cas(current.version, &current, body, "expected_version")?;
                    let archived = match body.get("archived") {
                        None => true,
                        Some(v) => v.as_bool().ok_or_else(|| ApiError::bad("archived must be boolean"))?,
                    };
                    revision(c, p, &current, stamp).await?;
                    sqlx::query("UPDATE notes SET archived=$2,version=version+1,updated_at=$3 WHERE id=$1")
                        .bind(db::id(id))
                        .bind(archived)
                        .bind(stamp)
                        .execute(&mut *c)
                        .await?;
                    let value = note_value(c, id).await?;
                    event_result(c, p, cmd, "board", resource, "board.note_archived", json!({"note":value})).await
                }
                "note.comment" => {
                    let comment_id = Uuid::new_v4();
                    sqlx::query("INSERT INTO note_comments(id,note_id,author_id,body,created_at) VALUES($1,$2,$3,$4,$5)")
                        .bind(db::id(comment_id))
                        .bind(db::id(id))
                        .bind(db::id(p.user_id))
                        .bind(text(body, "body", 32000)?)
                        .bind(stamp)
                        .execute(&mut *c)
                        .await?;
                    let row = sqlx::query(&format!("{COMMENT_SELECT} WHERE c.id=$1"))
                        .bind(db::id(comment_id))
                        .fetch_one(&mut *c)
                        .await?;
                    let comment = Comment::from_row(&row)?;
                    event_result(c, p, cmd, "board", resource, "board.note_commented", json!({"comment":comment,"note_id":id})).await
                }
                _ => {
                    let session = optional_uuid(body, "session_id")?;
                    let message = optional_uuid(body, "chat_message_id")?;
                    let link = match (session, message) {
                        (Some(session), None) => {
                            exists(c, "session", session).await?;
                            sqlx::query("INSERT INTO note_session_links(note_id,session_id,created_by,created_at) VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING")
                                .bind(db::id(id))
                                .bind(db::id(session))
                                .bind(db::id(p.user_id))
                                .bind(stamp)
                                .execute(&mut *c)
                                .await?;
                            json!({"note_id":id,"session_id":session})
                        }
                        (None, Some(message)) => {
                            message_value(c, message).await?;
                            sqlx::query("INSERT INTO chat_note_links(note_id,chat_message_id,created_by,created_at) VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING")
                                .bind(db::id(id))
                                .bind(db::id(message))
                                .bind(db::id(p.user_id))
                                .bind(stamp)
                                .execute(&mut *c)
                                .await?;
                            json!({"note_id":id,"chat_message_id":message})
                        }
                        _ => return Err(ApiError::bad("provide exactly one session_id or chat_message_id")),
                    };
                    event_result(c, p, cmd, "board", resource, "board.link_created", json!({"link":link})).await
                }
            }
        }
        _ => Err(ApiError::bad("unsupported collaboration operation")),
    }
}

async fn valid_column(c: &mut SqliteConnection, board: Uuid, column: Uuid) -> ApiResult<()> {
    let found: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM board_columns WHERE board_id=$1 AND id=$2)")
        .bind(db::id(board))
        .bind(db::id(column))
        .fetch_one(&mut *c)
        .await?;
    if found { Ok(()) } else { Err(ApiError::not_found()) }
}
async fn update_note(c: &mut SqliteConnection, current: &Note, body: &Value, stamp: &str) -> ApiResult<()> {
    let title = optional_text(body, "title", &current.title, 300)?;
    if title.trim().is_empty() {
        return Err(ApiError::bad("title cannot be empty"));
    }
    let content = optional_text(body, "body", &current.body, 64000)?;
    let color = optional_text(body, "color", &current.color, 32)?;
    if color.trim().is_empty() {
        return Err(ApiError::bad("color cannot be empty"));
    }
    let assignee = if body.get("assignee_id").is_some() { optional_uuid(body, "assignee_id")? } else { current.assignee_id };
    if let Some(assignee) = assignee {
        let active: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM users WHERE id=$1 AND disabled_at IS NULL)")
            .bind(db::id(assignee))
            .fetch_one(&mut *c)
            .await?;
        if !active {
            return Err(ApiError::bad("assignee must be an enabled member of this instance"));
        }
    }
    let due = match body.get("due_date") {
        None => current.due_date.clone(),
        Some(Value::Null) => None,
        Some(Value::String(date)) => Some(date.clone()),
        Some(_) => return Err(ApiError::bad("due_date must be YYYY-MM-DD or null")),
    };
    let due = due
        .map(|date| {
            chrono::NaiveDate::parse_from_str(&date, "%Y-%m-%d")
                .map(|d| d.format("%Y-%m-%d").to_string())
                .map_err(|_| ApiError::bad("due_date must be YYYY-MM-DD or null"))
        })
        .transpose()?;
    let labels = body.get("labels").unwrap_or(&current.labels);
    let labels_array = labels
        .as_array()
        .filter(|v| v.len() <= 32)
        .ok_or_else(|| ApiError::bad("labels must be an array of at most 32 strings"))?;
    if labels_array.iter().any(|v| v.as_str().is_none_or(|s| s.trim().is_empty() || s.chars().count() > 64)) {
        return Err(ApiError::bad("labels must contain nonempty strings of at most 64 characters"));
    }
    let checklist = body.get("checklist").unwrap_or(&current.checklist);
    let items = checklist
        .as_array()
        .filter(|v| v.len() <= 100)
        .ok_or_else(|| ApiError::bad("checklist must be an array of at most 100 items"))?;
    let mut ids = std::collections::HashSet::new();
    for item in items {
        let item_id = text(item, "id", 100)?;
        text(item, "text", 500)?;
        if item.get("checked").and_then(Value::as_bool).is_none() || !ids.insert(item_id) {
            return Err(ApiError::bad("checklist items need unique id, text and boolean checked"));
        }
    }
    sqlx::query("UPDATE notes SET title=$2,body=$3,color=$4,assignee_id=$5,due_date=$6,labels=$7,checklist=$8,version=version+1,updated_at=$9 WHERE id=$1")
        .bind(db::id(current.id))
        .bind(title)
        .bind(content)
        .bind(color)
        .bind(db::opt_id(assignee))
        .bind(due)
        .bind(labels)
        .bind(checklist)
        .bind(stamp)
        .execute(&mut *c)
        .await?;
    Ok(())
}

/// The rank for a column (`columns`) or a note in `column`, placed after `after_id` or
/// before `before_id` (or last). When the gap is exhausted, the destination column (or the
/// board's columns) is rebalanced once and the new ranks are emitted in bounded batches.
async fn rank_for(
    c: &mut SqliteConnection,
    board: Uuid,
    column: Option<Uuid>,
    moving: Uuid,
    payload: &Value,
    columns: bool,
) -> ApiResult<i64> {
    let before = optional_uuid(payload, "before_id")?;
    let after = optional_uuid(payload, "after_id")?;
    if before == Some(moving) || after == Some(moving) {
        return Err(ApiError::bad("a resource cannot be its own neighbor"));
    }
    let table = if columns { "board_columns" } else { "notes" };
    let predicate = if columns { " AND $2 IS NULL" } else { " AND column_id=$2" };
    for pass in 0..2 {
        let (lower, upper) = rank_bounds(c, board, column, moving, before, after, columns, payload).await?;
        let rank = match upper {
            None => lower.checked_add(RANK_STEP),
            Some(upper) => upper
                .checked_sub(lower)
                .filter(|distance| *distance > 1)
                .and_then(|distance| lower.checked_add(distance / 2)),
        };
        if let Some(rank) = rank {
            return Ok(rank);
        }
        if pass == 1 {
            break;
        }
        let rebalance = format!(
            "WITH ordered AS (SELECT id,row_number() OVER(ORDER BY rank,id)*$3 AS new_rank FROM {table} WHERE board_id=$1{predicate}) UPDATE {table} AS t SET rank=o.new_rank FROM ordered o WHERE t.id=o.id"
        );
        sqlx::query(&rebalance)
            .bind(db::id(board))
            .bind(db::opt_id(column))
            .bind(RANK_STEP)
            .execute(&mut *c)
            .await?;
        let mut after_id: Option<Uuid> = None;
        loop {
            let sql = format!("SELECT id,rank FROM {table} WHERE board_id=$1 AND ($3 IS NULL OR id>$3){predicate} ORDER BY id LIMIT 200");
            let rows = sqlx::query(&sql)
                .bind(db::id(board))
                .bind(db::opt_id(column))
                .bind(db::opt_id(after_id))
                .fetch_all(&mut *c)
                .await?;
            if rows.is_empty() {
                break;
            }
            let mut placements = Vec::with_capacity(rows.len());
            for row in &rows {
                let id = row.uuid("id")?;
                placements.push(json!({"id":id,"rank":row.try_get::<i64, _>("rank")?.to_string()}));
                after_id = Some(id);
            }
            let kind = if columns { "board.columns_rebalanced" } else { "board.notes_rebalanced" };
            emit(c, "board", board, kind, json!({"placements":placements})).await?;
            if rows.len() < 200 {
                break;
            }
        }
    }
    Err(ApiError::conflict_data(
        "ordering rank space exhausted",
        json!({"board_id":board,"column_id":column}),
        payload.clone(),
    ))
}

#[allow(clippy::too_many_arguments)]
async fn rank_bounds(
    c: &mut SqliteConnection,
    board: Uuid,
    column: Option<Uuid>,
    moving: Uuid,
    before: Option<Uuid>,
    after: Option<Uuid>,
    columns: bool,
    draft: &Value,
) -> ApiResult<(i64, Option<i64>)> {
    let table = if columns { "board_columns" } else { "notes" };
    let predicate = if columns { " AND $2 IS NULL" } else { " AND column_id=$2" };
    let base = format!("SELECT id,rank FROM {table} WHERE board_id=$1{predicate} AND id<>$3");
    let Some(anchor) = after.or(before) else {
        let rank = sqlx::query(&format!("{base} ORDER BY rank DESC,id DESC LIMIT 1"))
            .bind(db::id(board))
            .bind(db::opt_id(column))
            .bind(db::id(moving))
            .fetch_optional(&mut *c)
            .await?
            .map(|r| r.try_get::<i64, _>("rank"))
            .transpose()?
            .unwrap_or(0);
        return Ok((rank, None));
    };
    let row = sqlx::query(&format!("{base} AND id=$4"))
        .bind(db::id(board))
        .bind(db::opt_id(column))
        .bind(db::id(moving))
        .bind(db::id(anchor))
        .fetch_optional(&mut *c)
        .await?
        .ok_or_else(ApiError::not_found)?;
    let anchor_rank: i64 = row.try_get("rank")?;
    let sql = if after.is_some() {
        format!("{base} AND (rank,id)>($4,$5) ORDER BY rank,id LIMIT 1")
    } else {
        format!("{base} AND (rank,id)<($4,$5) ORDER BY rank DESC,id DESC LIMIT 1")
    };
    let neighbor = sqlx::query(&sql)
        .bind(db::id(board))
        .bind(db::opt_id(column))
        .bind(db::id(moving))
        .bind(anchor_rank)
        .bind(db::id(anchor))
        .fetch_optional(&mut *c)
        .await?;
    let neighbor_id = neighbor.as_ref().map(|r| r.uuid("id")).transpose()?;
    if let (Some(before), Some(_)) = (before, after)
        && neighbor_id != Some(before)
    {
        return Err(ApiError::conflict_data(
            "ordering neighbors changed; compare and retry",
            json!({"after_id":anchor,"next_id":neighbor_id}),
            draft.clone(),
        ));
    }
    let neighbor_rank = neighbor.map(|r| r.try_get::<i64, _>("rank")).transpose()?;
    if after.is_some() {
        Ok((anchor_rank, neighbor_rank))
    } else {
        Ok((neighbor_rank.unwrap_or(0), Some(anchor_rank)))
    }
}

#[cfg(test)]
mod tests {
    //! Chat and boards on SQLite through the v3 HTTP API: every command, receipts and
    //! digest-bound idempotency, revision conflicts, FTS search and the audit log.
    use super::*;
    use crate::auth_tests::{Auth, Browser, Fixture};

    const GENERAL: Uuid = Uuid::from_u128(1);

    async fn command(f: &Fixture, browser: &Browser, id: Uuid, operation: &str, resource: Uuid, payload: Value) -> (StatusCode, Value) {
        let (status, _, body) = f
            .call("POST", "/api/v3/commands", Auth::Browser(browser), Some(json!({"id":id,"operation":operation,"resource_id":resource,"payload":payload})))
            .await;
        (status, body)
    }
    async fn ok(f: &Fixture, browser: &Browser, operation: &str, resource: Uuid, payload: Value) -> Value {
        let (status, body) = command(f, browser, Uuid::new_v4(), operation, resource, payload).await;
        assert_eq!(status, StatusCode::OK, "{operation}: {body}");
        body
    }
    async fn get(f: &Fixture, browser: &Browser, path: &str) -> Value {
        let (status, _, body) = f.call("GET", path, Auth::Browser(browser), None).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        body
    }
    fn id(value: &Value) -> Uuid {
        value.as_str().unwrap().parse().unwrap()
    }

    #[tokio::test]
    async fn search_uses_fts_and_excludes_deleted_messages() {
        let f = Fixture::new(&[]).await;
        let admin = f.admin().await;
        let other = id(&ok(&f, &admin, "channel.create", db::INSTANCE, json!({"name":"releases"})).await["channel"]["id"]);
        let mut sent = Vec::new();
        for (channel, body) in [(GENERAL, "Deploy the Release today"), (GENERAL, "release notes are ready"), (other, "the release is out"), (GENERAL, "unrelated chatter")] {
            sent.push(ok(&f, &admin, "chat.send", channel, json!({"body":body})).await["message"].clone());
        }
        let search = |q: &str| format!("/api/v3/chat/search?q={}", q.replace(' ', "%20").replace('"', "%22"));
        let found = get(&f, &admin, &search("release")).await;
        let bodies: Vec<&str> = found.as_array().unwrap().iter().map(|m| m["body"].as_str().unwrap()).collect();
        assert_eq!(bodies, ["the release is out", "release notes are ready", "Deploy the Release today"], "newest first, case-insensitive");
        assert_eq!(found[0]["author_name"], "admin");
        // Every word is required; quotes and operators are plain text.
        assert_eq!(get(&f, &admin, &search("release notes")).await.as_array().unwrap().len(), 1);
        assert_eq!(get(&f, &admin, &search("\"release\" OR chatter")).await.as_array().unwrap().len(), 0);
        // Channel filter and paging by message.
        assert_eq!(get(&f, &admin, &format!("{}&channel_id={other}", search("release"))).await.as_array().unwrap().len(), 1);
        let page = get(&f, &admin, &format!("{}&before={}&limit=1", search("release"), sent[2]["id"].as_str().unwrap())).await;
        assert_eq!(page[0]["body"], "release notes are ready");
        // Edits re-index; deleted messages are never returned.
        let edited = &sent[0];
        ok(&f, &admin, "chat.edit", GENERAL, json!({"message_id":edited["id"],"expected_version":1,"body":"Deploy tomorrow"})).await;
        ok(&f, &admin, "chat.delete", GENERAL, json!({"message_id":sent[1]["id"],"expected_version":1})).await;
        assert_eq!(get(&f, &admin, &search("release")).await.as_array().unwrap().len(), 1);
        assert_eq!(get(&f, &admin, &search("tomorrow")).await[0]["id"], edited["id"]);
        // The deleted_at filter holds even for a body still in the index.
        sqlx::query("UPDATE chat_messages SET deleted_at=$1 WHERE id=$2")
            .bind(db::ts(db::now()))
            .bind(sent[2]["id"].as_str().unwrap())
            .execute(&f.state.db.writer)
            .await
            .unwrap();
        assert_eq!(get(&f, &admin, &search("release")).await.as_array().unwrap().len(), 0);
        let (status, _, _) = f.call("GET", "/api/v3/chat/search?q=%20", Auth::Browser(&admin), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
    }

    #[tokio::test]
    async fn chat_commands_receipts_conflicts_and_read_positions() {
        let f = Fixture::new(&[("ALLOWED_EMAIL_DOMAINS", "example.com")]).await;
        let admin = f.admin().await;
        let (_, _, member) = f.sign_in("member@example.com").await;
        let member = member.unwrap();
        let directory = get(&f, &admin, "/api/v3/channels").await;
        assert_eq!(directory["channels"][0]["name"], "General");
        assert_eq!(directory["channels"][0]["is_default"], true);
        assert_eq!(directory["channels"][0]["unread_count"], "0");
        // An identical retry returns the stored receipt; a changed request is refused.
        let command_id = Uuid::new_v4();
        let (status, first) = command(&f, &member, command_id, "chat.send", GENERAL, json!({"body":"hi @admin"})).await;
        assert_eq!(status, StatusCode::OK, "{first}");
        assert_eq!(first["message"]["position"], "1");
        assert_eq!(first["events"].as_array().unwrap().len(), 2);
        let (status, retry) = command(&f, &member, command_id, "chat.send", GENERAL, json!({"body":"hi @admin"})).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(retry, first);
        let (status, changed) = command(&f, &member, command_id, "chat.send", GENERAL, json!({"body":"different"})).await;
        assert_eq!(status, StatusCode::CONFLICT, "{changed}");
        assert_eq!(f.count("SELECT count(*) FROM chat_messages").await, 1);
        assert_eq!(f.count("SELECT count(*) FROM command_receipts").await, 1);
        assert_eq!(f.count("SELECT count(*) FROM collaboration_audit WHERE action='chat.send'").await, 1);
        let message = first["message"].clone();
        let reply = ok(&f, &admin, "chat.send", GENERAL, json!({"body":"hello back","reply_to":message["id"]})).await;
        assert_eq!(reply["message"]["reply_to"], message["id"]);
        assert_eq!(reply["message"]["position"], "2", "a message's position is its channel event position");
        // Unread counts exclude the reader's own messages until read.
        let channel = get(&f, &admin, &format!("/api/v3/channels/{GENERAL}")).await;
        assert_eq!(channel["channel"]["unread_count"], "1");
        assert_eq!(channel["messages"].as_array().unwrap().len(), 2);
        assert_eq!(channel["cursor"], "2");
        let thread = get(&f, &admin, &format!("/api/v3/channels/{GENERAL}/messages?reply_to={}", message["id"].as_str().unwrap())).await;
        assert_eq!(thread["messages"].as_array().unwrap().len(), 2);
        let older = get(&f, &admin, &format!("/api/v3/channels/{GENERAL}/messages?before=2&limit=1")).await;
        assert_eq!(older["messages"][0]["id"], message["id"]);
        ok(&f, &admin, "chat.read", GENERAL, json!({"position":"2"})).await;
        let read = ok(&f, &admin, "chat.read", GENERAL, json!({"position":1})).await;
        assert_eq!(read["read_position"]["position"], "2", "read positions never move back");
        let (status, _) = command(&f, &admin, Uuid::new_v4(), "chat.read", GENERAL, json!({"position":"99"})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(get(&f, &admin, "/api/v3/channels").await["channels"][0]["unread_count"], "0");
        // Revision conflicts carry the current state and the draft.
        let edit = json!({"message_id":message["id"],"expected_version":1,"body":"hi everyone"});
        let edited = ok(&f, &member, "chat.edit", GENERAL, edit.clone()).await;
        assert_eq!(edited["message"]["version"], 2);
        assert!(edited["message"]["edited_at"].is_string());
        let (status, conflict) = command(&f, &member, Uuid::new_v4(), "chat.edit", GENERAL, edit.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(conflict["error"]["current"]["version"], 2);
        assert_eq!(conflict["error"]["draft"], edit);
        // Only the author or an admin edits; an admin moderates.
        let (status, _) = command(&f, &member, Uuid::new_v4(), "chat.edit", GENERAL, json!({"message_id":reply["message"]["id"],"expected_version":1,"body":"x"})).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let deleted = ok(&f, &admin, "chat.delete", GENERAL, json!({"message_id":message["id"],"expected_version":2})).await;
        assert_eq!(deleted["message"]["body"], "");
        assert!(deleted["message"]["deleted_at"].is_string());
        assert_eq!(deleted["moderated_by"].as_str().unwrap(), deleted["actor_id"].as_str().unwrap());
        assert_eq!(f.count("SELECT count(*) FROM chat_message_revisions").await, 2);
        // A viewer reads and marks read, but cannot write.
        let (status, _, _) = f.call("PATCH", &format!("/api/v3/members/{}", directory_user(&f, "member@example.com").await), Auth::Browser(&admin), Some(json!({"role":"viewer"}))).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = command(&f, &member, Uuid::new_v4(), "chat.send", GENERAL, json!({"body":"x"})).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        ok(&f, &member, "chat.read", GENERAL, json!({"position":"4"})).await;
        get(&f, &member, &format!("/api/v3/channels/{GENERAL}")).await;
    }
    async fn directory_user(f: &Fixture, email: &str) -> String {
        sqlx::query_scalar("SELECT id FROM users WHERE email=$1").bind(email).fetch_one(&f.state.db.reader).await.unwrap()
    }

    #[tokio::test]
    async fn boards_columns_notes_links_and_revision_conflicts() {
        let f = Fixture::new(&[]).await;
        let admin = f.admin().await;
        let created = ok(&f, &admin, "board.create", db::INSTANCE, json!({"name":"Launch"})).await;
        let board = id(&created["board"]["id"]);
        let columns = created["columns"].as_array().unwrap();
        assert_eq!(columns.len(), 5);
        assert_eq!(columns[0]["rank"], RANK_STEP.to_string());
        let (backlog, ready) = (id(&columns[0]["id"]), id(&columns[1]["id"]));
        let (status, _) = command(&f, &admin, Uuid::new_v4(), "board.create", Uuid::new_v4(), json!({"name":"x"})).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "creates target the instance");
        // Board rename: compare-and-set on the board version.
        let renamed = ok(&f, &admin, "board.update", board, json!({"expected_version":1,"name":"Launch v2"})).await;
        assert_eq!(renamed["board"]["version"], 2);
        let (status, conflict) = command(&f, &admin, Uuid::new_v4(), "board.update", board, json!({"expected_version":1,"name":"stale"})).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(conflict["error"]["current"]["name"], "Launch v2");
        // Columns: create between, rename, move.
        let column = ok(&f, &admin, "column.create", board, json!({"name":"Blocked","after_id":backlog})).await["column"].clone();
        assert_eq!(column["rank"], (RANK_STEP + RANK_STEP / 2).to_string());
        let column_id = id(&column["id"]);
        ok(&f, &admin, "column.update", board, json!({"column_id":column_id,"expected_version":1,"name":"On hold"})).await;
        let moved = ok(&f, &admin, "column.move", board, json!({"column_id":column_id,"expected_version":2})).await;
        assert_eq!(moved["column"]["rank"], (6 * RANK_STEP).to_string(), "no neighbor: last");
        // Notes: create, update with checklist/labels/assignee/due date, conflicts.
        let note = ok(&f, &admin, "note.create", board, json!({"title":"Ship it","body":"x".repeat(300),"x":10.5})).await["note"].clone();
        let note_id = id(&note["id"]);
        assert_eq!((note["column_id"].as_str().unwrap(), note["x"].as_f64().unwrap(), note["archived"].as_bool().unwrap()), (backlog.to_string().as_str(), 10.5, false));
        let admin_id = directory_user(&f, "admin@example.com").await;
        let update = json!({"note_id":note_id,"expected_version":1,"title":"Ship it now","labels":["p1"],"due_date":"2027-01-31","assignee_id":admin_id,
            "checklist":[{"id":"a","text":"tests","checked":true},{"id":"b","text":"docs","checked":false}]});
        let updated = ok(&f, &admin, "note.update", board, update.clone()).await["note"].clone();
        assert_eq!(updated["version"], 2);
        assert_eq!(updated["due_date"], "2027-01-31");
        assert_eq!(updated["checklist"][0]["checked"], true);
        let (status, conflict) = command(&f, &admin, Uuid::new_v4(), "note.update", board, update.clone()).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(conflict["error"]["current"]["version"], 2);
        assert_eq!(conflict["error"]["draft"], update);
        let (status, _) = command(&f, &admin, Uuid::new_v4(), "note.update", board, json!({"note_id":note_id,"expected_version":2,"checklist":[{"id":"a","text":"t","checked":true},{"id":"a","text":"u","checked":true}]})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "duplicate checklist ids");
        let (status, _) = command(&f, &admin, Uuid::new_v4(), "note.update", board, json!({"note_id":note_id,"expected_version":2,"assignee_id":Uuid::new_v4()})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "assignee must be a user");
        // Moves use the placement version, independent of content edits.
        let second = ok(&f, &admin, "note.create", board, json!({"title":"Second","column_id":ready})).await["note"].clone();
        let move_note = json!({"note_id":note_id,"expected_placement_version":1,"column_id":ready,"before_id":second["id"],"width":300});
        let placed = ok(&f, &admin, "note.move", board, move_note.clone()).await["note"].clone();
        assert_eq!((placed["column_id"].as_str().unwrap(), placed["placement_version"].as_i64().unwrap(), placed["version"].as_i64().unwrap()), (ready.to_string().as_str(), 2, 2));
        assert!(placed["rank"].as_str().unwrap().parse::<i64>().unwrap() < second["rank"].as_str().unwrap().parse::<i64>().unwrap());
        let (status, conflict) = command(&f, &admin, Uuid::new_v4(), "note.move", board, move_note).await;
        assert_eq!(status, StatusCode::CONFLICT);
        assert_eq!(conflict["error"]["current"]["placement_version"], 2);
        let archived = ok(&f, &admin, "note.archive", board, json!({"note_id":note_id,"expected_version":2})).await;
        assert_eq!(archived["note"]["archived"], true);
        // Comments and links to chat messages and sessions.
        ok(&f, &admin, "note.comment", board, json!({"note_id":note_id,"body":"looks good"})).await;
        let message = ok(&f, &admin, "chat.send", GENERAL, json!({"body":"see task"})).await["message"].clone();
        ok(&f, &admin, "link.create", board, json!({"note_id":note_id,"chat_message_id":message["id"]})).await;
        let session = Uuid::new_v4();
        let bot = Uuid::new_v4();
        let now = db::ts(db::now());
        sqlx::query("INSERT INTO bots(id,name,color,created_at,updated_at) VALUES($1,'bot','#7c9cff',$2,$2)").bind(db::id(bot)).bind(&now).execute(&f.state.db.writer).await.unwrap();
        sqlx::query("INSERT INTO sessions(id,bot_id,title,policy,updated_at,created_at) VALUES($1,$2,'Fix login','{}',$3,$3)").bind(db::id(session)).bind(db::id(bot)).bind(&now).execute(&f.state.db.writer).await.unwrap();
        ok(&f, &admin, "link.create", board, json!({"note_id":note_id,"session_id":session})).await;
        let (status, _) = command(&f, &admin, Uuid::new_v4(), "link.create", board, json!({"note_id":note_id,"session_id":session,"chat_message_id":message["id"]})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let detail = get(&f, &admin, &format!("/api/v3/notes/{note_id}")).await;
        assert_eq!(detail["note"]["body"].as_str().unwrap().len(), 300);
        assert_eq!(detail["note"]["checklist"].as_array().unwrap().len(), 2);
        assert_eq!(detail["comments"][0]["body"], "looks good");
        assert_eq!(detail["comments"][0]["author_name"], "admin");
        assert_eq!(detail["links"]["messages"][0]["id"], message["id"]);
        assert_eq!(detail["links"]["sessions"][0]["title"], "Fix login");
        assert_eq!(detail["links"]["sessions"][0]["bot_id"], bot.to_string());
        // Board snapshot: card previews and the board cursor.
        let snapshot = get(&f, &admin, &format!("/api/v3/boards/{board}?limit=1")).await;
        assert_eq!(snapshot["has_more"], true);
        let next = snapshot["next_before"].as_str().unwrap().to_owned();
        let card = &get(&f, &admin, &format!("/api/v3/boards/{board}?before={next}")).await["notes"][0];
        assert_eq!(card["id"], note_id.to_string());
        assert_eq!(card["body"].as_str().unwrap().len(), 160);
        assert_eq!(card["checklist"], json!([]));
        assert_eq!(card["checklist_count"], 2);
        assert_eq!(card["summary"], true);
        let head: i64 = snapshot["cursor"].as_str().unwrap().parse().unwrap();
        assert!(head > 0);
        assert_eq!(get(&f, &admin, "/api/v3/boards").await["boards"][0]["name"], "Launch v2");
        // Revisions: one snapshot per content or placement change.
        let revisions = get(&f, &admin, &format!("/api/v3/notes/{note_id}/revisions")).await;
        assert_eq!(revisions.as_array().unwrap().len(), 3);
        assert_eq!(revisions[2]["snapshot"]["title"], "Ship it");
        // Deleting a nonempty column moves its notes; the last column cannot go.
        let (status, _) = command(&f, &admin, Uuid::new_v4(), "column.delete", board, json!({"column_id":ready,"expected_version":1})).await;
        assert_eq!(status, StatusCode::CONFLICT, "move_to_column_id required");
        ok(&f, &admin, "column.delete", board, json!({"column_id":ready,"expected_version":1,"move_to_column_id":backlog})).await;
        assert_eq!(f.count(&format!("SELECT count(*) FROM notes WHERE column_id='{backlog}'")).await, 2);
        // Exhausted rank gaps rebalance the column and emit the new placements.
        sqlx::query("UPDATE notes SET rank=CASE WHEN id=$1 THEN 10 ELSE 11 END").bind(note_id.to_string()).execute(&f.state.db.writer).await.unwrap();
        let third = ok(&f, &admin, "note.create", board, json!({"title":"Between","after_id":note_id})).await["note"].clone();
        let ranks: Vec<i64> = sqlx::query_scalar(&format!("SELECT rank FROM notes WHERE column_id='{backlog}' ORDER BY rank")).fetch_all(&f.state.db.reader).await.unwrap();
        assert_eq!(ranks, [RANK_STEP, RANK_STEP + RANK_STEP / 2, 2 * RANK_STEP]);
        assert_eq!(third["rank"], (RANK_STEP + RANK_STEP / 2).to_string());
        assert_eq!(f.count("SELECT count(*) FROM realtime_events WHERE kind='board.notes_rebalanced'").await, 1);
        // Every board event is on the board stream; activity lands on the instance stream.
        assert!(f.count(&format!("SELECT count(*) FROM realtime_events WHERE stream='board' AND resource_id='{board}'")).await > 10);
        assert!(f.count("SELECT count(*) FROM realtime_events WHERE stream='instance' AND kind='instance.activity'").await > 10);
    }
}
