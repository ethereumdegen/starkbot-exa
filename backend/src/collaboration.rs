//! Project-shared chat and tasks. HTTP and WebSocket commands share one durable transaction.
use crate::{
    AppState,
    auth::{ApiError, ApiResult, Principal},
    realtime,
};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::StatusCode,
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{Postgres, Row, Transaction};
use uuid::Uuid;

type Tx<'a> = Transaction<'a, Postgres>;
const RANK_STEP: i64 = 1_048_576;
const MESSAGE_SELECT: &str = "SELECT to_jsonb(m) || jsonb_build_object('position',m.position::text,'author_name',u.display_name) AS data FROM chat_messages m JOIN users u ON u.id=m.author_id";
const NOTE_SELECT: &str = "SELECT to_jsonb(n) || jsonb_build_object('rank',n.rank::text,'project_id',b.project_id) AS data FROM notes n JOIN boards b ON b.project_id=n.project_id AND b.id=n.board_id";

#[derive(Debug, Clone, Deserialize, Serialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Command {
    /// Stable client-generated idempotency key; reuse only for an identical retry.
    pub id: Uuid,
    /// channel.create, chat.send/edit/delete/read, board.create/update, column.create/update/move/delete,
    /// note.create/update/move/archive/comment, or link.create.
    pub operation: String,
    /// Project for creates, channel for chat, board for columns and notes.
    pub resource_id: Uuid,
    /// Operation-specific fields. Conditional writes require the corresponding expected revision.
    pub payload: Value,
}
#[derive(Deserialize)]
struct ResourcePath {
    project_id: Uuid,
    id: Uuid,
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
    paths(
        command,
        channels,
        channel,
        messages,
        search,
        boards,
        board,
        note,
        note_revisions
    ),
    components(schemas(Command))
)]
pub struct CollaborationDoc;

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/v2/projects/{project_id}/commands", post(command))
        .route("/api/v2/projects/{project_id}/channels", get(channels))
        .route("/api/v2/projects/{project_id}/channels/{id}", get(channel))
        .route(
            "/api/v2/projects/{project_id}/channels/{id}/messages",
            get(messages),
        )
        .route("/api/v2/projects/{project_id}/chat/search", get(search))
        .route("/api/v2/projects/{project_id}/boards", get(boards))
        .route("/api/v2/projects/{project_id}/boards/{id}", get(board))
        .route("/api/v2/projects/{project_id}/notes/{id}", get(note))
        .route(
            "/api/v2/projects/{project_id}/notes/{id}/revisions",
            get(note_revisions),
        )
}
#[utoipa::path(post,path="/api/v2/projects/{project_id}/commands",request_body=Command,responses((status=200,body=Value),(status=409,description="Version conflict includes error.current and error.draft; command retries return original receipt")),security(("bearer"=[])))]
async fn command(
    State(state): State<AppState>,
    principal: Principal,
    Json(cmd): Json<Command>,
) -> ApiResult<Json<Value>> {
    Ok(Json(execute(&state, &principal, cmd).await?))
}
fn forbidden(message: &str) -> ApiError {
    ApiError::new(StatusCode::FORBIDDEN, "forbidden", message)
}
fn path_project(p: &Principal, path: &ResourcePath) -> ApiResult<()> {
    if p.project_id != path.project_id {
        return Err(ApiError::not_found());
    }
    Ok(())
}
async fn exists(tx: &mut Tx<'_>, project: Uuid, kind: &str, id: Uuid) -> ApiResult<()> {
    let table = match kind {
        "project" => "projects",
        "channel" => "channels",
        "board" => "boards",
        "session" => "sessions",
        "note" => "notes",
        _ => return Err(ApiError::bad("invalid resource stream")),
    };
    let sql = if kind == "project" {
        "SELECT EXISTS(SELECT 1 FROM projects WHERE id=$1 AND id=$2)".to_string()
    } else {
        format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE project_id=$1 AND id=$2)")
    };
    if !sqlx::query_scalar::<_, bool>(&sql)
        .bind(project)
        .bind(id)
        .fetch_one(&mut **tx)
        .await?
    {
        return Err(ApiError::not_found());
    }
    Ok(())
}
pub async fn authorize_stream(
    state: &AppState,
    principal: &Principal,
    stream: &str,
    id: Uuid,
) -> ApiResult<()> {
    let mut tx = principal.transaction(state).await?;
    exists(&mut tx, principal.project_id, stream, id).await?;
    tx.commit().await?;
    Ok(())
}
/// Domain writers and snapshot readers share a resource lock, never a project row lock.
/// Acquire authority locks first, then command receipt (if any), then resources in
/// lexicographic (stream, UUID) order. Event-head locks are acquired only afterwards.
pub async fn lock_resource(
    tx: &mut Tx<'_>,
    project: Uuid,
    stream: &str,
    id: Uuid,
    exclusive: bool,
) -> ApiResult<()> {
    lock_key(
        tx,
        &format!("starkbot:resource:{project}:{stream}:{id}"),
        exclusive,
    )
    .await
}
async fn lock_key(tx: &mut Tx<'_>, key: &str, exclusive: bool) -> ApiResult<()> {
    let sql = if exclusive {
        "SELECT pg_advisory_xact_lock(hashtextextended($1,0))"
    } else {
        "SELECT pg_advisory_xact_lock_shared(hashtextextended($1,0))"
    };
    sqlx::query(sql).bind(key).execute(&mut **tx).await?;
    Ok(())
}
async fn snapshot<'a>(
    state: &'a AppState,
    p: &Principal,
    stream: &str,
    id: Uuid,
) -> ApiResult<Tx<'a>> {
    let mut tx = p.transaction(state).await?;
    lock_resource(&mut tx, p.project_id, stream, id, false).await?;
    Ok(tx)
}
async fn head(tx: &mut Tx<'_>, project: Uuid, stream: &str, id: Uuid) -> ApiResult<String> {
    realtime::head(tx, project, stream, id)
        .await
        .map(|v| v.to_string())
        .map_err(|e| {
            tracing::warn!(error=%e,"reading collaboration cursor");
            ApiError::unavailable("event store unavailable")
        })
}
async fn message_value(tx: &mut Tx<'_>, project: Uuid, id: Uuid) -> ApiResult<Value> {
    sqlx::query_scalar(&format!(
        "{MESSAGE_SELECT} WHERE m.project_id=$1 AND m.id=$2"
    ))
    .bind(project)
    .bind(id)
    .fetch_optional(&mut **tx)
    .await?
    .ok_or_else(ApiError::not_found)
}
async fn note_value(tx: &mut Tx<'_>, project: Uuid, id: Uuid) -> ApiResult<Value> {
    sqlx::query_scalar(&format!("{NOTE_SELECT} WHERE n.project_id=$1 AND n.id=$2"))
        .bind(project)
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or_else(ApiError::not_found)
}
async fn column_value(tx: &mut Tx<'_>, project: Uuid, id: Uuid) -> ApiResult<Value> {
    sqlx::query_scalar("SELECT to_jsonb(c)||jsonb_build_object('rank',c.rank::text) FROM board_columns c WHERE project_id=$1 AND id=$2")
        .bind(project).bind(id).fetch_optional(&mut **tx).await?.ok_or_else(ApiError::not_found)
}
async fn channel_value(tx: &mut Tx<'_>, p: &Principal, id: Uuid) -> ApiResult<Value> {
    sqlx::query_scalar("SELECT to_jsonb(c)||jsonb_build_object('read_position',COALESCE(r.position,0)::text,'last_position',COALESCE((SELECT max(position) FROM chat_messages m WHERE m.project_id=c.project_id AND m.channel_id=c.id),0)::text,'unread_count',(SELECT count(*)::text FROM chat_messages m WHERE m.project_id=c.project_id AND m.channel_id=c.id AND m.position>COALESCE(r.position,0) AND m.deleted_at IS NULL AND m.author_id<>$2)) FROM channels c LEFT JOIN chat_read_positions r ON r.project_id=c.project_id AND r.channel_id=c.id AND r.user_id=$2 WHERE c.project_id=$1 AND c.id=$3")
        .bind(p.project_id).bind(p.user_id).bind(id).fetch_optional(&mut **tx).await?.ok_or_else(ApiError::not_found)
}
#[utoipa::path(get,path="/api/v2/projects/{project_id}/channels",params(DirectoryPage),responses((status=200,body=Value)),security(("bearer"=[])))]
async fn channels(
    State(state): State<AppState>,
    p: Principal,
    Query(page): Query<DirectoryPage>,
) -> ApiResult<Json<Value>> {
    let mut tx = p.transaction(&state).await?;
    // One SQL statement gives directory entries and unread counters one MVCC snapshot,
    // without freezing independent channel writers while loading a directory.
    let limit = page.limit.unwrap_or(50).clamp(1, 100);
    let mut values:Vec<Value>=sqlx::query_scalar("SELECT to_jsonb(c)||jsonb_build_object('read_position',COALESCE(r.position,0)::text,'last_position',COALESCE((SELECT max(position) FROM chat_messages m WHERE m.project_id=c.project_id AND m.channel_id=c.id),0)::text,'unread_count',(SELECT count(*)::text FROM chat_messages m WHERE m.project_id=c.project_id AND m.channel_id=c.id AND m.position>COALESCE(r.position,0) AND m.deleted_at IS NULL AND m.author_id<>$2)) FROM channels c LEFT JOIN chat_read_positions r ON r.project_id=c.project_id AND r.channel_id=c.id AND r.user_id=$2 WHERE c.project_id=$1 AND ($3::uuid IS NULL OR (c.created_at,c.id)>(SELECT created_at,id FROM channels WHERE project_id=$1 AND id=$3)) ORDER BY c.created_at,c.id LIMIT $4")
        .bind(p.project_id).bind(p.user_id).bind(page.after).bind(limit+1).fetch_all(&mut *tx).await?;
    let has_more = values.len() > limit as usize;
    values.truncate(limit as usize);
    let next_after = if has_more {
        values.last().and_then(|v| v.get("id")).cloned()
    } else {
        None
    };
    tx.commit().await?;
    Ok(Json(
        json!({"channels":values,"has_more":has_more,"next_after":next_after}),
    ))
}
fn page_values(page: &Page) -> ApiResult<(Option<i64>, i64)> {
    let before = page
        .before
        .as_deref()
        .map(|s| {
            s.parse::<i64>()
                .map_err(|_| ApiError::bad("before must be a decimal position"))
        })
        .transpose()?;
    if before.is_some_and(|v| v < 0) {
        return Err(ApiError::bad("before must be nonnegative"));
    }
    Ok((before, page.limit.unwrap_or(50).clamp(1, 100)))
}
async fn message_page(tx: &mut Tx<'_>, p: &Principal, id: Uuid, page: &Page) -> ApiResult<Value> {
    exists(tx, p.project_id, "channel", id).await?;
    let (before, limit) = page_values(page)?;
    let mut values: Vec<Value> = sqlx::query_scalar(&format!("{MESSAGE_SELECT} WHERE m.project_id=$1 AND m.channel_id=$2 AND ($3::bigint IS NULL OR m.position<$3) AND ($4::uuid IS NULL OR m.reply_to=$4 OR m.id=$4) ORDER BY m.position DESC LIMIT $5"))
        .bind(p.project_id).bind(id).bind(before).bind(page.reply_to).bind(limit+1).fetch_all(&mut **tx).await?;
    let has_more = values.len() > limit as usize;
    values.truncate(limit as usize);
    values.reverse();
    let next = values.first().and_then(|v| v.get("position")).cloned();
    Ok(
        json!({"messages":values,"cursor":head(tx,p.project_id,"channel",id).await?,"has_more":has_more,"next_before":if has_more {next} else {None}}),
    )
}
#[utoipa::path(get,path="/api/v2/projects/{project_id}/channels/{id}",responses((status=200,body=Value)),security(("bearer"=[])))]
async fn channel(
    State(state): State<AppState>,
    p: Principal,
    Path(path): Path<ResourcePath>,
) -> ApiResult<Json<Value>> {
    path_project(&p, &path)?;
    let mut tx = snapshot(&state, &p, "channel", path.id).await?;
    let ch = channel_value(&mut tx, &p, path.id).await?;
    let mut value = message_page(&mut tx, &p, path.id, &Page::default()).await?;
    value["channel"] = ch;
    tx.commit().await?;
    Ok(Json(value))
}
#[utoipa::path(get,path="/api/v2/projects/{project_id}/channels/{id}/messages",params(Page),responses((status=200,body=Value)),security(("bearer"=[])))]
async fn messages(
    State(state): State<AppState>,
    p: Principal,
    Path(path): Path<ResourcePath>,
    Query(page): Query<Page>,
) -> ApiResult<Json<Value>> {
    path_project(&p, &path)?;
    let mut tx = snapshot(&state, &p, "channel", path.id).await?;
    let value = message_page(&mut tx, &p, path.id, &page).await?;
    tx.commit().await?;
    Ok(Json(value))
}
#[utoipa::path(get,path="/api/v2/projects/{project_id}/chat/search",params(Search),responses((status=200,body=Value)),security(("bearer"=[])))]
async fn search(
    State(state): State<AppState>,
    p: Principal,
    Query(query): Query<Search>,
) -> ApiResult<Json<Value>> {
    if query.q.trim().is_empty() || query.q.len() > 500 {
        return Err(ApiError::bad("search must contain 1 to 500 bytes"));
    }
    let before = query
        .before
        .as_deref()
        .map(|s| {
            s.parse::<Uuid>()
                .map_err(|_| ApiError::bad("search before must be a message UUID"))
        })
        .transpose()?;
    let mut tx = p.transaction(&state).await?;
    if let Some(id) = query.channel_id {
        exists(&mut tx, p.project_id, "channel", id).await?;
    }
    let values:Vec<Value>=sqlx::query_scalar(&format!("{MESSAGE_SELECT} WHERE m.project_id=$1 AND m.deleted_at IS NULL AND to_tsvector('simple',m.body) @@ plainto_tsquery('simple',$2) AND ($3::uuid IS NULL OR m.channel_id=$3) AND ($4::uuid IS NULL OR (m.created_at,m.id)<(SELECT created_at,id FROM chat_messages WHERE project_id=$1 AND id=$4)) ORDER BY m.created_at DESC,m.id DESC LIMIT $5"))
        .bind(p.project_id).bind(query.q).bind(query.channel_id).bind(before).bind(query.limit.unwrap_or(50).clamp(1,100)).fetch_all(&mut *tx).await?;
    tx.commit().await?;
    Ok(Json(json!(values)))
}
#[utoipa::path(get,path="/api/v2/projects/{project_id}/boards",params(DirectoryPage),responses((status=200,body=Value)),security(("bearer"=[])))]
async fn boards(
    State(state): State<AppState>,
    p: Principal,
    Query(page): Query<DirectoryPage>,
) -> ApiResult<Json<Value>> {
    let mut tx = p.transaction(&state).await?;
    let limit = page.limit.unwrap_or(50).clamp(1, 100);
    let mut values:Vec<Value>=sqlx::query_scalar("SELECT to_jsonb(b) FROM boards b WHERE project_id=$1 AND ($2::uuid IS NULL OR (created_at,id)>(SELECT created_at,id FROM boards WHERE project_id=$1 AND id=$2)) ORDER BY created_at,id LIMIT $3")
        .bind(p.project_id).bind(page.after).bind(limit+1).fetch_all(&mut *tx).await?;
    let has_more = values.len() > limit as usize;
    values.truncate(limit as usize);
    let next_after = if has_more {
        values.last().and_then(|v| v.get("id")).cloned()
    } else {
        None
    };
    tx.commit().await?;
    Ok(Json(
        json!({"boards":values,"has_more":has_more,"next_after":next_after}),
    ))
}
#[utoipa::path(get,path="/api/v2/projects/{project_id}/boards/{id}",params(BoardPage),responses((status=200,body=Value)),security(("bearer"=[])))]
async fn board(
    State(state): State<AppState>,
    p: Principal,
    Path(path): Path<ResourcePath>,
    Query(page): Query<BoardPage>,
) -> ApiResult<Json<Value>> {
    path_project(&p, &path)?;
    let mut tx = snapshot(&state, &p, "board", path.id).await?;
    let board: Value =
        sqlx::query_scalar("SELECT to_jsonb(b) FROM boards b WHERE project_id=$1 AND id=$2")
            .bind(p.project_id)
            .bind(path.id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(ApiError::not_found)?;
    let columns:Vec<Value>=sqlx::query_scalar("SELECT to_jsonb(c)||jsonb_build_object('rank',c.rank::text) FROM board_columns c WHERE project_id=$1 AND board_id=$2 ORDER BY rank,id").bind(p.project_id).bind(path.id).fetch_all(&mut *tx).await?;
    let limit = page.limit.unwrap_or(100).clamp(1, 200);
    // Cards carry only a short preview. Full Markdown/checklists are fetched on demand.
    // Immutable creation order prevents a concurrent rank change from skipping a later page.
    let mut notes:Vec<Value>=sqlx::query_scalar("SELECT (to_jsonb(n)-'body'-'checklist')||jsonb_build_object('rank',n.rank::text,'body',left(n.body,160),'checklist','[]'::jsonb,'checklist_count',jsonb_array_length(n.checklist),'summary',true) FROM notes n WHERE n.project_id=$1 AND n.board_id=$2 AND ($3::uuid IS NULL OR (n.created_at,n.id)<(SELECT created_at,id FROM notes WHERE project_id=$1 AND board_id=$2 AND id=$3)) ORDER BY n.created_at DESC,n.id DESC LIMIT $4")
        .bind(p.project_id).bind(path.id).bind(page.before).bind(limit+1).fetch_all(&mut *tx).await?;
    let has_more = notes.len() > limit as usize;
    notes.truncate(limit as usize);
    let next_before = if has_more {
        notes.last().and_then(|v| v.get("id")).cloned()
    } else {
        None
    };
    let cursor = head(&mut tx, p.project_id, "board", path.id).await?;
    tx.commit().await?;
    Ok(Json(
        json!({"board":board,"columns":columns,"notes":notes,"cursor":cursor,"has_more":has_more,"next_before":next_before}),
    ))
}
#[utoipa::path(get,path="/api/v2/projects/{project_id}/notes/{id}",responses((status=200,body=Value)),security(("bearer"=[])))]
async fn note(
    State(state): State<AppState>,
    p: Principal,
    Path(path): Path<ResourcePath>,
) -> ApiResult<Json<Value>> {
    path_project(&p, &path)?;
    let mut tx = p.transaction(&state).await?;
    let board: Uuid =
        sqlx::query_scalar("SELECT board_id FROM notes WHERE project_id=$1 AND id=$2")
            .bind(p.project_id)
            .bind(path.id)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(ApiError::not_found)?;
    lock_resource(&mut tx, p.project_id, "board", board, false).await?;
    let note = note_value(&mut tx, p.project_id, path.id).await?;
    let comments:Vec<Value>=sqlx::query_scalar("SELECT to_jsonb(c)||jsonb_build_object('author_name',u.display_name) FROM note_comments c JOIN users u ON u.id=c.author_id WHERE c.project_id=$1 AND c.note_id=$2 ORDER BY c.created_at,c.id").bind(p.project_id).bind(path.id).fetch_all(&mut *tx).await?;
    let linked_messages:Vec<Value>=sqlx::query_scalar(&format!("{MESSAGE_SELECT} JOIN chat_note_links l ON l.project_id=m.project_id AND l.chat_message_id=m.id WHERE l.project_id=$1 AND l.note_id=$2 ORDER BY m.created_at,m.id")).bind(p.project_id).bind(path.id).fetch_all(&mut *tx).await?;
    let sessions:Vec<Value>=sqlx::query_scalar("SELECT jsonb_build_object('id',s.id,'title',s.title,'project_id',s.project_id,'created_at',s.created_at) FROM sessions s JOIN note_session_links l ON l.project_id=s.project_id AND l.session_id=s.id WHERE l.project_id=$1 AND l.note_id=$2 ORDER BY s.created_at,s.id").bind(p.project_id).bind(path.id).fetch_all(&mut *tx).await?;
    // This cursor covers note state, comments and link membership. Linked chat/session
    // bodies and display titles are reference enrichment governed by their own streams.
    let cursor = head(&mut tx, p.project_id, "board", board).await?;
    tx.commit().await?;
    Ok(Json(
        json!({"note":note,"comments":comments,"links":{"messages":linked_messages,"sessions":sessions},"cursor":cursor}),
    ))
}
#[utoipa::path(get,path="/api/v2/projects/{project_id}/notes/{id}/revisions",responses((status=200,body=Value)),security(("bearer"=[])))]
async fn note_revisions(
    State(state): State<AppState>,
    p: Principal,
    Path(path): Path<ResourcePath>,
) -> ApiResult<Json<Value>> {
    path_project(&p, &path)?;
    let mut tx = p.transaction(&state).await?;
    exists(&mut tx, p.project_id, "note", path.id).await?;
    let values:Vec<Value>=sqlx::query_scalar("SELECT to_jsonb(r) FROM note_revisions r WHERE project_id=$1 AND note_id=$2 ORDER BY created_at DESC,version DESC,placement_version DESC LIMIT 100").bind(p.project_id).bind(path.id).fetch_all(&mut *tx).await?;
    tx.commit().await?;
    Ok(Json(json!(values)))
}

fn text<'a>(value: &'a Value, key: &str, max: usize) -> ApiResult<&'a str> {
    let s = value
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| ApiError::bad(format!("{key} must be text")))?;
    if s.trim().is_empty() || s.chars().count() > max {
        return Err(ApiError::bad(format!(
            "{key} must contain 1 to {max} characters"
        )));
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
fn expected(value: &Value, key: &str) -> ApiResult<i64> {
    value
        .get(key)
        .and_then(Value::as_i64)
        .filter(|v| *v > 0)
        .ok_or_else(|| ApiError::bad(format!("{key} must be a positive revision")))
}
fn cas(current: &Value, payload: &Value, key: &str, expected_key: &str) -> ApiResult<()> {
    if current.get(key).and_then(Value::as_i64) != Some(expected(payload, expected_key)?) {
        return Err(ApiError::conflict_data(
            "resource changed; compare the current state with your draft",
            current.clone(),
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
            .ok_or_else(|| {
                ApiError::bad(format!("{key} must be finite and between {min} and {max}"))
            }),
    }
}
fn board_id(note: &Value) -> ApiResult<Uuid> {
    uuid(note, "board_id")
}
async fn revision(tx: &mut Tx<'_>, p: &Principal, current: &Value) -> ApiResult<()> {
    sqlx::query("INSERT INTO note_revisions(project_id,note_id,version,placement_version,snapshot,actor_id) VALUES($1,$2,$3,$4,$5,$6) ON CONFLICT DO NOTHING")
        .bind(p.project_id).bind(uuid(current,"id")?).bind(current["version"].as_i64()).bind(current["placement_version"].as_i64()).bind(current).bind(p.user_id).execute(&mut **tx).await?;
    Ok(())
}
async fn emit(
    tx: &mut Tx<'_>,
    p: &Principal,
    stream: &str,
    id: Uuid,
    kind: &str,
    data: Value,
) -> ApiResult<Value> {
    realtime::emit(tx, p.project_id, stream, id, kind, data)
        .await
        .map_err(|e| {
            tracing::warn!(error=%e,"writing collaboration event");
            ApiError::unavailable("event store unavailable")
        })
}
// Receipts acknowledge the entity once. Durable envelopes are replayed independently;
// embedding their payloads again can turn a valid entity into an oversized WS ACK.
fn event_reference(mut event: Value) -> Value {
    if let Some(envelope) = event.as_object_mut() {
        envelope.remove("data");
    }
    event
}
async fn event_result(
    tx: &mut Tx<'_>,
    p: &Principal,
    cmd: &Command,
    stream: &str,
    resource: Uuid,
    kind: &str,
    mut result: Value,
) -> ApiResult<Value> {
    result["command_id"] = json!(cmd.id);
    result["actor_id"] = json!(p.user_id);
    let event = emit(tx, p, stream, resource, kind, result.clone()).await?;
    let activity = emit(
        tx,
        p,
        "project",
        p.project_id,
        "project.activity",
        json!({"action":cmd.operation,"actor_id":p.user_id,"resource_id":resource,"data":result}),
    )
    .await?;
    result["events"] = json!([event_reference(event), event_reference(activity)]);
    Ok(result)
}

pub async fn execute(state: &AppState, principal: &Principal, cmd: Command) -> ApiResult<Value> {
    if !cmd.payload.is_object() || serde_json::to_vec(&cmd.payload)?.len() > 96_000 {
        return Err(ApiError::bad(
            "command payload must be an object of at most 96000 bytes",
        ));
    }
    let p = principal.refresh(state).await?;
    if cmd.operation != "chat.read" {
        p.control()?;
    }
    let digest = hex::encode(Sha256::digest(serde_json::to_vec(
        &json!({"operation":cmd.operation,"resource_id":cmd.resource_id,"payload":cmd.payload}),
    )?));
    let mut tx = p.transaction(state).await?;
    // A dedicated key serializes identical IDs even if a malicious retry changes resource_id.
    lock_key(
        &mut tx,
        &format!("starkbot:receipt:{}:{}:{}", p.project_id, p.user_id, cmd.id),
        true,
    )
    .await?;
    if let Some(row)=sqlx::query("SELECT request_digest,result FROM command_receipts WHERE project_id=$1 AND actor_id=$2 AND command_id=$3")
        .bind(p.project_id).bind(p.user_id).bind(cmd.id).fetch_optional(&mut *tx).await? {
        if row.try_get::<String,_>("request_digest")?!=digest { return Err(ApiError::conflict("command ID was already used with a different request")); }
        let result=row.try_get("result")?;
        tx.commit().await?;
        return Ok(result);
    }
    let stream = match cmd.operation.as_str() {
        "channel.create" | "board.create" => "project",
        op if op.starts_with("chat.") => "channel",
        op if op.starts_with("board.")
            || op.starts_with("column.")
            || op.starts_with("note.")
            || op == "link.create" =>
        {
            "board"
        }
        _ => return Err(ApiError::bad("unsupported collaboration operation")),
    };
    lock_resource(&mut tx, p.project_id, stream, cmd.resource_id, true).await?;
    let result = apply(&mut tx, &p, &cmd).await?;
    sqlx::query("INSERT INTO command_receipts(project_id,actor_id,command_id,request_digest,result) VALUES($1,$2,$3,$4,$5)")
        .bind(p.project_id).bind(p.user_id).bind(cmd.id).bind(digest).bind(&result).execute(&mut *tx).await?;
    sqlx::query("INSERT INTO collaboration_audit(id,project_id,actor_id,credential_id,action,resource_id,data) VALUES($1,$2,$3,$4,$5,$6,$7)")
        .bind(Uuid::new_v4()).bind(p.project_id).bind(p.user_id).bind(p.credential_id).bind(&cmd.operation).bind(cmd.resource_id).bind(json!({"command_id":cmd.id})).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(result)
}

async fn apply(tx: &mut Tx<'_>, p: &Principal, cmd: &Command) -> ApiResult<Value> {
    let body = &cmd.payload;
    if matches!(cmd.operation.as_str(), "channel.create" | "board.create")
        && body.get("project_id").is_some()
    {
        return Err(ApiError::bad("project scope comes from the request path"));
    }
    let resource = cmd.resource_id;
    match cmd.operation.as_str() {
        "channel.create" => {
            exists(tx, p.project_id, "project", resource).await?;
            let name = text(body, "name", 100)?;
            let id = Uuid::new_v4();
            sqlx::query("INSERT INTO channels(id,project_id,name,created_by) VALUES($1,$2,$3,$4)")
                .bind(id)
                .bind(p.project_id)
                .bind(name)
                .bind(p.user_id)
                .execute(&mut **tx)
                .await?;
            let value = channel_value(tx, p, id).await?;
            event_result(
                tx,
                p,
                cmd,
                "project",
                p.project_id,
                "project.channel_created",
                json!({"channel":value}),
            )
            .await
        }
        "chat.send" => {
            exists(tx, p.project_id, "channel", resource).await?;
            let message_body = text(body, "body", 32000)?;
            let reply = optional_uuid(body, "reply_to")?;
            if let Some(reply) = reply {
                let target = message_value(tx, p.project_id, reply).await?;
                if uuid(&target, "channel_id")? != resource {
                    return Err(ApiError::not_found());
                }
            }
            let id = Uuid::new_v4();
            let position = realtime::head(tx, p.project_id, "channel", resource)
                .await
                .map_err(|_| ApiError::unavailable("event store unavailable"))?
                .checked_add(1)
                .ok_or_else(|| ApiError::conflict("channel position exhausted"))?;
            sqlx::query("INSERT INTO chat_messages(id,project_id,channel_id,author_id,body,reply_to,position) VALUES($1,$2,$3,$4,$5,$6,$7)")
                .bind(id).bind(p.project_id).bind(resource).bind(p.user_id).bind(message_body).bind(reply).bind(position).execute(&mut **tx).await?;
            let value = message_value(tx, p.project_id, id).await?;
            event_result(
                tx,
                p,
                cmd,
                "channel",
                resource,
                "chat.message_created",
                json!({"message":value}),
            )
            .await
        }
        "chat.edit" | "chat.delete" => {
            exists(tx, p.project_id, "channel", resource).await?;
            let id = uuid(body, "message_id")?;
            let current = message_value(tx, p.project_id, id).await?;
            if uuid(&current, "channel_id")? != resource {
                return Err(ApiError::not_found());
            }
            let author = uuid(&current, "author_id")?;
            if author != p.user_id && p.role != "admin" {
                return Err(forbidden(
                    "only the author or a project administrator can edit this message",
                ));
            }
            cas(&current, body, "version", "expected_version")?;
            if !current["deleted_at"].is_null() {
                return Err(ApiError::conflict_data(
                    "message was deleted",
                    current,
                    body.clone(),
                ));
            }
            let deleting = cmd.operation == "chat.delete";
            let new_body = if deleting {
                ""
            } else {
                text(body, "body", 32000)?
            };
            sqlx::query("INSERT INTO chat_message_revisions(project_id,message_id,version,body,actor_id) SELECT project_id,id,version,body,$3 FROM chat_messages WHERE project_id=$1 AND id=$2")
                .bind(p.project_id).bind(id).bind(p.user_id).execute(&mut **tx).await?;
            sqlx::query("UPDATE chat_messages SET body=$3,version=version+1,edited_at=now(),deleted_at=CASE WHEN $4 THEN now() ELSE NULL END WHERE project_id=$1 AND id=$2")
                .bind(p.project_id).bind(id).bind(new_body).bind(deleting).execute(&mut **tx).await?;
            let value = message_value(tx, p.project_id, id).await?;
            event_result(tx,p,cmd,"channel",resource,if deleting {"chat.message_deleted"} else {"chat.message_updated"},json!({"message":value,"moderated_by":if author!=p.user_id {Some(p.user_id)} else {None}})).await
        }
        "chat.read" => {
            exists(tx, p.project_id, "channel", resource).await?;
            let requested = match body.get("position") {
                Some(Value::String(s)) => s.parse::<i64>().ok(),
                Some(v) => v.as_i64(),
                None => None,
            }
            .filter(|v| *v >= 0)
            .ok_or_else(|| ApiError::bad("position must be a nonnegative decimal integer"))?;
            let current_head = realtime::head(tx, p.project_id, "channel", resource)
                .await
                .map_err(|_| ApiError::unavailable("event store unavailable"))?;
            if requested > current_head {
                return Err(ApiError::bad("read position exceeds channel head"));
            }
            let position:i64=sqlx::query_scalar("INSERT INTO chat_read_positions(project_id,channel_id,user_id,position) VALUES($1,$2,$3,$4) ON CONFLICT(project_id,channel_id,user_id) DO UPDATE SET position=GREATEST(chat_read_positions.position,excluded.position),updated_at=now() RETURNING position")
                .bind(p.project_id).bind(resource).bind(p.user_id).bind(requested).fetch_one(&mut **tx).await?;
            let value =
                json!({"channel_id":resource,"user_id":p.user_id,"position":position.to_string()});
            // Read cursors are actor-private state, never shared replay or unread activity.
            Ok(json!({"read_position":value,"command_id":cmd.id,"actor_id":p.user_id,"events":[]}))
        }
        "board.create" => {
            exists(tx, p.project_id, "project", resource).await?;
            let id = Uuid::new_v4();
            sqlx::query("INSERT INTO boards(id,project_id,name,created_by) VALUES($1,$2,$3,$4)")
                .bind(id)
                .bind(p.project_id)
                .bind(text(body, "name", 100)?)
                .bind(p.user_id)
                .execute(&mut **tx)
                .await?;
            for (index, name) in ["Backlog", "Ready", "In Progress", "Review", "Done"]
                .into_iter()
                .enumerate()
            {
                sqlx::query("INSERT INTO board_columns(id,project_id,board_id,name,rank) VALUES($1,$2,$3,$4,$5)")
                    .bind(Uuid::new_v4()).bind(p.project_id).bind(id).bind(name).bind((index as i64+1)*RANK_STEP).execute(&mut **tx).await?;
            }
            let value: Value = sqlx::query_scalar(
                "SELECT to_jsonb(b) FROM boards b WHERE project_id=$1 AND id=$2",
            )
            .bind(p.project_id)
            .bind(id)
            .fetch_one(&mut **tx)
            .await?;
            let columns:Vec<Value>=sqlx::query_scalar("SELECT to_jsonb(c)||jsonb_build_object('rank',c.rank::text) FROM board_columns c WHERE project_id=$1 AND board_id=$2 ORDER BY rank,id").bind(p.project_id).bind(id).fetch_all(&mut **tx).await?;
            event_result(
                tx,
                p,
                cmd,
                "board",
                id,
                "board.created",
                json!({"board":value,"columns":columns}),
            )
            .await
        }
        "board.update" => {
            exists(tx, p.project_id, "board", resource).await?;
            let current: Value = sqlx::query_scalar(
                "SELECT to_jsonb(b) FROM boards b WHERE project_id=$1 AND id=$2",
            )
            .bind(p.project_id)
            .bind(resource)
            .fetch_one(&mut **tx)
            .await?;
            cas(&current, body, "version", "expected_version")?;
            let value:Value=sqlx::query_scalar("UPDATE boards b SET name=$3,version=version+1 WHERE project_id=$1 AND id=$2 RETURNING to_jsonb(b)")
                .bind(p.project_id).bind(resource).bind(text(body,"name",100)?).fetch_one(&mut **tx).await?;
            event_result(
                tx,
                p,
                cmd,
                "board",
                resource,
                "board.updated",
                json!({"board":value}),
            )
            .await
        }
        "column.create" => {
            exists(tx, p.project_id, "board", resource).await?;
            let count: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM board_columns WHERE project_id=$1 AND board_id=$2",
            )
            .bind(p.project_id)
            .bind(resource)
            .fetch_one(&mut **tx)
            .await?;
            if count >= 100 {
                return Err(ApiError::conflict("a board supports at most 100 columns"));
            }
            let id = Uuid::new_v4();
            let rank = rank_for(tx, p, resource, None, id, body, true).await?;
            sqlx::query(
                "INSERT INTO board_columns(id,project_id,board_id,name,rank) VALUES($1,$2,$3,$4,$5)",
            )
            .bind(id)
            .bind(p.project_id)
            .bind(resource)
            .bind(text(body, "name", 100)?)
            .bind(rank)
            .execute(&mut **tx)
            .await?;
            let value = column_value(tx, p.project_id, id).await?;
            event_result(
                tx,
                p,
                cmd,
                "board",
                resource,
                "board.column_created",
                json!({"column":value}),
            )
            .await
        }
        "column.update" | "column.move" | "column.delete" => {
            exists(tx, p.project_id, "board", resource).await?;
            let id = uuid(body, "column_id")?;
            let current = column_value(tx, p.project_id, id).await?;
            if uuid(&current, "board_id")? != resource {
                return Err(ApiError::not_found());
            }
            cas(&current, body, "version", "expected_version")?;
            if cmd.operation == "column.delete" {
                let count: i64 = sqlx::query_scalar(
                    "SELECT count(*) FROM board_columns WHERE project_id=$1 AND board_id=$2",
                )
                .bind(p.project_id)
                .bind(resource)
                .fetch_one(&mut **tx)
                .await?;
                if count <= 1 {
                    return Err(ApiError::conflict(
                        "a board must retain at least one column",
                    ));
                }
                let target = optional_uuid(body, "move_to_column_id")?;
                loop {
                    // Moving removes these rows from the source column; the next bounded
                    // batch therefore starts at the same index without an OFFSET scan.
                    let notes:Vec<Value>=sqlx::query_scalar(&format!("{NOTE_SELECT} WHERE n.project_id=$1 AND n.board_id=$2 AND n.column_id=$3 ORDER BY n.rank,n.id LIMIT 10")).bind(p.project_id).bind(resource).bind(id).fetch_all(&mut **tx).await?;
                    if notes.is_empty() {
                        break;
                    }
                    let target = target.ok_or_else(|| {
                        ApiError::conflict("move_to_column_id is required for a nonempty column")
                    })?;
                    valid_column(tx, p.project_id, resource, target).await?;
                    if target == id {
                        return Err(ApiError::bad("destination must be a different column"));
                    }
                    for note in notes {
                        let note_id = uuid(&note, "id")?;
                        revision(tx, p, &note).await?;
                        let rank =
                            rank_for(tx, p, resource, Some(target), note_id, &json!({}), false)
                                .await?;
                        sqlx::query("UPDATE notes SET column_id=$3,rank=$4,placement_version=placement_version+1,updated_at=now() WHERE project_id=$1 AND id=$2")
                            .bind(p.project_id).bind(note_id).bind(target).bind(rank).execute(&mut **tx).await?;
                        let moved = note_value(tx, p.project_id, note_id).await?;
                        emit(
                            tx,
                            p,
                            "board",
                            resource,
                            "board.note_moved",
                            json!({"note":moved}),
                        )
                        .await?;
                    }
                }
                sqlx::query("DELETE FROM board_columns WHERE project_id=$1 AND id=$2")
                    .bind(p.project_id)
                    .bind(id)
                    .execute(&mut **tx)
                    .await?;
                return event_result(
                    tx,
                    p,
                    cmd,
                    "board",
                    resource,
                    "board.column_deleted",
                    json!({"column":current,"deleted_column_id":id}),
                )
                .await;
            }
            if cmd.operation == "column.update" {
                sqlx::query(
                    "UPDATE board_columns SET name=$3,version=version+1 WHERE project_id=$1 AND id=$2",
                )
                .bind(p.project_id)
                .bind(id)
                .bind(text(body, "name", 100)?)
                .execute(&mut **tx)
                .await?;
            } else {
                let rank = rank_for(tx, p, resource, None, id, body, true).await?;
                sqlx::query(
                    "UPDATE board_columns SET rank=$3,version=version+1 WHERE project_id=$1 AND id=$2",
                )
                .bind(p.project_id)
                .bind(id)
                .bind(rank)
                .execute(&mut **tx)
                .await?;
            }
            let value = column_value(tx, p.project_id, id).await?;
            event_result(
                tx,
                p,
                cmd,
                "board",
                resource,
                if cmd.operation == "column.move" {
                    "board.column_moved"
                } else {
                    "board.column_updated"
                },
                json!({"column":value}),
            )
            .await
        }
        "note.create" => {
            exists(tx, p.project_id, "board", resource).await?;
            let id = Uuid::new_v4();
            let column=match optional_uuid(body,"column_id")? {
                Some(id)=>id,
                None=>sqlx::query_scalar("SELECT id FROM board_columns WHERE project_id=$1 AND board_id=$2 ORDER BY rank,id LIMIT 1").bind(p.project_id).bind(resource).fetch_one(&mut **tx).await?,
            };
            valid_column(tx, p.project_id, resource, column).await?;
            let title = text(body, "title", 300)?;
            let note_body = optional_text(body, "body", "", 64000)?;
            let color = optional_text(body, "color", "yellow", 32)?;
            if color.trim().is_empty() {
                return Err(ApiError::bad("color cannot be empty"));
            }
            let x = coordinate(body, "x", 0.0, -1_000_000.0, 1_000_000.0)?;
            let y = coordinate(body, "y", 0.0, -1_000_000.0, 1_000_000.0)?;
            let rank = rank_for(tx, p, resource, Some(column), id, body, false).await?;
            sqlx::query("INSERT INTO notes(id,project_id,board_id,column_id,title,body,color,x,y,rank,created_by) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11)")
                .bind(id).bind(p.project_id).bind(resource).bind(column).bind(title).bind(note_body).bind(color).bind(x).bind(y).bind(rank).bind(p.user_id).execute(&mut **tx).await?;
            let value = note_value(tx, p.project_id, id).await?;
            event_result(
                tx,
                p,
                cmd,
                "board",
                resource,
                "board.note_created",
                json!({"note":value}),
            )
            .await
        }
        "note.update" | "note.move" | "note.archive" | "note.comment" | "link.create" => {
            let id = uuid(body, "note_id")?;
            let current = note_value(tx, p.project_id, id).await?;
            if board_id(&current)? != resource {
                return Err(ApiError::not_found());
            }
            match cmd.operation.as_str() {
                "note.update" => {
                    cas(&current, body, "version", "expected_version")?;
                    revision(tx, p, &current).await?;
                    update_note(tx, p, id, &current, body).await?;
                    let value = note_value(tx, p.project_id, id).await?;
                    event_result(
                        tx,
                        p,
                        cmd,
                        "board",
                        resource,
                        "board.note_updated",
                        json!({"note":value}),
                    )
                    .await
                }
                "note.move" => {
                    cas(
                        &current,
                        body,
                        "placement_version",
                        "expected_placement_version",
                    )?;
                    // Every note belongs to a column; an explicit null is a client error,
                    // never a silent no-op that reports the unchanged column as success.
                    if body.get("column_id").is_some_and(Value::is_null) {
                        return Err(ApiError::bad(
                            "column_id must be a column UUID; omit it to keep the current column",
                        ));
                    }
                    let column =
                        optional_uuid(body, "column_id")?.unwrap_or(uuid(&current, "column_id")?);
                    valid_column(tx, p.project_id, resource, column).await?;
                    let x = coordinate(
                        body,
                        "x",
                        current["x"].as_f64().unwrap_or(0.0),
                        -1_000_000.0,
                        1_000_000.0,
                    )?;
                    let y = coordinate(
                        body,
                        "y",
                        current["y"].as_f64().unwrap_or(0.0),
                        -1_000_000.0,
                        1_000_000.0,
                    )?;
                    let width = coordinate(
                        body,
                        "width",
                        current["width"].as_f64().unwrap_or(240.0),
                        80.0,
                        4000.0,
                    )?;
                    let height = coordinate(
                        body,
                        "height",
                        current["height"].as_f64().unwrap_or(160.0),
                        60.0,
                        4000.0,
                    )?;
                    let rank = if column != uuid(&current, "column_id")?
                        || body.get("before_id").is_some()
                        || body.get("after_id").is_some()
                    {
                        rank_for(tx, p, resource, Some(column), id, body, false).await?
                    } else {
                        current["rank"]
                            .as_str()
                            .and_then(|s| s.parse::<i64>().ok())
                            .ok_or_else(|| ApiError::bad("stored rank invalid"))?
                    };
                    revision(tx, p, &current).await?;
                    sqlx::query("UPDATE notes SET column_id=$3,x=$4,y=$5,width=$6,height=$7,rank=$8,placement_version=placement_version+1,updated_at=now() WHERE project_id=$1 AND id=$2")
                        .bind(p.project_id).bind(id).bind(column).bind(x).bind(y).bind(width).bind(height).bind(rank).execute(&mut **tx).await?;
                    let value = note_value(tx, p.project_id, id).await?;
                    event_result(
                        tx,
                        p,
                        cmd,
                        "board",
                        resource,
                        "board.note_moved",
                        json!({"note":value}),
                    )
                    .await
                }
                "note.archive" => {
                    cas(&current, body, "version", "expected_version")?;
                    let archived = match body.get("archived") {
                        None => true,
                        Some(v) => v
                            .as_bool()
                            .ok_or_else(|| ApiError::bad("archived must be boolean"))?,
                    };
                    revision(tx, p, &current).await?;
                    sqlx::query("UPDATE notes SET archived=$3,version=version+1,updated_at=now() WHERE project_id=$1 AND id=$2").bind(p.project_id).bind(id).bind(archived).execute(&mut **tx).await?;
                    let value = note_value(tx, p.project_id, id).await?;
                    event_result(
                        tx,
                        p,
                        cmd,
                        "board",
                        resource,
                        "board.note_archived",
                        json!({"note":value}),
                    )
                    .await
                }
                "note.comment" => {
                    let comment_id = Uuid::new_v4();
                    sqlx::query("INSERT INTO note_comments(id,project_id,note_id,author_id,body) VALUES($1,$2,$3,$4,$5)")
                        .bind(comment_id).bind(p.project_id).bind(id).bind(p.user_id).bind(text(body,"body",32000)?).execute(&mut **tx).await?;
                    let comment:Value=sqlx::query_scalar("SELECT to_jsonb(c)||jsonb_build_object('author_name',u.display_name) FROM note_comments c JOIN users u ON u.id=c.author_id WHERE c.project_id=$1 AND c.id=$2").bind(p.project_id).bind(comment_id).fetch_one(&mut **tx).await?;
                    event_result(
                        tx,
                        p,
                        cmd,
                        "board",
                        resource,
                        "board.note_commented",
                        json!({"comment":comment,"note_id":id}),
                    )
                    .await
                }
                _ => {
                    let session = optional_uuid(body, "session_id")?;
                    let message = optional_uuid(body, "chat_message_id")?;
                    let link = match (session, message) {
                        (Some(session), None) => {
                            exists(tx, p.project_id, "session", session).await?;
                            sqlx::query("INSERT INTO note_session_links(project_id,note_id,session_id,created_by) VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING").bind(p.project_id).bind(id).bind(session).bind(p.user_id).execute(&mut **tx).await?;
                            json!({"note_id":id,"session_id":session})
                        }
                        (None, Some(message)) => {
                            message_value(tx, p.project_id, message).await?;
                            sqlx::query("INSERT INTO chat_note_links(project_id,note_id,chat_message_id,created_by) VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING").bind(p.project_id).bind(id).bind(message).bind(p.user_id).execute(&mut **tx).await?;
                            json!({"note_id":id,"chat_message_id":message})
                        }
                        _ => {
                            return Err(ApiError::bad(
                                "provide exactly one session_id or chat_message_id",
                            ));
                        }
                    };
                    event_result(
                        tx,
                        p,
                        cmd,
                        "board",
                        resource,
                        "board.link_created",
                        json!({"link":link}),
                    )
                    .await
                }
            }
        }
        _ => Err(ApiError::bad("unsupported collaboration operation")),
    }
}

fn optional_text<'a>(
    body: &'a Value,
    key: &str,
    fallback: &'a str,
    max: usize,
) -> ApiResult<&'a str> {
    match body.get(key) {
        None => Ok(fallback),
        Some(Value::String(s)) if s.chars().count() <= max => Ok(s),
        _ => Err(ApiError::bad(format!(
            "{key} must be text with at most {max} characters"
        ))),
    }
}
async fn valid_column(tx: &mut Tx<'_>, project: Uuid, board: Uuid, column: Uuid) -> ApiResult<()> {
    if !sqlx::query_scalar::<_, bool>(
        "SELECT EXISTS(SELECT 1 FROM board_columns WHERE project_id=$1 AND board_id=$2 AND id=$3)",
    )
    .bind(project)
    .bind(board)
    .bind(column)
    .fetch_one(&mut **tx)
    .await?
    {
        return Err(ApiError::not_found());
    }
    Ok(())
}
async fn update_note(
    tx: &mut Tx<'_>,
    p: &Principal,
    id: Uuid,
    current: &Value,
    body: &Value,
) -> ApiResult<()> {
    let title = optional_text(body, "title", current["title"].as_str().unwrap_or(""), 300)?;
    if title.trim().is_empty() {
        return Err(ApiError::bad("title cannot be empty"));
    }
    let content = optional_text(body, "body", current["body"].as_str().unwrap_or(""), 64000)?;
    let color = optional_text(
        body,
        "color",
        current["color"].as_str().unwrap_or("yellow"),
        32,
    )?;
    if color.trim().is_empty() {
        return Err(ApiError::bad("color cannot be empty"));
    }
    let assignee = if body.get("assignee_id").is_some() {
        optional_uuid(body, "assignee_id")?
    } else {
        optional_uuid(current, "assignee_id")?
    };
    if let Some(assignee) = assignee {
        let active:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM project_memberships m JOIN users u ON u.id=m.user_id WHERE m.project_id=$1 AND m.user_id=$2 AND m.status='active' AND u.disabled_at IS NULL)").bind(p.project_id).bind(assignee).fetch_one(&mut **tx).await?;
        if !active {
            return Err(ApiError::bad(
                "assignee must be an active member of this project",
            ));
        }
    }
    let due = if body.get("due_date").is_some() {
        &body["due_date"]
    } else {
        &current["due_date"]
    };
    let due = if due.is_null() {
        None
    } else {
        let date = due
            .as_str()
            .ok_or_else(|| ApiError::bad("due_date must be YYYY-MM-DD or null"))?;
        Some(
            chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")
                .map_err(|_| ApiError::bad("due_date must be YYYY-MM-DD or null"))?,
        )
    };
    let labels = body.get("labels").unwrap_or(&current["labels"]);
    let labels_array = labels
        .as_array()
        .filter(|v| v.len() <= 32)
        .ok_or_else(|| ApiError::bad("labels must be an array of at most 32 strings"))?;
    if labels_array.iter().any(|v| {
        v.as_str()
            .is_none_or(|s| s.trim().is_empty() || s.chars().count() > 64)
    }) {
        return Err(ApiError::bad(
            "labels must contain nonempty strings of at most 64 characters",
        ));
    }
    let checklist = body.get("checklist").unwrap_or(&current["checklist"]);
    let items = checklist
        .as_array()
        .filter(|v| v.len() <= 100)
        .ok_or_else(|| ApiError::bad("checklist must be an array of at most 100 items"))?;
    let mut ids = std::collections::HashSet::new();
    for item in items {
        let item_id = text(item, "id", 100)?;
        text(item, "text", 500)?;
        if item.get("checked").and_then(Value::as_bool).is_none() || !ids.insert(item_id) {
            return Err(ApiError::bad(
                "checklist items need unique id, text and boolean checked",
            ));
        }
    }
    sqlx::query("UPDATE notes SET title=$3,body=$4,color=$5,assignee_id=$6,due_date=$7,labels=$8,checklist=$9,version=version+1,updated_at=now() WHERE project_id=$1 AND id=$2")
        .bind(p.project_id).bind(id).bind(title).bind(content).bind(color).bind(assignee).bind(due).bind(labels).bind(checklist).execute(&mut **tx).await?;
    Ok(())
}

// Resolve current neighboring IDs with bounded indexed queries while the board lock is held.
// Rebalance is local to the destination column and emits bounded rank-only batches.
async fn rank_for(
    tx: &mut Tx<'_>,
    p: &Principal,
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
    let predicate = if columns {
        " AND $4::uuid IS NULL"
    } else {
        " AND column_id=$4"
    };
    for pass in 0..2 {
        let (lower, upper) = rank_bounds(
            tx,
            p.project_id,
            board,
            column,
            moving,
            before,
            after,
            columns,
            payload,
        )
        .await?;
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
            "WITH ordered AS (SELECT id,row_number() OVER(ORDER BY rank,id)*$3::bigint AS new_rank FROM {table} WHERE project_id=$1 AND board_id=$2{predicate}) UPDATE {table} t SET rank=o.new_rank FROM ordered o WHERE t.project_id=$1 AND t.id=o.id"
        );
        sqlx::query(&rebalance)
            .bind(p.project_id)
            .bind(board)
            .bind(RANK_STEP)
            .bind(column)
            .execute(&mut **tx)
            .await?;
        let mut after_id: Option<Uuid> = None;
        loop {
            let sql = format!(
                "SELECT id,rank FROM {table} WHERE project_id=$1 AND board_id=$2 AND ($3::uuid IS NULL OR id>$3){predicate} ORDER BY id LIMIT 200"
            );
            let rows = sqlx::query(&sql)
                .bind(p.project_id)
                .bind(board)
                .bind(after_id)
                .bind(column)
                .fetch_all(&mut **tx)
                .await?;
            if rows.is_empty() {
                break;
            }
            let mut placements = Vec::with_capacity(rows.len());
            for row in &rows {
                let id: Uuid = row.try_get("id")?;
                placements.push(json!({"id":id,"rank":row.try_get::<i64,_>("rank")?.to_string()}));
                after_id = Some(id);
            }
            emit(
                tx,
                p,
                "board",
                board,
                if columns {
                    "board.columns_rebalanced"
                } else {
                    "board.notes_rebalanced"
                },
                json!({"placements":placements}),
            )
            .await?;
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

async fn rank_bounds(
    tx: &mut Tx<'_>,
    project: Uuid,
    board: Uuid,
    column: Option<Uuid>,
    moving: Uuid,
    before: Option<Uuid>,
    after: Option<Uuid>,
    columns: bool,
    draft: &Value,
) -> ApiResult<(i64, Option<i64>)> {
    let table = if columns { "board_columns" } else { "notes" };
    let predicate = if columns {
        " AND $4::uuid IS NULL"
    } else {
        " AND column_id=$4"
    };
    let base = format!(
        "SELECT id,rank FROM {table} WHERE project_id=$1 AND board_id=$2 AND id<>$3{predicate}"
    );
    let anchor = after.or(before);
    let Some(anchor) = anchor else {
        let sql = format!("{base} ORDER BY rank DESC,id DESC LIMIT 1");
        let rank = sqlx::query(&sql)
            .bind(project)
            .bind(board)
            .bind(moving)
            .bind(column)
            .fetch_optional(&mut **tx)
            .await?
            .map(|r| r.try_get::<i64, _>("rank"))
            .transpose()?
            .unwrap_or(0);
        return Ok((rank, None));
    };
    let sql = format!("{base} AND id=$5");
    let row = sqlx::query(&sql)
        .bind(project)
        .bind(board)
        .bind(moving)
        .bind(column)
        .bind(anchor)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or_else(ApiError::not_found)?;
    let anchor_rank: i64 = row.try_get("rank")?;
    let sql = if after.is_some() {
        format!("{base} AND (rank,id)>($5,$6) ORDER BY rank,id LIMIT 1")
    } else {
        format!("{base} AND (rank,id)<($5,$6) ORDER BY rank DESC,id DESC LIMIT 1")
    };
    let neighbor = sqlx::query(&sql)
        .bind(project)
        .bind(board)
        .bind(moving)
        .bind(column)
        .bind(anchor_rank)
        .bind(anchor)
        .fetch_optional(&mut **tx)
        .await?;
    if let (Some(before), Some(_)) = (before, after) {
        if neighbor
            .as_ref()
            .map(|r| r.try_get::<Uuid, _>("id"))
            .transpose()?
            != Some(before)
        {
            return Err(ApiError::conflict_data(
                "ordering neighbors changed; compare and retry",
                json!({"after_id":anchor,"next_id":neighbor.as_ref().map(|r|r.try_get::<Uuid,_>("id")).transpose()?}),
                draft.clone(),
            ));
        }
    }
    let neighbor_rank = neighbor.map(|r| r.try_get::<i64, _>("rank")).transpose()?;
    if after.is_some() {
        Ok((anchor_rank, neighbor_rank))
    } else {
        Ok((neighbor_rank.unwrap_or(0), Some(anchor_rank)))
    }
}
