//! Agent Chat: a bot's sessions, runs, approvals, steering, queued inputs, plans, todos
//! and its shared workspace, under `/api/v3/bots/{bot_id}/...`. Every user reads every
//! bot's Agent Chat; contributing (sessions, messages, steering, approvals, cancel,
//! reconcile, workspace release) needs control authority (member/admin with a
//! control/admin credential). Writes run in one `BEGIN IMMEDIATE` transaction in which
//! the principal is re-verified (`Principal::write`); remote Buildr checks happen before
//! it, never inside. Queuing or resuming a run wakes the worker (`AppState::wake`).
use crate::{
    AppState,
    auth::{ApiError, ApiResult, Principal},
    db::{self, RowExt},
    store,
};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode},
    response::{
        IntoResponse, Response, Sse,
        sse::{Event as SseEvent, KeepAlive},
    },
    routing::{delete, get, post},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::{Row, SqliteConnection, sqlite::SqliteRow};
use starkbot_core::*;
use std::{convert::Infallible, time::Duration};
use uuid::Uuid;

pub fn router() -> Router<AppState> {
    const SESSION: &str = "/api/v3/bots/{bot_id}/sessions/{session_id}";
    const RUN: &str = "/api/v3/bots/{bot_id}/runs/{run_id}";
    Router::new()
        .route("/api/v3/bots/{bot_id}/sessions", get(sessions).post(create_session))
        .route("/api/v3/bots/{bot_id}/sessions/read-state", get(read_state))
        .route(SESSION, get(session).patch(update_session))
        .route(&format!("{SESSION}/read"), get(read_session).post(mark_session_read))
        .route(&format!("{SESSION}/runs"), get(session_runs))
        .route(&format!("{SESSION}/messages"), get(messages).post(send))
        .route(&format!("{SESSION}/inputs"), get(inputs).post(queue_input))
        .route(&format!("{SESSION}/inputs/{{input_id}}"), delete(delete_input))
        .route(&format!("{SESSION}/diff"), get(diff))
        .route(&format!("{SESSION}/checkouts"), get(checkouts))
        .route(&format!("{SESSION}/unresolved"), get(unresolved))
        .route(&format!("{SESSION}/todo"), get(todo).put(update_todo))
        .route(&format!("{SESSION}/plans"), get(plans))
        .route(&format!("{SESSION}/release-workspace"), post(release_workspace))
        .route("/api/v3/bots/{bot_id}/workspace", get(bot_workspace))
        .route("/api/v3/bots/{bot_id}/workspace/release-lease", post(release_lease))
        .route(RUN, get(run))
        .route(&format!("{RUN}/trace"), get(trace))
        .route(&format!("{RUN}/events"), get(events))
        .route(&format!("{RUN}/steer"), post(steer))
        .route(&format!("{RUN}/cancel"), post(cancel))
        .route(&format!("{RUN}/reconcile"), post(reconcile))
        .route(&format!("{RUN}/resolve"), post(resolve_operation))
        .route(&format!("{RUN}/approvals"), get(approvals))
        .route("/api/v3/bots/{bot_id}/approvals/{approval_id}/resolve", post(resolve))
}

#[derive(utoipa::OpenApi)]
#[openapi(
    paths(
        create_session, sessions, session, update_session, read_state, read_session, mark_session_read,
        session_runs, messages, send, inputs, queue_input, delete_input, diff, checkouts, unresolved, todo, update_todo,
        plans, release_workspace, bot_workspace, release_lease, run, trace, events, steer, cancel, reconcile,
        resolve_operation, approvals, resolve
    ),
    components(schemas(
        Session, Checkout, LeaseHolder, BotWorkspace, BotWorkspaceCheckout, AttachedSession, SessionMode,
        CreateSession, Policy, Input, Accepted, PendingInput, SessionReadState, UpdateSession, SessionTodo,
        UpdateTodo, SessionPlan, MarkSessionRead, Run, RunStatus, Usage, Event, Message, ToolCall, Approval,
        ResolveApproval, UnresolvedOperation, ResolveOperation, OperationOutcome, ReleaseLease, LeaseRelease,
        AbandonedOperation, ErrorBody, ErrorDetail
    ))
)]
pub struct AgentChatDoc;

#[derive(Deserialize)]
pub struct BotPath {
    pub bot_id: Uuid,
}
#[derive(Deserialize)]
pub struct SessionPath {
    pub bot_id: Uuid,
    pub session_id: Uuid,
}
#[derive(Deserialize)]
pub struct RunPath {
    pub bot_id: Uuid,
    pub run_id: Uuid,
}
#[derive(Deserialize)]
pub struct ApprovalPath {
    pub bot_id: Uuid,
    pub approval_id: Uuid,
}
#[derive(Deserialize)]
pub struct InputPath {
    pub bot_id: Uuid,
    pub session_id: Uuid,
    pub input_id: Uuid,
}

#[derive(Default, Deserialize, utoipa::IntoParams)]
pub struct Page {
    pub limit: Option<i64>,
    pub after: Option<String>,
}
impl Page {
    fn limit(&self, max: i64) -> i64 {
        self.limit.unwrap_or(100).clamp(1, max)
    }
    fn uuid(&self) -> ApiResult<Option<Uuid>> {
        self.after
            .as_deref()
            .map(|s| s.parse().map_err(|_| ApiError::bad("after must be a UUID")))
            .transpose()
    }
    fn cursor(&self) -> ApiResult<i64> {
        self.after
            .as_deref()
            .map(|s| s.parse::<i64>().map_err(|_| ApiError::bad("after must be a nonnegative event/message id")))
            .transpose()
            .map(|n| n.unwrap_or(0).max(0))
    }
}
/// `x-next-cursor` for a newest/oldest-first UUID page: the last row's id when the page
/// is full (there may be more), so clients can follow `?after=` until it is absent.
fn next_page(rows: &[SqliteRow], limit: i64) -> ApiResult<HeaderMap> {
    let mut headers = HeaderMap::new();
    if let Some(last) = rows.last().filter(|_| rows.len() as i64 >= limit) {
        let cursor = last.uuid("id")?.to_string();
        headers.insert("x-next-cursor", HeaderValue::from_str(&cursor).map_err(|_| ApiError::bad("invalid cursor"))?);
    }
    Ok(headers)
}
/// A run's approvals page; `status=pending` returns only the unresolved ones.
#[derive(Default, Deserialize, utoipa::IntoParams)]
pub struct ApprovalPage {
    pub limit: Option<i64>,
    pub after: Option<String>,
    pub status: Option<String>,
}
#[derive(Default, Deserialize, utoipa::IntoParams)]
pub struct MessagePage {
    pub limit: Option<i64>,
    pub after: Option<String>,
    pub before: Option<i64>,
    pub tail: Option<bool>,
}

/// A 503 for a failed store helper; the cause goes to the log, not the client.
fn failed(message: &'static str) -> impl FnOnce(anyhow::Error) -> ApiError {
    move |error| {
        tracing::warn!(error = %error, "{message}");
        ApiError::unavailable(message)
    }
}
fn validate_inference(provider: Option<&str>, model: Option<&str>) -> ApiResult<()> {
    match (provider, model) {
        (None, None) => Ok(()),
        (Some("openai" | "anthropic" | "chatgpt"), Some(model))
            if !model.is_empty()
                && model.len() <= 128
                && model.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '/')) =>
        {
            Ok(())
        }
        _ => Err(ApiError::bad(
            "provider and model must be supplied together; provider must be openai, anthropic or chatgpt and model a 1..128 character model identifier",
        )),
    }
}
fn validate_session_model(model: Option<&str>, config: &crate::config::Config) -> ApiResult<()> {
    let binding = serde_json::to_string(&json!({"model":model}))?;
    if store::redact_text(&binding, config) != binding {
        return Err(ApiError::bad("protected credential data cannot be used in a session binding"));
    }
    Ok(())
}
fn validate_input(input: &Input) -> ApiResult<()> {
    if input.message.trim().is_empty() || input.message.len() > 32_768 {
        Err(ApiError::bad("message must contain 1..32768 bytes"))
    } else {
        Ok(())
    }
}

async fn bot_exists(c: &mut SqliteConnection, bot_id: Uuid) -> ApiResult<()> {
    let found: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM bots WHERE id=$1)")
        .bind(db::id(bot_id))
        .fetch_one(&mut *c)
        .await?;
    if found { Ok(()) } else { Err(ApiError::not_found()) }
}
/// The session `id` of `bot_id`; 404 for another bot's session.
async fn session_in(c: &mut SqliteConnection, bot_id: Uuid, id: Uuid) -> ApiResult<Session> {
    let row = sqlx::query("SELECT * FROM sessions WHERE id=$1 AND bot_id=$2")
        .bind(db::id(id))
        .bind(db::id(bot_id))
        .fetch_optional(&mut *c)
        .await?
        .ok_or_else(ApiError::not_found)?;
    Ok(store::session(&row)?)
}
/// The run `id` of one of `bot_id`'s sessions; 404 otherwise.
async fn run_in(c: &mut SqliteConnection, bot_id: Uuid, id: Uuid) -> ApiResult<Run> {
    let row = sqlx::query("SELECT r.* FROM runs r JOIN sessions s ON s.id=r.session_id WHERE r.id=$1 AND s.bot_id=$2")
        .bind(db::id(id))
        .bind(db::id(bot_id))
        .fetch_optional(&mut *c)
        .await?
        .ok_or_else(ApiError::not_found)?;
    Ok(store::run(&row)?)
}
async fn reload_run(c: &mut SqliteConnection, id: Uuid) -> ApiResult<Run> {
    let row = sqlx::query("SELECT * FROM runs WHERE id=$1").bind(db::id(id)).fetch_one(&mut *c).await?;
    Ok(store::run(&row)?)
}
pub async fn owned_session(state: &AppState, principal: &Principal, bot_id: Uuid, id: Uuid) -> ApiResult<Session> {
    let mut tx = principal.read(state).await?;
    let session = session_in(&mut tx, bot_id, id).await?;
    tx.commit().await?;
    Ok(session)
}
pub async fn owned_run(state: &AppState, principal: &Principal, bot_id: Uuid, id: Uuid) -> ApiResult<Run> {
    let mut tx = principal.read(state).await?;
    let run = run_in(&mut tx, bot_id, id).await?;
    tx.commit().await?;
    Ok(run)
}
async fn session_run_active(c: &mut SqliteConnection, session: Uuid) -> ApiResult<bool> {
    Ok(sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM runs WHERE session_id=$1 AND status IN ('queued','running','awaiting_input'))")
        .bind(db::id(session))
        .fetch_one(&mut *c)
        .await?)
}
/// Refused once this UTC month's reported input plus output tokens reach the instance's
/// `monthly_token_limit`.
async fn execution_allowed(c: &mut SqliteConnection) -> ApiResult<()> {
    let budget = crate::integrations::budget_in_tx(c).await?;
    if let Some(limit) = budget.monthly_token_limit {
        let (input, output) = store::month_usage(c).await.map_err(failed("could not read this month's token usage"))?;
        if u64::try_from(input.saturating_add(output)).unwrap_or(0) >= limit {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "budget_exhausted",
                "instance monthly token budget is exhausted",
            ));
        }
    }
    Ok(())
}
/// Appends a transcript row; `None` when an identical tool result already exists.
async fn insert_message(
    c: &mut SqliteConnection,
    session: Uuid,
    run: Uuid,
    user: Option<Uuid>,
    message: &Value,
) -> ApiResult<Option<i64>> {
    Ok(sqlx::query_scalar("INSERT INTO messages(session_id,run_id,user_id,message,created_at) VALUES($1,$2,$3,$4,$5) ON CONFLICT DO NOTHING RETURNING id")
        .bind(db::id(session))
        .bind(db::id(run))
        .bind(db::opt_id(user))
        .bind(message)
        .bind(db::ts(db::now()))
        .fetch_optional(&mut *c)
        .await?)
}
/// Appends one message to the session's provider context.
async fn append_context(c: &mut SqliteConnection, session: Uuid, message: &Value) -> ApiResult<()> {
    sqlx::query("UPDATE sessions SET context=json_insert(COALESCE(context,'[]'),'$[#]',json($2)),updated_at=$3 WHERE id=$1")
        .bind(db::id(session))
        .bind(message)
        .bind(db::ts(db::now()))
        .execute(&mut *c)
        .await?;
    Ok(())
}
/// Requeues a run (steering, a resolved approval). Refused with 403 `budget_exhausted`
/// once the token budget is exhausted: the run could not take another model turn.
async fn set_run_queued(c: &mut SqliteConnection, run: Uuid) -> ApiResult<()> {
    execution_allowed(c).await?;
    sqlx::query("UPDATE runs SET status='queued',error=NULL WHERE id=$1").bind(db::id(run)).execute(&mut *c).await?;
    store::sync_run_status(c, run).await.map_err(failed("could not record the run status"))?;
    Ok(())
}
async fn audit(c: &mut SqliteConnection, principal: &Principal, action: &str, resource: Uuid, data: &Value) -> ApiResult<()> {
    sqlx::query("INSERT INTO audit_log(user_id,action,resource_id,data,created_at) VALUES($1,$2,$3,$4,$5)")
        .bind(db::id(principal.user_id))
        .bind(action)
        .bind(db::id(resource))
        .bind(data)
        .bind(db::ts(db::now()))
        .execute(&mut *c)
        .await?;
    Ok(())
}

// ── sessions ─────────────────────────────────────────────────────────────────

/// Start a session in the bot's Agent Chat (control authority). Without a provider and
/// model the default is the connected ChatGPT plan's first model, else the catalog
/// default. A `task_id` links the session to that task-board note.
#[utoipa::path(post,path="/api/v3/bots/{bot_id}/sessions",request_body=CreateSession,params(("bot_id"=Uuid,Path)),responses((status=201,body=Session),(status=403,body=ErrorBody),(status=404,body=ErrorBody)),tag="Agent Chat",security(("cookie"=[]),("bearer"=[])))]
pub async fn create_session(
    State(state): State<AppState>,
    principal: Principal,
    Path(BotPath { bot_id }): Path<BotPath>,
    Json(mut input): Json<CreateSession>,
) -> ApiResult<(StatusCode, Json<Session>)> {
    principal.control()?;
    validate_inference(input.provider.as_deref(), input.model.as_deref())?;
    if input.provider.is_none() && input.model.is_none() {
        let plan = crate::chatgpt::default_model(&state).await?;
        input.provider = Some(if plan.is_some() { crate::chatgpt::KIND } else { crate::model_catalog::DEFAULT_PROVIDER }.into());
        input.model = Some(plan.unwrap_or_else(|| crate::model_catalog::DEFAULT_MODEL.into()));
    }
    let title = input.title.unwrap_or_else(|| "Untitled session".into());
    if title.trim().is_empty() || title.len() > 160 {
        return Err(ApiError::bad("title must contain 1..160 bytes"));
    }
    let title = store::redact_text(&title, &state.config);
    validate_session_model(input.model.as_deref(), &state.config)?;
    let id = Uuid::new_v4();
    let now = db::ts(db::now());
    let mut tx = principal.write(&state).await?;
    bot_exists(&mut tx, bot_id).await?;
    let board = match input.task_id {
        Some(note) => Some(
            sqlx::query("SELECT board_id FROM notes WHERE id=$1")
                .bind(db::id(note))
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(ApiError::not_found)?
                .uuid("board_id")?,
        ),
        None => None,
    };
    let row = sqlx::query("INSERT INTO sessions(id,bot_id,user_id,title,task_id,provider,model,policy,context,updated_at,created_at) VALUES($1,$2,$3,$4,$5,$6,$7,$8,'[]',$9,$9) RETURNING *")
        .bind(db::id(id))
        .bind(db::id(bot_id))
        .bind(db::id(principal.user_id))
        .bind(&title)
        .bind(db::opt_id(input.task_id))
        .bind(&input.provider)
        .bind(&input.model)
        .bind(serde_json::to_value(&input.policy)?)
        .bind(&now)
        .fetch_one(&mut *tx)
        .await?;
    if let (Some(note), Some(board)) = (input.task_id, board) {
        sqlx::query("INSERT INTO note_session_links(note_id,session_id,created_by,created_at) VALUES($1,$2,$3,$4)")
            .bind(db::id(note))
            .bind(db::id(id))
            .bind(db::id(principal.user_id))
            .bind(&now)
            .execute(&mut *tx)
            .await?;
        crate::outbox::emit(&mut tx, "board", board, "board.link_created", json!({"link":{"note_id":note,"session_id":id}}))
            .await
            .map_err(failed("could not publish task link"))?;
    }
    let saved = store::session(&row)?;
    store::session_update(&mut tx, &saved, "session.created").await.map_err(failed("could not publish session"))?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(saved)))
}

/// The bot's sessions, newest first (`after` = the last session id of the previous page).
#[utoipa::path(get,path="/api/v3/bots/{bot_id}/sessions",params(("bot_id"=Uuid,Path),Page),responses((status=200,body=[Session]),(status=404,body=ErrorBody)),tag="Agent Chat",security(("cookie"=[]),("bearer"=[])))]
pub async fn sessions(
    State(state): State<AppState>,
    principal: Principal,
    Path(BotPath { bot_id }): Path<BotPath>,
    Query(page): Query<Page>,
) -> ApiResult<Json<Vec<Session>>> {
    let mut tx = principal.read(&state).await?;
    bot_exists(&mut tx, bot_id).await?;
    let rows = sqlx::query("SELECT * FROM sessions WHERE bot_id=$1 AND ($2 IS NULL OR (created_at,id)<(SELECT created_at,id FROM sessions WHERE id=$2 AND bot_id=$1)) ORDER BY created_at DESC,id DESC LIMIT $3")
        .bind(db::id(bot_id))
        .bind(db::opt_id(page.uuid()?))
        .bind(page.limit(100))
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Json(rows.iter().map(store::session).collect::<Result<_, _>>()?))
}

#[utoipa::path(get,path="/api/v3/bots/{bot_id}/sessions/{session_id}",params(("bot_id"=Uuid,Path),("session_id"=Uuid,Path)),responses((status=200,body=Session),(status=404,body=ErrorBody)),tag="Agent Chat",security(("cookie"=[]),("bearer"=[])))]
pub async fn session(
    State(state): State<AppState>,
    principal: Principal,
    Path(SessionPath { bot_id, session_id }): Path<SessionPath>,
) -> ApiResult<Json<Session>> {
    Ok(Json(owned_session(&state, &principal, bot_id, session_id).await?))
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateSession {
    pub title: Option<String>,
    /// Archive (`true`) or unarchive (`false`). Archived sessions start no runs.
    pub archived: Option<bool>,
    /// Provider and model change together, and only before the first run.
    pub provider: Option<String>,
    pub model: Option<String>,
    /// Requested permissions (narrowed by the instance policy); not while a run is active.
    pub policy: Option<Policy>,
    /// Plan mode; not while a run is active.
    pub mode: Option<SessionMode>,
    /// Auto mode on/off. Enabling records the caller as the standing approver.
    pub auto_approve: Option<bool>,
}

/// Rename, archive/unarchive, select the model (before the first run), change the
/// requested policy or plan mode (no active run), or toggle auto mode (control authority).
#[utoipa::path(patch,path="/api/v3/bots/{bot_id}/sessions/{session_id}",request_body=UpdateSession,params(("bot_id"=Uuid,Path),("session_id"=Uuid,Path)),responses((status=200,body=Session),(status=403,body=ErrorBody),(status=404,body=ErrorBody),(status=409,body=ErrorBody)),tag="Agent Chat",security(("cookie"=[]),("bearer"=[])))]
pub async fn update_session(
    State(state): State<AppState>,
    principal: Principal,
    Path(SessionPath { bot_id, session_id: id }): Path<SessionPath>,
    Json(input): Json<UpdateSession>,
) -> ApiResult<Json<Session>> {
    principal.control()?;
    validate_inference(input.provider.as_deref(), input.model.as_deref())?;
    if input.title.as_ref().is_some_and(|s| s.trim().is_empty() || s.len() > 160) {
        return Err(ApiError::bad("title must contain 1..160 bytes"));
    }
    if input.provider.is_some() {
        validate_session_model(input.model.as_deref(), &state.config)?;
    }
    let mut tx = principal.write(&state).await?;
    let current = session_in(&mut tx, bot_id, id).await?;
    if input.provider.is_some() {
        let consumed: bool = sqlx::query_scalar("SELECT json_array_length(COALESCE(context,'[]'))>0 OR EXISTS(SELECT 1 FROM runs WHERE session_id=$1) FROM sessions WHERE id=$1")
            .bind(db::id(id))
            .fetch_one(&mut *tx)
            .await?;
        if consumed {
            return Err(ApiError::conflict(
                "provider/model cannot change after any run or consumed provider context; create a new session to change them",
            ));
        }
    }
    if (input.policy.is_some() || input.mode.is_some_and(|mode| mode != current.mode)) && session_run_active(&mut tx, id).await? {
        return Err(ApiError::conflict(
            "finish or cancel the active run before changing requested permissions or plan mode",
        ));
    }
    if let Some(on) = input.auto_approve {
        sqlx::query("UPDATE sessions SET auto_approve=$2,auto_approved_by=$3,auto_approver_user_version=$4,auto_approver_credential_id=$5,auto_approver_credential_kind=$6 WHERE id=$1")
            .bind(db::id(id))
            .bind(on)
            .bind(on.then(|| db::id(principal.user_id)))
            .bind(on.then_some(principal.user_version))
            .bind(on.then(|| db::id(principal.credential_id)))
            .bind(on.then_some(principal.credential_kind.as_str()))
            .execute(&mut *tx)
            .await?;
    }
    let row = sqlx::query("UPDATE sessions SET title=COALESCE($2,title),archived=COALESCE($3,archived),provider=COALESCE($4,provider),model=COALESCE($5,model),policy=COALESCE($6,policy),mode=COALESCE($7,mode),updated_at=$8 WHERE id=$1 RETURNING *")
        .bind(db::id(id))
        .bind(input.title.map(|title| store::redact_text(&title, &state.config)))
        .bind(input.archived)
        .bind(input.provider)
        .bind(input.model)
        .bind(input.policy.map(serde_json::to_value).transpose()?)
        .bind(input.mode.map(SessionMode::as_str))
        .bind(db::ts(db::now()))
        .fetch_one(&mut *tx)
        .await?;
    let session = store::session(&row)?;
    store::session_update(&mut tx, &session, "session.updated").await.map_err(failed("could not persist session update"))?;
    tx.commit().await?;
    state.wake.notify_one();
    Ok(Json(session))
}

/// The session's runs, newest first (`after` = a run id). A full page carries
/// `x-next-cursor` (the last run's id) to pass as the next `after`.
#[utoipa::path(get,path="/api/v3/bots/{bot_id}/sessions/{session_id}/runs",params(("bot_id"=Uuid,Path),("session_id"=Uuid,Path),Page),responses((status=200,body=[Run]),(status=404,body=ErrorBody)),tag="Agent Chat",security(("cookie"=[]),("bearer"=[])))]
pub async fn session_runs(
    State(state): State<AppState>,
    principal: Principal,
    Path(SessionPath { bot_id, session_id: id }): Path<SessionPath>,
    Query(page): Query<Page>,
) -> ApiResult<Response> {
    let mut tx = principal.read(&state).await?;
    session_in(&mut tx, bot_id, id).await?;
    let limit = page.limit(100);
    let rows = sqlx::query("SELECT * FROM runs WHERE session_id=$1 AND ($2 IS NULL OR (created_at,id)<(SELECT created_at,id FROM runs WHERE id=$2 AND session_id=$1)) ORDER BY created_at DESC,id DESC LIMIT $3")
        .bind(db::id(id))
        .bind(db::opt_id(page.uuid()?))
        .bind(limit)
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    let headers = next_page(&rows, limit)?;
    let runs: Vec<Run> = rows.iter().map(store::run).collect::<Result<_, _>>()?;
    Ok((headers, Json(runs)).into_response())
}

/// Transcript page. Forward from `after` (a message id), or the tail (`tail=true`,
/// optionally `before` a message id). `x-prev-cursor`/`x-next-cursor` carry the ids of
/// the first/last message returned.
#[utoipa::path(get,path="/api/v3/bots/{bot_id}/sessions/{session_id}/messages",params(("bot_id"=Uuid,Path),("session_id"=Uuid,Path),MessagePage),responses((status=200,body=[Message]),(status=404,body=ErrorBody)),tag="Agent Chat",security(("cookie"=[]),("bearer"=[])))]
pub async fn messages(
    State(state): State<AppState>,
    principal: Principal,
    Path(SessionPath { bot_id, session_id: id }): Path<SessionPath>,
    Query(query): Query<MessagePage>,
) -> ApiResult<Response> {
    if query.before.is_some_and(|n| n < 0) || (query.after.is_some() && (query.before.is_some() || query.tail == Some(true))) {
        return Err(ApiError::bad("before must be nonnegative; after cannot be combined with before or tail"));
    }
    let before = query.before;
    let tail = query.tail.unwrap_or(false) || before.is_some();
    let page = Page { limit: query.limit, after: query.after };
    let mut tx = principal.read(&state).await?;
    session_in(&mut tx, bot_id, id).await?;
    let rows = if tail {
        sqlx::query("SELECT id,message,user_id FROM (SELECT id,message,user_id FROM messages WHERE session_id=$1 AND ($2 IS NULL OR id<$2) ORDER BY id DESC LIMIT $3) ORDER BY id")
            .bind(db::id(id))
            .bind(before)
            .bind(page.limit(100))
            .fetch_all(&mut *tx)
            .await?
    } else {
        sqlx::query("SELECT id,message,user_id FROM messages WHERE session_id=$1 AND id>$2 ORDER BY id LIMIT $3")
            .bind(db::id(id))
            .bind(page.cursor()?)
            .bind(page.limit(100))
            .fetch_all(&mut *tx)
            .await?
    };
    tx.commit().await?;
    let mut headers = HeaderMap::new();
    for (name, row) in [("x-prev-cursor", rows.first()), ("x-next-cursor", rows.last())] {
        if let Some(row) = row {
            let cursor = row.try_get::<i64, _>("id")?.to_string();
            headers.insert(name, HeaderValue::from_str(&cursor).map_err(|_| ApiError::bad("invalid cursor"))?);
        }
    }
    // Stored messages were redacted when written; the bot's current Secrets Store values
    // are redacted again here, covering values granted after the message was stored.
    let redaction = crate::secret_use::bot_redaction(&state, bot_id).await?;
    let messages: Vec<Value> = rows
        .iter()
        .map(|row| -> ApiResult<Value> {
            let message: Message = serde_json::from_value(row.try_get("message")?)?;
            let invoke_skill = message
                .provider_data
                .as_ref()
                .and_then(|data| data["invoke_skill"].as_str())
                .map(str::to_owned);
            let mut safe = store::sanitize_message(&message, &redaction);
            safe.user_id = row.opt_uuid("user_id")?;
            let mut value = serde_json::to_value(safe)?;
            if let Some(name) = invoke_skill {
                value["invoke_skill"] = Value::String(name);
            }
            Ok(value)
        })
        .collect::<Result<_, _>>()?;
    Ok((headers, Json(messages)).into_response())
}

/// Send a message: queues a run (control authority). A leading `/skill:<name>` invokes a
/// skill. Retrying with the same `command_id` returns the same run.
#[utoipa::path(post,path="/api/v3/bots/{bot_id}/sessions/{session_id}/messages",params(("bot_id"=Uuid,Path),("session_id"=Uuid,Path)),request_body=Input,responses((status=202,body=Accepted),(status=403,body=ErrorBody),(status=409,body=ErrorBody),(status=503,body=ErrorBody)),tag="Agent Chat",security(("cookie"=[]),("bearer"=[])))]
pub async fn send(
    State(state): State<AppState>,
    principal: Principal,
    Path(SessionPath { bot_id, session_id: id }): Path<SessionPath>,
    Json(input): Json<Input>,
) -> ApiResult<(StatusCode, Json<Accepted>)> {
    principal.control()?;
    validate_input(&input)?;
    if state.shutdown.is_cancelled() {
        return Err(ApiError::unavailable("server is draining"));
    }
    let session = owned_session(&state, &principal, bot_id, id).await?;
    if session.provider.is_none() || session.model.is_none() {
        return Err(ApiError::bad("select a provider and model in this session before sending"));
    }
    let state = crate::integrations::state_for_session(&state, &session).await?;
    let mut tx = principal.write(&state).await?;
    let current = session_in(&mut tx, bot_id, id).await?;
    if current.provider != session.provider || current.model != session.model {
        return Err(ApiError::conflict(
            "session provider/model changed before admission; send again with the current selection",
        ));
    }
    let input_digest = store::digest(&json!({"session_id":id,"message":input.message})).map_err(|_| ApiError::bad("invalid input"))?;
    if let Some(command) = input.command_id {
        if let Some(previous) = sqlx::query("SELECT id,session_id,input_digest FROM runs WHERE user_id=$1 AND command_id=$2")
            .bind(db::id(principal.user_id))
            .bind(db::id(command))
            .fetch_optional(&mut *tx)
            .await?
        {
            if previous.uuid("session_id")? != id || previous.try_get::<Option<String>, _>("input_digest")?.as_deref() != Some(input_digest.as_str()) {
                return Err(ApiError::conflict("command_id was already used for different input"));
            }
            return Ok((StatusCode::ACCEPTED, Json(Accepted { session_id: id, run_id: previous.uuid("id")? })));
        }
        let queued: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pending_inputs WHERE user_id=$1 AND command_id=$2)")
            .bind(db::id(principal.user_id))
            .bind(db::id(command))
            .fetch_one(&mut *tx)
            .await?;
        if queued {
            return Err(ApiError::conflict("command_id already belongs to a queued input"));
        }
    }
    if current.archived {
        return Err(ApiError::conflict("archived sessions cannot start runs"));
    }
    execution_allowed(&mut tx).await?;
    if session_run_active(&mut tx, id).await? {
        return Err(ApiError::conflict(
            "session already has an active run; steer, resolve its approval, or cancel it",
        ));
    }
    store::repair_terminal_tools(&mut tx, id)
        .await
        .map_err(failed("could not reconcile interrupted terminal tool calls"))?;
    if store::has_unresolved(&mut tx, id, None, None)
        .await
        .map_err(failed("could not inspect unresolved remote processes"))?
    {
        // The repaired transcript stays.
        tx.commit().await?;
        return Err(ApiError::conflict(
            "session contains an unresolved remote process/mutation; reconcile known jobs before sending new input",
        ));
    }
    let (text, invoke_skill) = crate::skills::parse_invocation(&input.message);
    if let Some(name) = &invoke_skill {
        crate::skills::validate_invocation(&mut tx, bot_id, id, name).await?;
    }
    let run_id = store::insert_run(&mut tx, &current, &principal, input.command_id)
        .await
        .map_err(failed("instance execution connections unavailable"))?;
    sqlx::query("UPDATE runs SET input_digest=$2 WHERE id=$1")
        .bind(db::id(run_id))
        .bind(&input_digest)
        .execute(&mut *tx)
        .await?;
    let mut user_message = Message::text("user", store::redact_text(&text, &state.config));
    user_message.user_id = Some(principal.user_id);
    user_message.provider_data = invoke_skill.map(|name| json!({"invoke_skill":name}));
    let message = serde_json::to_value(user_message)?;
    insert_message(&mut tx, id, run_id, Some(principal.user_id), &message).await?;
    store::append_event(&mut tx, run_id, "message", json!({"message":message}))
        .await
        .map_err(failed("could not persist accepted message"))?;
    store::append_event(&mut tx, run_id, "run_queued", json!({"user_id":principal.user_id}))
        .await
        .map_err(failed("could not persist queued run"))?;
    tx.commit().await?;
    state.wake.notify_one();
    Ok((StatusCode::ACCEPTED, Json(Accepted { session_id: id, run_id })))
}

// ── runs ─────────────────────────────────────────────────────────────────────

#[utoipa::path(get,path="/api/v3/bots/{bot_id}/runs/{run_id}",params(("bot_id"=Uuid,Path),("run_id"=Uuid,Path)),responses((status=200,body=Run),(status=404,body=ErrorBody)),tag="Agent Chat",security(("cookie"=[]),("bearer"=[])))]
pub async fn run(
    State(state): State<AppState>,
    principal: Principal,
    Path(RunPath { bot_id, run_id }): Path<RunPath>,
) -> ApiResult<Json<Run>> {
    Ok(Json(owned_run(&state, &principal, bot_id, run_id).await?))
}

/// The run's event journal after `after` (an event id), oldest first.
#[utoipa::path(get,path="/api/v3/bots/{bot_id}/runs/{run_id}/trace",params(("bot_id"=Uuid,Path),("run_id"=Uuid,Path),Page),responses((status=200,body=[Event]),(status=404,body=ErrorBody)),tag="Agent Chat",security(("cookie"=[]),("bearer"=[])))]
pub async fn trace(
    State(state): State<AppState>,
    principal: Principal,
    Path(RunPath { bot_id, run_id }): Path<RunPath>,
    Query(page): Query<Page>,
) -> ApiResult<Json<Vec<Event>>> {
    owned_run(&state, &principal, bot_id, run_id).await?;
    // Events were redacted when written; the bot's current secret values are masked again.
    let redaction = crate::secret_use::bot_redaction(&state, bot_id).await?;
    let mut events = store::events(&state.db, run_id, page.cursor()?, page.limit(1000)).await?;
    for event in &mut events {
        event.data = store::mask_secrets(&event.data, &redaction);
    }
    Ok(Json(events))
}

/// Server-sent events: each `data` is Event JSON and `id` its cursor (resume with
/// `Last-Event-ID` or `after`). The stream ends after replaying a terminal or
/// awaiting-input run, or when the credential no longer holds.
#[utoipa::path(get,path="/api/v3/bots/{bot_id}/runs/{run_id}/events",params(("bot_id"=Uuid,Path),("run_id"=Uuid,Path),Page),responses((status=200,description="Persistent SSE stream (text/event-stream) of Event JSON"),(status=404,body=ErrorBody)),tag="Agent Chat",security(("cookie"=[]),("bearer"=[])))]
pub async fn events(
    State(state): State<AppState>,
    principal: Principal,
    Path(RunPath { bot_id, run_id }): Path<RunPath>,
    Query(page): Query<Page>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    owned_run(&state, &principal, bot_id, run_id).await?;
    let mut after = page.cursor()?;
    if page.after.is_none()
        && let Some(last) = headers.get("last-event-id")
    {
        after = last
            .to_str()
            .ok()
            .and_then(|s| s.parse::<i64>().ok())
            .filter(|i| *i >= 0)
            .ok_or_else(|| ApiError::bad("invalid Last-Event-ID"))?;
    }
    let stream = async_stream::stream! {
        loop {
            // One snapshot per poll, in which the credential still holds unchanged.
            let Ok(mut tx) = principal.read(&state).await else { break };
            let batch = sqlx::query("SELECT id,run_id,kind,data,created_at FROM events WHERE run_id=$1 AND id>$2 ORDER BY id LIMIT 100")
                .bind(db::id(run_id))
                .bind(after)
                .fetch_all(&mut *tx)
                .await
                .and_then(|rows| rows.iter().map(store::event).collect::<Result<Vec<_>, _>>());
            let Ok(batch) = batch else { break };
            if !batch.is_empty() {
                drop(tx);
                // Recomputed per batch, so a secret granted after the viewer connected is
                // masked too; the stream ends rather than send a batch unmasked.
                let Ok(redaction) = crate::secret_use::bot_redaction(&state, bot_id).await else { break };
                for mut event in batch {
                    after = event.id;
                    event.data = store::mask_secrets(&event.data, &redaction);
                    if let Ok(data) = serde_json::to_string(&event) {
                        yield Ok::<_, Infallible>(SseEvent::default().id(event.id.to_string()).event(event.kind).data(data));
                    }
                }
                continue;
            }
            let status = sqlx::query("SELECT r.status,EXISTS(SELECT 1 FROM events WHERE run_id=$1 AND id>$3) AS remaining FROM runs r JOIN sessions s ON s.id=r.session_id WHERE r.id=$1 AND s.bot_id=$2")
                .bind(db::id(run_id))
                .bind(db::id(bot_id))
                .bind(after)
                .fetch_optional(&mut *tx)
                .await;
            drop(tx);
            let Ok(Some(status)) = status else { break };
            if status.try_get::<bool, _>("remaining").unwrap_or(false) {
                continue;
            }
            if !matches!(status.try_get::<String, _>("status"), Ok(s) if s == "queued" || s == "running") {
                break;
            }
            tokio::select! {
                _ = state.shutdown.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_millis(350)) => {}
            }
        }
    };
    Ok(Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(10))).into_response())
}

/// Steer an active run (control authority); an idle awaiting-input run is resumed.
#[utoipa::path(post,path="/api/v3/bots/{bot_id}/runs/{run_id}/steer",params(("bot_id"=Uuid,Path),("run_id"=Uuid,Path)),request_body=Input,responses((status=202,body=Run),(status=403,body=ErrorBody),(status=409,body=ErrorBody)),tag="Agent Chat",security(("cookie"=[]),("bearer"=[])))]
pub async fn steer(
    State(state): State<AppState>,
    principal: Principal,
    Path(RunPath { bot_id, run_id: id }): Path<RunPath>,
    Json(input): Json<Input>,
) -> ApiResult<(StatusCode, Json<Run>)> {
    principal.control()?;
    validate_input(&input)?;
    let existing = owned_run(&state, &principal, bot_id, id).await?;
    let session = owned_session(&state, &principal, bot_id, existing.session_id).await?;
    let state = crate::integrations::state_for_run(&state, &session, id).await?;
    let mut tx = principal.write(&state).await?;
    let mut run = run_in(&mut tx, bot_id, id).await?;
    let (text, invoke_skill) = crate::skills::parse_invocation(&input.message);
    let text = store::redact_text(&text, &state.config);
    if let Some(command) = input.command_id
        && let Some(previous) = sqlx::query("SELECT run_id,message,invoke_skill FROM steering WHERE user_id=$1 AND command_id=$2")
            .bind(db::id(principal.user_id))
            .bind(db::id(command))
            .fetch_optional(&mut *tx)
            .await?
    {
        if previous.uuid("run_id")? != id
            || previous.try_get::<String, _>("message")? != text
            || previous.try_get::<Option<String>, _>("invoke_skill")? != invoke_skill
        {
            return Err(ApiError::conflict("command_id was already used for different steering"));
        }
        return Ok((StatusCode::ACCEPTED, Json(run)));
    }
    if let Some(name) = &invoke_skill {
        crate::skills::validate_invocation(&mut tx, bot_id, existing.session_id, name).await?;
    }
    if run.status.terminal() {
        return Err(ApiError::conflict("run is already complete"));
    }
    if run.status == RunStatus::AwaitingInput {
        let approvals: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM approvals WHERE run_id=$1 AND status='pending')")
            .bind(db::id(id))
            .fetch_one(&mut *tx)
            .await?;
        if approvals {
            return Err(ApiError::conflict("resolve this run's exact-action approval before resuming"));
        }
        let uncertain: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM tool_invocations WHERE run_id=$1 AND state='indeterminate')")
            .bind(db::id(id))
            .fetch_one(&mut *tx)
            .await?;
        if uncertain {
            return Err(ApiError::conflict(
                "indeterminate mutation must be reconciled externally; cancel this run to prevent replay",
            ));
        }
        set_run_queued(&mut tx, id).await?;
        run.status = RunStatus::Queued;
        run.error = None;
    }
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM steering WHERE run_id=$1 AND NOT consumed")
        .bind(db::id(id))
        .fetch_one(&mut *tx)
        .await?;
    if count >= 32 {
        return Err(ApiError::conflict("pending steering queue is full"));
    }
    sqlx::query("INSERT INTO steering(run_id,user_id,user_version,credential_id,credential_kind,command_id,message,invoke_skill,created_at) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9)")
        .bind(db::id(id))
        .bind(db::id(principal.user_id))
        .bind(principal.user_version)
        .bind(db::id(principal.credential_id))
        .bind(&principal.credential_kind)
        .bind(db::opt_id(input.command_id))
        .bind(&text)
        .bind(&invoke_skill)
        .bind(db::ts(db::now()))
        .execute(&mut *tx)
        .await?;
    store::append_event(&mut tx, id, "steering_queued", json!({"user_id":principal.user_id}))
        .await
        .map_err(failed("could not persist steering"))?;
    tx.commit().await?;
    state.wake.notify_one();
    Ok((StatusCode::ACCEPTED, Json(run)))
}

/// Cancel a run (control authority). Queued and awaiting-input runs end at once; a running
/// run stops at its next checkpoint. Remote jobs already started may keep running.
#[utoipa::path(post,path="/api/v3/bots/{bot_id}/runs/{run_id}/cancel",params(("bot_id"=Uuid,Path),("run_id"=Uuid,Path)),responses((status=200,body=Run),(status=403,body=ErrorBody),(status=404,body=ErrorBody)),tag="Agent Chat",security(("cookie"=[]),("bearer"=[])))]
pub async fn cancel(
    State(state): State<AppState>,
    principal: Principal,
    Path(RunPath { bot_id, run_id: id }): Path<RunPath>,
) -> ApiResult<Json<Run>> {
    principal.control()?;
    let mut tx = principal.write(&state).await?;
    let current = run_in(&mut tx, bot_id, id).await?;
    if !current.status.terminal() {
        sqlx::query("UPDATE runs SET cancel_requested=1,cancelled_by=$2,status=CASE WHEN status IN ('queued','awaiting_input') THEN 'cancelled' ELSE status END WHERE id=$1")
            .bind(db::id(id))
            .bind(db::id(principal.user_id))
            .execute(&mut *tx)
            .await?;
        store::sync_run_status(&mut tx, id).await.map_err(failed("could not record the run status"))?;
        store::append_event(&mut tx, id, "cancel_requested", json!({"user_id":principal.user_id,"message":"Provider/new tool execution will stop; existing remote jobs may still be running","remote_job":current.remote_job}))
            .await
            .map_err(failed("could not persist cancellation"))?;
        if current.status != RunStatus::Running {
            store::repair_terminal_tools(&mut tx, current.session_id)
                .await
                .map_err(failed("could not persist interrupted tool results"))?;
            store::append_event(&mut tx, id, "run_end", json!({"status":"cancelled"}))
                .await
                .map_err(failed("could not persist cancellation"))?;
        }
    }
    let run = reload_run(&mut tx, id).await?;
    tx.commit().await?;
    Ok(Json(run))
}

/// The run's exact-action approvals, oldest first (`after` = an approval id);
/// `status=pending` lists only unresolved ones. A full page carries `x-next-cursor`.
/// A pending approval past its expiry reads as `expired`.
#[utoipa::path(get,path="/api/v3/bots/{bot_id}/runs/{run_id}/approvals",params(("bot_id"=Uuid,Path),("run_id"=Uuid,Path),ApprovalPage),responses((status=200,body=[Approval]),(status=404,body=ErrorBody)),tag="Agent Chat",security(("cookie"=[]),("bearer"=[])))]
pub async fn approvals(
    State(state): State<AppState>,
    principal: Principal,
    Path(RunPath { bot_id, run_id: id }): Path<RunPath>,
    Query(query): Query<ApprovalPage>,
) -> ApiResult<Response> {
    let pending = match query.status.as_deref() {
        None => false,
        Some("pending") => true,
        Some(_) => return Err(ApiError::bad("status must be pending")),
    };
    let page = Page { limit: query.limit, after: query.after };
    let limit = page.limit(100);
    let mut tx = principal.read(&state).await?;
    run_in(&mut tx, bot_id, id).await?;
    let rows = sqlx::query("SELECT * FROM approvals WHERE run_id=$1 AND (NOT $4 OR status='pending') AND ($2 IS NULL OR (created_at,id)>(SELECT created_at,id FROM approvals WHERE id=$2 AND run_id=$1)) ORDER BY created_at,id LIMIT $3")
        .bind(db::id(id))
        .bind(db::opt_id(page.uuid()?))
        .bind(limit)
        .bind(pending)
        .fetch_all(&mut *tx)
        .await?;
    let headers = next_page(&rows, limit)?;
    let now = db::now();
    let mut result = Vec::with_capacity(rows.len());
    for row in rows {
        let expires_at = row.time("expires_at")?;
        let status: String = row.try_get("status")?;
        let call: ToolCall = serde_json::from_value(row.try_get("tool_call")?)?;
        // Approval is an executable contract, not a lossy trace preview. Keep all
        // bounded arguments, with credentials redacted but no content truncation.
        let encoded = serde_json::to_string(&call).map_err(|_| ApiError::unavailable("invalid stored approval"))?;
        let safe_call = serde_json::from_str(&store::redact_text(&encoded, &state.config))
            .map_err(|_| ApiError::unavailable("invalid stored approval"))?;
        let mut binding = store::sanitize(&row.try_get::<Value, _>("binding")?, &state.config);
        crate::secret_use::name_owners(&mut tx, &mut binding).await?;
        result.push(Approval {
            id: row.uuid("id")?,
            run_id: id,
            resolved_by: row.opt_uuid("resolved_by")?,
            tool_call: safe_call,
            binding,
            status: if status == "pending" && expires_at < now { "expired".into() } else { status },
            expires_at,
        });
    }
    tx.commit().await?;
    Ok((headers, Json(result)).into_response())
}

/// Approve or deny a paused run's exact-action approval (control authority) and resume
/// it. The approval's digest must still match the exact call, workspace and repository;
/// approving needs the run's initiating authority intact. Approving `propose_plan` leaves
/// plan mode; a denial records an error result (with the note) for the model.
#[utoipa::path(post,path="/api/v3/bots/{bot_id}/approvals/{approval_id}/resolve",params(("bot_id"=Uuid,Path),("approval_id"=Uuid,Path)),request_body=ResolveApproval,responses((status=200,body=Run),(status=403,body=ErrorBody),(status=404,body=ErrorBody),(status=409,body=ErrorBody)),tag="Agent Chat",security(("cookie"=[]),("bearer"=[])))]
pub async fn resolve(
    State(state): State<AppState>,
    principal: Principal,
    Path(ApprovalPath { bot_id, approval_id: id }): Path<ApprovalPath>,
    Json(input): Json<ResolveApproval>,
) -> ApiResult<Json<Run>> {
    principal.control()?;
    let note = input
        .note
        .as_deref()
        .map(str::trim)
        .filter(|note| !note.is_empty())
        .map(|note| store::redact_text(note, &state.config));
    if note.as_ref().is_some_and(|note| note.chars().count() > 4000) {
        return Err(ApiError::bad("note must contain at most 4000 characters"));
    }
    let mut tx = principal.write(&state).await?;
    let approval = sqlx::query("SELECT a.* FROM approvals a JOIN runs r ON r.id=a.run_id JOIN sessions s ON s.id=r.session_id WHERE a.id=$1 AND s.bot_id=$2")
        .bind(db::id(id))
        .bind(db::id(bot_id))
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(ApiError::not_found)?;
    let run_id = approval.uuid("run_id")?;
    let run = reload_run(&mut tx, run_id).await?;
    if run.status != RunStatus::AwaitingInput {
        return Err(ApiError::conflict("run must be paused awaiting input"));
    }
    if approval.try_get::<String, _>("status")? != "pending" {
        return Err(ApiError::conflict("approval has already been resolved"));
    }
    let session = session_in(&mut tx, bot_id, run.session_id).await?;
    let call: ToolCall = serde_json::from_value(approval.try_get("tool_call")?)?;
    let context = store::tool_context(&mut tx, session.id, run_id)
        .await
        .map_err(failed("could not inspect approval authority"))?;
    let binding = store::approval_binding(&mut tx, run_id, &context, &call)
        .await
        .map_err(failed("could not inspect approval authority"))?;
    let digest = store::digest(&json!({"call":call,"binding":binding})).map_err(|_| ApiError::bad("invalid approval digest"))?;
    if digest != approval.try_get::<String, _>("digest")? {
        return Err(ApiError::conflict("approval no longer matches exact workspace/repository/action"));
    }
    // Using a Secrets Store entry is its owner's decision alone: a call naming secrets is
    // resolved only from a browser session of the user who owns every named vault.
    crate::secret_use::approver_owns(&mut tx, &principal, &binding).await?;
    let expired = approval.time("expires_at")? <= db::now();
    let approved = input.approved && !expired;
    if approved
        && !store::run_authorized(&mut tx, run_id)
            .await
            .map_err(failed("could not inspect initiating authority"))?
    {
        return Err(ApiError::conflict("initiating actor or integration authority was revoked; cancel this run"));
    }
    let status = if expired {
        "expired"
    } else if approved {
        "approved"
    } else {
        "denied"
    };
    sqlx::query("UPDATE approvals SET status=$2,resolved_by=$3,approver_user_version=$4,approver_credential_id=$5,approver_credential_kind=$6,note=$7 WHERE id=$1")
        .bind(db::id(id))
        .bind(status)
        .bind(db::id(principal.user_id))
        .bind(principal.user_version)
        .bind(db::id(principal.credential_id))
        .bind(&principal.credential_kind)
        .bind(&note)
        .execute(&mut *tx)
        .await?;
    if approved && call.name == "propose_plan" {
        // Leaving plan mode commits with the approval; the resumed run recomputes its tools.
        let title = crate::runtime::plan_arguments(&call)
            .ok()
            .filter(|_| session.title == "Untitled session")
            .map(|(title, _)| store::redact_text(&title, &state.config));
        let row = sqlx::query("UPDATE sessions SET mode='default',title=COALESCE($2,title),updated_at=$3 WHERE id=$1 RETURNING *")
            .bind(db::id(session.id))
            .bind(title)
            .bind(db::ts(db::now()))
            .fetch_one(&mut *tx)
            .await?;
        store::session_update(&mut tx, &store::session(&row)?, "session.updated")
            .await
            .map_err(failed("could not persist session update"))?;
    }
    // An adoption approval belongs to no model tool call: the resumed run completes the
    // waiting original call with the outcome instead of a transcript entry here.
    if !approved && call.name != crate::runtime::ADOPTION_TOOL {
        let result = ToolResult::error(crate::runtime::denial_message(&call.name, !expired, note.as_deref()));
        let value = serde_json::to_value(&result)?;
        sqlx::query("UPDATE tool_invocations SET state='completed',result=$3 WHERE run_id=$1 AND call_id=$2")
            .bind(db::id(run_id))
            .bind(&call.id)
            .bind(&value)
            .execute(&mut *tx)
            .await?;
        let mut message = Message::text("tool", serde_json::to_string(&result)?);
        message.tool_call_id = Some(call.id.clone());
        message.is_error = true;
        let message = serde_json::to_value(&message)?;
        insert_message(&mut tx, session.id, run_id, None, &message).await?;
        append_context(&mut tx, session.id, &message).await?;
        store::append_event(&mut tx, run_id, "tool_result", json!({"tool_call_id":call.id,"result":value}))
            .await
            .map_err(failed("could not persist denied result"))?;
        store::append_event(&mut tx, run_id, "message", json!({"message":message}))
            .await
            .map_err(failed("could not persist denied result"))?;
    }
    set_run_queued(&mut tx, run_id).await?;
    store::append_event(&mut tx, run_id, "approval_resolved", json!({"approval_id":id,"status":status,"user_id":principal.user_id}))
        .await
        .map_err(failed("could not persist approval resolution"))?;
    let run = reload_run(&mut tx, run_id).await?;
    tx.commit().await?;
    state.wake.notify_one();
    Ok(Json(run))
}

// ── workspace ────────────────────────────────────────────────────────────────

#[derive(Default, Deserialize, utoipa::IntoParams)]
pub struct DiffQuery {
    /// Workspace checkout (`owner/name` or its dir); defaults like the agent's tools.
    pub repo: Option<String>,
}
/// Read-only `git diff` of one of the session's checkouts through Buildr.
#[utoipa::path(get,path="/api/v3/bots/{bot_id}/sessions/{session_id}/diff",params(("bot_id"=Uuid,Path),("session_id"=Uuid,Path),DiffQuery),responses((status=200,description="Read-only Buildr git diff ToolResult",body=Object),(status=409,body=ErrorBody),(status=502,body=ErrorBody),(status=503,body=ErrorBody)),tag="Agent Chat",security(("cookie"=[]),("bearer"=[])))]
pub async fn diff(
    State(state): State<AppState>,
    principal: Principal,
    Path(SessionPath { bot_id, session_id: id }): Path<SessionPath>,
    Query(query): Query<DiffQuery>,
) -> ApiResult<Json<Value>> {
    if query.repo.as_deref().is_some_and(|repo| repo.is_empty() || repo.len() > 201) {
        return Err(ApiError::bad("repo must be owner/name or a checkout directory"));
    }
    let session = owned_session(&state, &principal, bot_id, id).await?;
    let state = crate::integrations::state_for_remote_session(&state, &session).await?;
    let workspace = session.workspace_id.ok_or_else(|| ApiError::conflict("session has no bound workspace"))?;
    let client = state.buildr.as_ref().ok_or_else(|| ApiError::unavailable("Buildr not configured"))?;
    client.verify_workspace(workspace).await.map_err(|e| {
        ApiError::new(StatusCode::BAD_GATEWAY, "workspace_verification_failed", store::redact_text(&e.to_string(), &state.config))
    })?;
    let context = {
        let mut tx = principal.read(&state).await?;
        let context = store::tool_context(&mut tx, session.id, Uuid::nil())
            .await
            .map_err(failed("could not inspect session checkouts"))?;
        tx.commit().await?;
        context
    };
    if context.workspace_id != Some(workspace) {
        return Err(ApiError::conflict("session workspace binding changed"));
    }
    if let Err(error) = starkbot_buildr::resolve_checkout(query.repo.as_deref(), &context) {
        return Err(ApiError::new(StatusCode::CONFLICT, "unknown_checkout", error.to_string()));
    }
    let value = state
        .executor
        .as_ref()
        .ok_or_else(|| ApiError::unavailable("Buildr not configured"))?
        .diff(&context, query.repo.as_deref())
        .await
        .map_err(|e| ApiError::new(StatusCode::BAD_GATEWAY, "remote_error", store::redact_text(&e.to_string(), &state.config)))?;
    Ok(Json(store::sanitize(&serde_json::to_value(value)?, &state.config)))
}

/// Checkouts of the session's bound workspace (shared with the bot's other sessions), with
/// this session's branch and each lease holder; empty when unbound.
#[utoipa::path(get,path="/api/v3/bots/{bot_id}/sessions/{session_id}/checkouts",params(("bot_id"=Uuid,Path),("session_id"=Uuid,Path)),responses((status=200,body=[Checkout]),(status=404,body=ErrorBody)),tag="Agent Chat",security(("cookie"=[]),("bearer"=[])))]
pub async fn checkouts(
    State(state): State<AppState>,
    principal: Principal,
    Path(SessionPath { bot_id, session_id: id }): Path<SessionPath>,
) -> ApiResult<Json<Vec<Checkout>>> {
    let mut tx = principal.read(&state).await?;
    let session = session_in(&mut tx, bot_id, id).await?;
    let checkouts = store::workspace_checkouts(&mut tx, session.id, session.workspace_id)
        .await
        .map_err(failed("could not read session checkouts"))?;
    tx.commit().await?;
    Ok(Json(checkouts))
}

/// A bot's persistent workspace, shared by its Agent Chat sessions.
#[derive(serde::Serialize, utoipa::ToSchema)]
pub struct BotWorkspace {
    pub workspace_id: Uuid,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub created_by_session: Uuid,
    /// Owned by the instance's live Buildr connection; only then do sessions reuse it.
    pub current_connection: bool,
    /// Live Buildr status (for example `ready` or `hibernated`) when observable.
    pub status: Option<String>,
    pub status_error: Option<String>,
    pub checkouts: Vec<BotWorkspaceCheckout>,
    /// Sessions currently attached (most recently active first, at most 100).
    pub sessions: Vec<AttachedSession>,
    /// Whether the caller may force-release checkout leases (an admin, or the bot's
    /// creator, with control authority): `POST .../workspace/release-lease`.
    pub can_release_leases: bool,
}
#[derive(serde::Serialize, utoipa::ToSchema)]
pub struct BotWorkspaceCheckout {
    /// Remote `owner/name`; null for the workspace's unpublished `app` checkout.
    pub repo: Option<String>,
    pub dir: String,
    pub default_branch: Option<String>,
    pub created_by_session: Uuid,
    /// Session holding the working-tree lease (it may have uncommitted changes).
    pub lease_session_id: Option<Uuid>,
    pub lease_session_title: Option<String>,
    /// The holder's state (`active`, `unreconciled` with the run to resolve, or `idle`).
    pub lease: Option<LeaseHolder>,
    /// Per-session branches `starkbot/<session-id>` created in this checkout.
    pub branches: Vec<String>,
}
#[derive(serde::Serialize, utoipa::ToSchema)]
pub struct AttachedSession {
    pub id: Uuid,
    pub title: String,
}
fn workspace_checkout(row: &SqliteRow) -> ApiResult<BotWorkspaceCheckout> {
    Ok(BotWorkspaceCheckout {
        repo: row.try_get("repo")?,
        dir: row.try_get("dir")?,
        default_branch: row.try_get("default_branch")?,
        created_by_session: row.uuid("created_by_session")?,
        lease_session_id: row.opt_uuid("lease_session_id")?,
        lease_session_title: row.try_get("lease_session_title")?,
        lease: None,
        branches: serde_json::from_value(row.try_get("branches")?)?,
    })
}
/// The bot's shared workspace with its checkouts and lease holders; null when it has none.
#[utoipa::path(get,path="/api/v3/bots/{bot_id}/workspace",params(("bot_id"=Uuid,Path)),responses((status=200,body=Option<BotWorkspace>),(status=404,body=ErrorBody)),tag="Agent Chat",security(("cookie"=[]),("bearer"=[])))]
pub async fn bot_workspace(
    State(state): State<AppState>,
    principal: Principal,
    Path(BotPath { bot_id }): Path<BotPath>,
) -> ApiResult<Json<Option<BotWorkspace>>> {
    let mut tx = principal.read(&state).await?;
    bot_exists(&mut tx, bot_id).await?;
    let Some(row) = sqlx::query("SELECT workspace_id,integration_id,integration_version,created_by_session,created_at FROM bot_workspaces WHERE bot_id=$1")
        .bind(db::id(bot_id))
        .fetch_optional(&mut *tx)
        .await?
    else {
        return Ok(Json(None));
    };
    let workspace_id = row.uuid("workspace_id")?;
    let mut checkouts = sqlx::query(
        "SELECT w.repo,w.dir,w.default_branch,w.created_by_session,w.lease_session_id,s.title AS lease_session_title,
          (SELECT json_group_array(branch) FROM (SELECT b.branch FROM checkout_branches b WHERE b.workspace_id=w.workspace_id AND b.dir=w.dir ORDER BY b.created_at,b.branch)) AS branches
          FROM workspace_checkouts w LEFT JOIN sessions s ON s.id=w.lease_session_id WHERE w.workspace_id=$1 ORDER BY w.created_at,w.dir",
    )
    .bind(db::id(workspace_id))
    .fetch_all(&mut *tx)
    .await?
    .iter()
    .map(workspace_checkout)
    .collect::<ApiResult<Vec<_>>>()?;
    for checkout in &mut checkouts {
        if let Some(holder) = checkout.lease_session_id {
            checkout.lease = Some(store::lease_holder(&mut tx, holder).await.map_err(failed("could not read lease holders"))?);
        }
    }
    let can_release_leases = lease_authority(&mut tx, &principal, bot_id).await?;
    let sessions = sqlx::query("SELECT id,title FROM sessions WHERE workspace_id=$1 ORDER BY updated_at DESC,id LIMIT 100")
        .bind(db::id(workspace_id))
        .fetch_all(&mut *tx)
        .await?
        .iter()
        .map(|row| Ok(AttachedSession { id: row.uuid("id")?, title: row.try_get("title")? }))
        .collect::<Result<Vec<_>, sqlx::Error>>()?;
    tx.commit().await?;
    // Live status is observed only through the connection that owns the workspace.
    let owner = (row.uuid("integration_id")?, row.try_get::<i64, _>("integration_version")?);
    let (current_connection, status, status_error) = match crate::integrations::instance_buildr(&state).await {
        Ok(Some((connection, client))) if connection == owner => match client.workspace_status(workspace_id).await {
            Ok(workspace) => (true, workspace["status"].as_str().map(str::to_owned), None),
            Err(error) => (true, None, Some(store::redact_text(&error.to_string(), &state.config))),
        },
        Ok(_) => (
            false,
            None,
            Some("created by a Buildr connection that is no longer the instance's; the next workspace_create provisions a new one".into()),
        ),
        Err(error) => (false, None, Some(error.2)),
    };
    Ok(Json(Some(BotWorkspace {
        workspace_id,
        created_at: row.time("created_at")?,
        created_by_session: row.uuid("created_by_session")?,
        current_connection,
        status,
        status_error,
        checkouts,
        sessions,
        can_release_leases,
    })))
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ReleaseLease {
    /// The checkout's directory in the bot's workspace.
    pub dir: String,
    /// The holder the caller saw: refused (409) when the lease moved since.
    pub session_id: Uuid,
}
#[derive(serde::Serialize, utoipa::ToSchema)]
pub struct AbandonedOperation {
    pub run_id: Uuid,
    pub tool_call_id: String,
    pub tool: String,
}
#[derive(serde::Serialize, utoipa::ToSchema)]
pub struct LeaseRelease {
    pub workspace_id: Uuid,
    pub repo: Option<String>,
    pub dir: String,
    pub previous_session_id: Uuid,
    /// The holder's runs cancelled (they were queued or awaiting input).
    pub cancelled_run_ids: Vec<Uuid>,
    /// The holder's running runs: cancellation was requested; they stop at their next step.
    pub stopping_run_ids: Vec<Uuid>,
    /// The holder's unresolved operations, settled as abandoned by the user.
    pub abandoned: Vec<AbandonedOperation>,
    /// Whether the tree holds uncommitted changes (`null`: it could not be checked).
    pub dirty: Option<bool>,
    pub message: String,
}
/// Whether `principal` may force-release `bot_id`'s checkout leases: with control
/// authority, an admin or the bot's creator. `not_found` when the bot does not exist.
async fn lease_authority(c: &mut SqliteConnection, principal: &Principal, bot_id: Uuid) -> ApiResult<bool> {
    let row = sqlx::query("SELECT created_by FROM bots WHERE id=$1")
        .bind(db::id(bot_id))
        .fetch_optional(&mut *c)
        .await?
        .ok_or_else(ApiError::not_found)?;
    Ok(principal.control().is_ok() && (principal.role == "admin" || row.opt_uuid("created_by")? == Some(principal.user_id)))
}
/// The checkout `dir` of the bot's workspace whose lease `holder` holds; 409 when the
/// bot has no workspace or the lease moved, 404 for an unknown checkout.
async fn leased_checkout(c: &mut SqliteConnection, bot_id: Uuid, dir: &str, holder: Uuid) -> ApiResult<(Uuid, (Uuid, i64), Checkout)> {
    let bot = sqlx::query("SELECT workspace_id,integration_id,integration_version FROM bot_workspaces WHERE bot_id=$1")
        .bind(db::id(bot_id))
        .fetch_optional(&mut *c)
        .await?
        .ok_or_else(|| ApiError::conflict("this bot has no workspace"))?;
    let workspace = bot.uuid("workspace_id")?;
    let row = sqlx::query("SELECT repo,dir,default_branch,lease_session_id FROM workspace_checkouts WHERE workspace_id=$1 AND dir=$2")
        .bind(db::id(workspace))
        .bind(dir)
        .fetch_optional(&mut *c)
        .await?
        .ok_or_else(ApiError::not_found)?;
    let checkout = Checkout {
        repo: row.try_get("repo")?,
        dir: row.try_get("dir")?,
        branch: None,
        default_branch: row.try_get("default_branch")?,
        lease_session_id: row.opt_uuid("lease_session_id")?,
        lease: None,
    };
    if checkout.lease_session_id != Some(holder) {
        return Err(ApiError::conflict("the checkout's lease is no longer held by that session; refresh and retry"));
    }
    Ok((workspace, (bot.uuid("integration_id")?, bot.try_get("integration_version")?), checkout))
}
/// The bot's manager (an admin, or its creator, with control authority) force-releases a
/// checkout's working-tree lease held by a stuck session: the holder's queued, awaiting
/// or running runs are cancelled (cancel semantics), its unresolved operations are
/// settled as abandoned by the user (`operation_abandoned` events naming them), and the
/// lease is cleared. Files are never touched: a dirty tree's uncommitted changes become
/// an orphaned checkout, which the next session to change it must adopt with the user's
/// approval.
#[utoipa::path(post,path="/api/v3/bots/{bot_id}/workspace/release-lease",request_body=ReleaseLease,params(("bot_id"=Uuid,Path)),responses((status=200,body=LeaseRelease),(status=403,body=ErrorBody),(status=404,body=ErrorBody),(status=409,body=ErrorBody)),tag="Agent Chat",security(("cookie"=[]),("bearer"=[])))]
pub async fn release_lease(
    State(state): State<AppState>,
    principal: Principal,
    Path(BotPath { bot_id }): Path<BotPath>,
    Json(input): Json<ReleaseLease>,
) -> ApiResult<Json<LeaseRelease>> {
    let holder = input.session_id;
    // Read the checkout and check authority first; the tree is inspected before the
    // transaction that releases it (no transaction is held over network I/O).
    let (workspace, owner, checkout) = {
        let mut tx = principal.read(&state).await?;
        if !lease_authority(&mut tx, &principal, bot_id).await? {
            return Err(ApiError::forbidden());
        }
        let found = leased_checkout(&mut tx, bot_id, &input.dir, holder).await?;
        tx.commit().await?;
        found
    };
    let dirty = match &checkout.repo {
        // The unpublished app checkout has no git history to tell.
        None => None,
        Some(_) => match crate::integrations::instance_buildr(&state).await {
            Ok(Some((connection, client))) if connection == owner => client.checkout_clean(workspace, &checkout).await.ok().map(|clean| !clean),
            _ => None,
        },
    };
    let mut tx = principal.write(&state).await?;
    if !lease_authority(&mut tx, &principal, bot_id).await? {
        return Err(ApiError::forbidden());
    }
    if leased_checkout(&mut tx, bot_id, &checkout.dir, holder).await?.0 != workspace {
        return Err(ApiError::conflict("the bot's workspace changed; refresh and retry"));
    }
    if checkout.repo.is_none() {
        let publishing: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM session_publications WHERE session_id=$1 AND json_extract(state,'$.stage')<>'succeeded')")
            .bind(db::id(holder))
            .fetch_one(&mut *tx)
            .await?;
        if publishing {
            return Err(ApiError::conflict(
                "the holder's publication of this app checkout is unfinished; resume or reconcile that publication before releasing its lease",
            ));
        }
    }
    let user = principal.user_id;
    // Existing cancel semantics: queued and awaiting runs end now, running ones are asked to stop.
    let active = sqlx::query("SELECT id,status,remote_job FROM runs WHERE session_id=$1 AND status IN ('queued','running','awaiting_input') ORDER BY created_at,id")
        .bind(db::id(holder))
        .fetch_all(&mut *tx)
        .await?;
    let (mut cancelled, mut stopping) = (Vec::new(), Vec::new());
    for row in &active {
        let run = row.uuid("id")?;
        let running = row.try_get::<String, _>("status")? == "running";
        sqlx::query("UPDATE runs SET cancel_requested=1,cancelled_by=$2,status=CASE WHEN status IN ('queued','awaiting_input') THEN 'cancelled' ELSE status END WHERE id=$1")
            .bind(db::id(run))
            .bind(db::id(user))
            .execute(&mut *tx)
            .await?;
        store::sync_run_status(&mut tx, run).await.map_err(failed("could not record the run status"))?;
        store::append_event(&mut tx, run, "cancel_requested", json!({"user_id":user,"reason":"checkout_lease_released","dir":checkout.dir,
            "message":"Provider/new tool execution will stop; existing remote jobs may still be running","remote_job":row.try_get::<Option<Value>, _>("remote_job")?}))
            .await
            .map_err(failed("could not persist cancellation"))?;
        if running {
            stopping.push(run);
        } else {
            store::append_event(&mut tx, run, "run_end", json!({"status":"cancelled"}))
                .await
                .map_err(failed("could not persist cancellation"))?;
            cancelled.push(run);
        }
    }
    if !cancelled.is_empty() {
        store::repair_terminal_tools(&mut tx, holder)
            .await
            .map_err(failed("could not persist interrupted tool results"))?;
    }
    let label = checkout.label().to_owned();
    let unresolved = sqlx::query(
        "SELECT run_id,call FROM unresolved_invocations WHERE session_id=$1 AND run_status NOT IN ('queued','running') ORDER BY created_at,call_id LIMIT 1024",
    )
    .bind(db::id(holder))
    .fetch_all(&mut *tx)
    .await?;
    let mut abandoned = Vec::with_capacity(unresolved.len());
    for row in unresolved {
        let run = row.uuid("run_id")?;
        let call: ToolCall = serde_json::from_value(row.try_get("call")?)?;
        let result = ToolResult {
            content: json!({"error":format!("This {} call's outcome was never confirmed, and the user force-released this session's lease of checkout {label}, abandoning it: whether it applied is unknown. Nothing of this session is in flight any more; inspect its effect before relying on it.", call.name),"outcome":"abandoned","abandoned_by_user":user}),
            is_error: true,
            remote_job_id: None,
            disposition: Some("remote_unknown_settled".into()),
        };
        if store::settle_invocation(&mut tx, run, &call.id, &result, json!({"by":"lease_release","user_id":user,"dir":checkout.dir}))
            .await
            .map_err(failed("could not persist abandoned operations"))?
        {
            store::append_event(&mut tx, run, "operation_abandoned", json!({"tool_call_id":call.id,"tool":call.name,"user_id":user,"reason":"checkout_lease_released","dir":checkout.dir}))
                .await
                .map_err(failed("could not persist abandoned operations"))?;
            abandoned.push(AbandonedOperation { run_id: run, tool_call_id: call.id, tool: call.name });
        }
    }
    sqlx::query("UPDATE workspace_checkouts SET lease_session_id=NULL WHERE workspace_id=$1 AND dir=$2 AND lease_session_id=$3")
        .bind(db::id(workspace))
        .bind(&checkout.dir)
        .bind(db::id(holder))
        .execute(&mut *tx)
        .await?;
    let message = match dirty {
        Some(true) => format!(
            "Released the lease of {label}. Its tree still holds the previous holder's uncommitted changes, untouched: they are now an orphaned checkout, so the next session that changes it asks the user's approval to adopt them."
        ),
        Some(false) => format!("Released the lease of {label}. Its tree is clean; the next session that changes it takes the lease."),
        None if checkout.repo.is_none() => format!(
            "Released the lease of {label}. It has no git history, so whether it holds the previous holder's changes cannot be told; they were left untouched."
        ),
        None => format!(
            "Released the lease of {label}. Whether its tree holds uncommitted changes could not be checked; nothing was touched, and if it does, the next session that changes it asks the user's approval to adopt them."
        ),
    };
    let data = json!({"bot_id":bot_id,"workspace_id":workspace,"repo":checkout.repo,"dir":checkout.dir,"previous_session_id":holder,"cancelled_run_ids":cancelled,
        "stopping_run_ids":stopping,"abandoned_call_ids":abandoned.iter().map(|a| &a.tool_call_id).collect::<Vec<_>>(),"dirty":dirty});
    audit(&mut tx, &principal, "checkout_lease_released", holder, &data).await?;
    let newest = sqlx::query("SELECT id FROM runs WHERE session_id=$1 ORDER BY created_at DESC,id DESC LIMIT 1")
        .bind(db::id(holder))
        .fetch_optional(&mut *tx)
        .await?
        .map(|row| row.uuid("id"))
        .transpose()?;
    if let Some(run) = newest {
        store::append_event(&mut tx, run, "checkout_lease_released", json!({"user_id":user,"workspace_id":workspace,"repo":checkout.repo,"dir":checkout.dir,"dirty":dirty}))
            .await
            .map_err(failed("could not persist the lease release"))?;
    }
    tx.commit().await?;
    Ok(Json(LeaseRelease {
        workspace_id: workspace,
        repo: checkout.repo,
        dir: checkout.dir,
        previous_session_id: holder,
        cancelled_run_ids: cancelled,
        stopping_run_ids: stopping,
        abandoned,
        dirty,
        message,
    }))
}

/// Detach the session from the bot's shared workspace (control authority, no active run,
/// no unfinished publication or unresolved remote effect). Its working-tree leases are
/// released only where Buildr verifies the tree clean; dirty trees keep their lease.
#[utoipa::path(post,path="/api/v3/bots/{bot_id}/sessions/{session_id}/release-workspace",params(("bot_id"=Uuid,Path),("session_id"=Uuid,Path)),responses((status=200,body=Session),(status=403,body=ErrorBody),(status=409,body=ErrorBody)),tag="Agent Chat",security(("cookie"=[]),("bearer"=[])))]
pub async fn release_workspace(
    State(state): State<AppState>,
    principal: Principal,
    Path(SessionPath { bot_id, session_id: id }): Path<SessionPath>,
) -> ApiResult<Json<Session>> {
    principal.control()?;
    // Remote checks happen before the write transaction, and only while no run of this
    // session is active; the commit rechecks the binding, the lease holder, and that no
    // run started since.
    let checked_at = db::now();
    let (session, leased) = {
        let mut tx = principal.read(&state).await?;
        let session = session_in(&mut tx, bot_id, id).await?;
        if session_run_active(&mut tx, id).await? {
            return Err(ApiError::conflict(
                "workspace cannot be released while any run is queued, running, or awaiting input",
            ));
        }
        let leased = sqlx::query("SELECT repo,dir,default_branch FROM workspace_checkouts WHERE workspace_id=$1 AND lease_session_id=$2 ORDER BY dir")
            .bind(db::opt_id(session.workspace_id))
            .bind(db::id(id))
            .fetch_all(&mut *tx)
            .await?
            .iter()
            .map(|row| {
                Ok(Checkout {
                    repo: row.try_get("repo")?,
                    dir: row.try_get("dir")?,
                    branch: None,
                    default_branch: row.try_get("default_branch")?,
                    lease_session_id: Some(id),
                    lease: None,
                })
            })
            .collect::<Result<Vec<_>, sqlx::Error>>()?;
        tx.commit().await?;
        (session, leased)
    };
    // The unpublished app checkout has no git state to verify; an unfinished publication
    // of it refuses the whole release below.
    let mut clean: Vec<String> = leased.iter().filter(|c| c.repo.is_none()).map(|c| c.dir.clone()).collect();
    if let Some(workspace) = session.workspace_id.filter(|_| leased.iter().any(|c| c.repo.is_some())) {
        // Unverifiable trees keep their lease: uncommitted work is never handed over.
        if let Ok(remote) = crate::integrations::state_for_remote_session(&state, &session).await
            && let Some(client) = remote.buildr.as_ref()
        {
            for checkout in leased.iter().filter(|c| c.repo.is_some()) {
                if client.checkout_clean(workspace, checkout).await.unwrap_or(false) {
                    clean.push(checkout.dir.clone());
                }
            }
        }
    }
    let mut tx = principal.write(&state).await?;
    let current = session_in(&mut tx, bot_id, id).await?;
    if current.workspace_id != session.workspace_id {
        return Err(ApiError::conflict("session workspace binding changed; retry the release"));
    }
    let active: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM runs WHERE session_id=$1 AND (status IN ('queued','running','awaiting_input') OR created_at>=$2))")
        .bind(db::id(id))
        .bind(db::ts(checked_at))
        .fetch_one(&mut *tx)
        .await?;
    if active {
        return Err(ApiError::conflict(
            "workspace cannot be released while any run is queued, running, or awaiting input",
        ));
    }
    let publishing: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM session_publications WHERE session_id=$1 AND json_extract(state,'$.stage')<>'succeeded')")
        .bind(db::id(id))
        .fetch_one(&mut *tx)
        .await?;
    if publishing {
        return Err(ApiError::conflict(
            "workspace is retained by a durable publication; resume/reconcile that publication before release",
        ));
    }
    if store::has_unresolved(&mut tx, id, None, None)
        .await
        .map_err(failed("could not inspect unresolved remote processes"))?
    {
        return Err(ApiError::conflict("workspace has unresolved remote effects; reconcile known jobs before release"));
    }
    // The bot's workspace and its checkouts stay for the bot's other sessions; this
    // session keeps its branches there and the leases of trees it left dirty.
    let released: Vec<String> = sqlx::query_scalar("UPDATE workspace_checkouts SET lease_session_id=NULL WHERE workspace_id=$1 AND lease_session_id=$2 AND dir IN (SELECT value FROM json_each($3)) RETURNING dir")
        .bind(db::opt_id(current.workspace_id))
        .bind(db::id(id))
        .bind(serde_json::to_string(&clean)?)
        .fetch_all(&mut *tx)
        .await?;
    let kept: Vec<String> = sqlx::query_scalar("SELECT dir FROM workspace_checkouts WHERE workspace_id=$1 AND lease_session_id=$2 ORDER BY dir")
        .bind(db::opt_id(current.workspace_id))
        .bind(db::id(id))
        .fetch_all(&mut *tx)
        .await?;
    let data = json!({"workspace_id":current.workspace_id,"leases_released":released,"leases_kept":kept});
    audit(&mut tx, &principal, "workspace_released", id, &data).await?;
    let row = sqlx::query("UPDATE sessions SET workspace_id=NULL,updated_at=$2 WHERE id=$1 RETURNING *")
        .bind(db::id(id))
        .bind(db::ts(db::now()))
        .fetch_one(&mut *tx)
        .await?;
    let released = store::session(&row)?;
    store::session_update(&mut tx, &released, "session.updated")
        .await
        .map_err(failed("could not publish workspace release"))?;
    tx.commit().await?;
    Ok(Json(released))
}

/// Settle a paused or ended run's unresolved remote effects from independent evidence
/// (control authority): known Buildr jobs are observed, unconfirmed file writes are read
/// back, and an unresolved `pull_request` is re-issued once (Buildr returns the open pull
/// request for the same head and base, never a duplicate). Nothing else is replayed; a
/// run paused on a pull request settled here resumes once nothing is left unresolved.
#[utoipa::path(post,path="/api/v3/bots/{bot_id}/runs/{run_id}/reconcile",params(("bot_id"=Uuid,Path),("run_id"=Uuid,Path)),responses((status=200,body=Run),(status=403,body=ErrorBody),(status=409,body=ErrorBody),(status=502,body=ErrorBody),(status=503,body=ErrorBody)),tag="Agent Chat",security(("cookie"=[]),("bearer"=[])))]
pub async fn reconcile(
    State(state): State<AppState>,
    principal: Principal,
    Path(RunPath { bot_id, run_id: id }): Path<RunPath>,
) -> ApiResult<Json<Run>> {
    principal.control()?;
    let run = owned_run(&state, &principal, bot_id, id).await?;
    if matches!(run.status, RunStatus::Running | RunStatus::Queued) {
        return Err(ApiError::conflict("pause or cancel the run before reconciling remote jobs"));
    }
    let session = owned_session(&state, &principal, bot_id, run.session_id).await?;
    let state = crate::integrations::state_for_remote_run(&state, &session, id).await?;
    let mut read_tx = principal.read(&state).await?;
    let rows = sqlx::query(
        "SELECT call_id,checkpoint,result FROM tool_invocations WHERE run_id=$1
          AND (state IN ('started','indeterminate') OR COALESCE(json_extract(result,'$.disposition'),'') NOT IN ('','remote_finished','remote_not_started','cancelled_before_dispatch','blocked_dependency','remote_unknown_settled'))
          AND (json_extract(checkpoint,'$.job_id') IS NOT NULL OR json_extract(checkpoint,'$.result.remote_job_id') IS NOT NULL OR json_extract(result,'$.remote_job_id') IS NOT NULL)
          ORDER BY call_id LIMIT 1024",
    )
    .bind(db::id(id))
    .fetch_all(&mut *read_tx)
    .await?;
    // Unresolved write/edit calls of an ended run have no job; they settle by reading
    // their files back (never re-dispatched), in the session's bound workspace only.
    // An unresolved pull_request (its run paused or ended) settles by re-issuing it once:
    // Buildr returns the open pull request for the same head and base, never a duplicate.
    let stale = crate::settle::stale(&mut read_tx, &crate::settle::Scope::Run(id))
        .await
        .map_err(failed("could not inspect unresolved remote operations"))?;
    read_tx.commit().await?;
    let mut observed = Vec::with_capacity(stale.len());
    // A hibernated workspace needs no read-back (nor wake): its file mutations settle
    // without one. Only job rows below need the workspace verified.
    for item in stale.into_iter().filter(|item| Some(item.workspace_id) == session.workspace_id) {
        let client = state
            .buildr
            .as_ref()
            .ok_or_else(|| ApiError::unavailable("Buildr is required to settle unresolved remote operations"))?;
        let outcome = match crate::settle::observe(&starkbot_buildr::ToolExecutor::new(client.clone()), &item).await {
            Ok(outcome) => outcome,
            // Its checkout can no longer be told, or the re-issued pull request's answer
            // was uncertain too: it stays unresolved (remaining_uncertainty).
            Err(_) if item.checkout.is_none() || item.call.name == "pull_request" => continue,
            Err(e) => {
                return Err(ApiError::new(
                    StatusCode::BAD_GATEWAY,
                    "file_reconciliation_failed",
                    store::redact_text(&format!("could not read back {} of call {}: {e}", item.call.name, item.call.id), &state.config),
                ));
            }
        };
        observed.push((item, outcome));
    }
    let mut evidence = Vec::with_capacity(rows.len());
    // All remote checks happen before the write transaction; its commit rechecks binding/state.
    if !rows.is_empty() {
        let client = state
            .buildr
            .as_ref()
            .ok_or_else(|| ApiError::unavailable("Buildr is required for independent job reconciliation"))?;
        let workspace = session
            .workspace_id
            .ok_or_else(|| ApiError::conflict("known remote jobs have no current session workspace binding"))?;
        client.verify_workspace(workspace).await.map_err(|e| {
            ApiError::new(StatusCode::BAD_GATEWAY, "workspace_verification_failed", store::redact_text(&e.to_string(), &state.config))
        })?;
        for row in rows {
            let call_id: String = row.try_get("call_id")?;
            let checkpoint: Value = row.try_get::<Option<Value>, _>("checkpoint")?.unwrap_or(Value::Null);
            let saved: Option<Value> = row.try_get("result")?;
            if checkpoint["workspace_id"] != json!(workspace) {
                return Err(ApiError::conflict("stored job workspace does not match the session binding"));
            }
            let job = checkpoint["job_id"]
                .as_str()
                .or_else(|| checkpoint["result"]["remote_job_id"].as_str())
                .or_else(|| saved.as_ref().and_then(|v| v["remote_job_id"].as_str()))
                .ok_or_else(|| ApiError::conflict("remote operation has no independently recoverable job ID"))?;
            let job: Uuid = job.parse().map_err(|_| ApiError::conflict("stored remote job ID is not valid"))?;
            let remote = client
                .request("GET", &format!("/api/v1/workspaces/{workspace}/runs/{job}"), None)
                .await
                .map_err(|e| {
                    ApiError::new(StatusCode::BAD_GATEWAY, "remote_reconciliation_failed", store::redact_text(&e.to_string(), &state.config))
                })?;
            if remote["id"] != json!(job) || remote["workspace_id"] != json!(workspace) {
                return Err(ApiError::new(
                    StatusCode::BAD_GATEWAY,
                    "remote_binding_mismatch",
                    "remote job identity/workspace did not match stored evidence",
                ));
            }
            let status = remote["status"].as_str().unwrap_or("");
            let exit = starkbot_buildr::observed_exit_code(&remote);
            let not_started = starkbot_buildr::confirmed_not_started(&remote);
            // A proven exit or a proven no-launch outcome can clear uncertainty.
            if exit.is_none() && !not_started {
                continue;
            }
            let result = ToolResult {
                content: store::sanitize(&remote, &state.config),
                is_error: status != "succeeded" || exit != Some(0),
                remote_job_id: Some(job.to_string()),
                disposition: Some(if not_started { "remote_not_started" } else { "remote_finished" }.into()),
            };
            evidence.push((call_id, workspace, job, result));
        }
    }
    let mut tx = principal.write(&state).await?;
    let current = run_in(&mut tx, bot_id, id).await?;
    if matches!(current.status, RunStatus::Running | RunStatus::Queued) {
        return Err(ApiError::conflict("run resumed while remote evidence was being collected; retry after it pauses"));
    }
    let session_row = sqlx::query("SELECT workspace_id,context FROM sessions WHERE id=$1")
        .bind(db::id(session.id))
        .fetch_one(&mut *tx)
        .await?;
    if session_row.opt_uuid("workspace_id")? != session.workspace_id {
        return Err(ApiError::conflict("session workspace binding changed while reconciling"));
    }
    let context: Option<Value> = session_row.try_get("context")?;
    let mut context: Vec<Message> = serde_json::from_value(context.unwrap_or_else(|| json!([])))?;
    let mut resolved = Vec::with_capacity(evidence.len());
    for (call_id, workspace, job, result) in evidence {
        let value = serde_json::to_value(&result)?;
        let checkpoint = json!({"tool_call_id":call_id,"workspace_id":workspace,"job_id":job,"phase":"completed","result":value,"independently_reconciled":true});
        sqlx::query("UPDATE tool_invocations SET state='completed',result=$3,checkpoint=$4 WHERE run_id=$1 AND call_id=$2")
            .bind(db::id(id))
            .bind(&call_id)
            .bind(&value)
            .bind(&checkpoint)
            .execute(&mut *tx)
            .await?;
        let mut tool = Message::text("tool", serde_json::to_string(&result)?);
        tool.tool_call_id = Some(call_id.clone());
        tool.is_error = result.is_error;
        let mut replaced = false;
        for message in &mut context {
            if message.tool_call_id.as_deref() == Some(call_id.as_str()) {
                message.text = tool.text.clone();
                message.is_error = tool.is_error;
                replaced = true;
            }
        }
        if !replaced && !call_id.contains(":child:") {
            if insert_message(&mut tx, session.id, id, None, &serde_json::to_value(&tool)?).await?.is_some() {
                store::append_event(&mut tx, id, "message", json!({"message":store::sanitize_message(&tool,&state.config)}))
                    .await
                    .map_err(failed("could not persist reconciled tool evidence"))?;
            }
            context.push(tool);
        }
        // Keep the original full-transcript unknown result; append the later independent observation.
        let observation = if result.disposition.as_deref() == Some("remote_not_started") {
            format!(
                "Independent remote reconciliation proved job {job} for call {call_id} never launched. No process exit is claimed; this does not replay the action or restart the run."
            )
        } else {
            format!(
                "Independent remote reconciliation observed job {job} for call {call_id} exit with code {}. The process observation is now terminal; this does not replay the action or restart the run.",
                result.content["exit_code"]
            )
        };
        let mut notice = Message::text("system", observation);
        notice.provider_data = Some(json!({"remote_reconciliation":{"run_id":id,"tool_call_id":call_id,"job_id":job}}));
        insert_message(&mut tx, session.id, id, None, &serde_json::to_value(&notice)?).await?;
        store::append_event(&mut tx, id, "message", json!({"message":store::sanitize_message(&notice,&state.config)}))
            .await
            .map_err(failed("could not persist reconciliation notice"))?;
        context.push(notice);
        store::append_event(&mut tx, id, "remote_reconciled", json!({"tool_call_id":call_id,"job_id":job,"workspace_id":workspace,"result":value}))
            .await
            .map_err(failed("could not persist reconciliation event"))?;
        sqlx::query("UPDATE runs SET remote_job=$2 WHERE id=$1")
            .bind(db::id(id))
            .bind(&checkpoint)
            .execute(&mut *tx)
            .await?;
        resolved.push(call_id);
    }
    if !resolved.is_empty() {
        sqlx::query("UPDATE sessions SET context=$2,updated_at=$3 WHERE id=$1")
            .bind(db::id(session.id))
            .bind(serde_json::to_value(context)?)
            .bind(db::ts(db::now()))
            .execute(&mut *tx)
            .await?;
    }
    // After the context write above: each settlement re-reads and updates the context.
    let mut settled = Vec::with_capacity(observed.len());
    let mut reissued = false;
    for (item, outcome) in &observed {
        let by = json!({"by":"reconcile","user_id":principal.user_id});
        if crate::settle::record(&mut tx, item, outcome, by)
            .await
            .map_err(failed("could not persist settled remote operations"))?
            .is_some()
        {
            settled.push(item.call.id.clone());
            reissued |= item.call.name == "pull_request";
        }
    }
    let remaining = store::has_unresolved(&mut tx, session.id, None, None)
        .await
        .map_err(failed("could not inspect remaining process uncertainty"))?;
    // A run paused on a pull_request now settled continues like after an approval: the
    // call returns its settled result when the run resumes.
    let resumed = reissued && !remaining && resume_paused_run(&mut tx, session.id).await?.is_some();
    let data = json!({"resolved_call_ids":resolved,"settled_call_ids":settled,"remaining_uncertainty":remaining,"automatically_resumed":resumed});
    audit(&mut tx, &principal, "remote_jobs_reconciled", id, &data).await?;
    store::append_event(&mut tx, id, "reconciliation", data)
        .await
        .map_err(failed("could not persist reconciliation summary"))?;
    let run = reload_run(&mut tx, id).await?;
    tx.commit().await?;
    if resumed {
        state.wake.notify_one();
    }
    Ok(Json(run))
}
/// Queue `session_id`'s run paused awaiting input again when it has no pending approval
/// (the session's unresolved operations were just settled, so nothing holds it), like
/// resolving an approval. Returns the queued run. Refused with 403 `budget_exhausted`
/// when there is such a run and the token budget is exhausted.
async fn resume_paused_run(c: &mut SqliteConnection, session_id: Uuid) -> ApiResult<Option<Uuid>> {
    let resumable = "status='awaiting_input' AND NOT cancel_requested AND NOT EXISTS(SELECT 1 FROM approvals a WHERE a.run_id=runs.id AND a.status='pending')";
    let paused: bool = sqlx::query_scalar(&format!("SELECT EXISTS(SELECT 1 FROM runs WHERE session_id=$1 AND {resumable})"))
        .bind(db::id(session_id))
        .fetch_one(&mut *c)
        .await?;
    if paused {
        execution_allowed(c).await?;
    }
    let run = sqlx::query(
        &format!("UPDATE runs SET status='queued',error=NULL WHERE session_id=$1 AND {resumable} RETURNING id"),
    )
    .bind(db::id(session_id))
    .fetch_optional(&mut *c)
    .await?
    .map(|row| row.uuid("id"))
    .transpose()?;
    if let Some(run) = run {
        store::sync_run_status(c, run).await.map_err(failed("could not record the run status"))?;
    }
    Ok(run)
}

/// One unresolved remote operation of a session: a dispatched tool call whose outcome
/// was never confirmed, in a run that is not queued or running (so nothing has it in
/// flight). While any exists the session runs no new tools and holds its leases.
#[derive(serde::Serialize, utoipa::ToSchema)]
pub struct UnresolvedOperation {
    pub run_id: Uuid,
    pub run_status: RunStatus,
    pub tool_call_id: String,
    pub tool: String,
    /// The call's arguments (credentials redacted).
    pub arguments: Value,
    /// Why its outcome is unknown, when recorded (the unknown result or the run's error).
    pub detail: Option<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
}
/// The session's unresolved remote operations, oldest first (at most 100).
#[utoipa::path(get,path="/api/v3/bots/{bot_id}/sessions/{session_id}/unresolved",params(("bot_id"=Uuid,Path),("session_id"=Uuid,Path)),responses((status=200,body=[UnresolvedOperation]),(status=404,body=ErrorBody)),tag="Agent Chat",security(("cookie"=[]),("bearer"=[])))]
pub async fn unresolved(
    State(state): State<AppState>,
    principal: Principal,
    Path(SessionPath { bot_id, session_id: id }): Path<SessionPath>,
) -> ApiResult<Json<Vec<UnresolvedOperation>>> {
    let mut tx = principal.read(&state).await?;
    let session = session_in(&mut tx, bot_id, id).await?;
    let rows = sqlx::query(
        "SELECT run_id,run_status,run_error,call,result,created_at FROM unresolved_invocations
          WHERE session_id=$1 AND run_status NOT IN ('queued','running') ORDER BY created_at,call_id LIMIT 100",
    )
    .bind(db::id(session.id))
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    let mut operations = Vec::with_capacity(rows.len());
    for row in rows {
        let call: ToolCall = serde_json::from_value(row.try_get("call")?)?;
        let call = store::sanitize_call(&call, &state.config);
        let result: Option<Value> = row.try_get("result")?;
        let detail = result
            .as_ref()
            .and_then(|r| r["content"]["error"].as_str().map(str::to_owned))
            .or(row.try_get::<Option<String>, _>("run_error")?)
            .map(|text| store::truncate(&store::redact_text(&text, &state.config), 2000));
        operations.push(UnresolvedOperation {
            run_id: row.uuid("run_id")?,
            run_status: serde_json::from_value(json!(row.try_get::<String, _>("run_status")?))?,
            tool_call_id: call.id,
            tool: call.name,
            arguments: call.arguments,
            detail,
            created_at: row.time("created_at")?,
        });
    }
    Ok(Json(operations))
}

/// What the user attests about an unresolved operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum OperationOutcome {
    /// It did not happen.
    NotApplied,
    /// It happened.
    Applied,
}
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ResolveOperation {
    pub tool_call_id: String,
    pub outcome: OperationOutcome,
}
/// A member with control authority settles one unresolved operation of a paused or
/// ended run from their own knowledge: the call completes with a result saying what the
/// user confirmed (`not_applied`: an error result, nothing re-sent; `applied`: success
/// by attestation), recorded as `operation_resolved` naming them. Its session no longer
/// counts it as unresolved; a paused run of the session resumes once nothing is.
#[utoipa::path(post,path="/api/v3/bots/{bot_id}/runs/{run_id}/resolve",request_body=ResolveOperation,params(("bot_id"=Uuid,Path),("run_id"=Uuid,Path)),responses((status=200,body=Run,description="The run (queued again when it was paused and nothing else is unresolved in its session)"),(status=400,body=ErrorBody),(status=403,body=ErrorBody),(status=404,body=ErrorBody),(status=409,body=ErrorBody)),tag="Agent Chat",security(("cookie"=[]),("bearer"=[])))]
pub async fn resolve_operation(
    State(state): State<AppState>,
    principal: Principal,
    Path(RunPath { bot_id, run_id: id }): Path<RunPath>,
    Json(input): Json<ResolveOperation>,
) -> ApiResult<Json<Run>> {
    principal.control()?;
    if input.tool_call_id.is_empty() || input.tool_call_id.len() > 256 {
        return Err(ApiError::bad("tool_call_id must contain 1..256 bytes"));
    }
    let mut tx = principal.write(&state).await?;
    let run = run_in(&mut tx, bot_id, id).await?;
    if matches!(run.status, RunStatus::Running | RunStatus::Queued) {
        return Err(ApiError::conflict("pause or cancel the run before resolving its operations"));
    }
    let unsettled = || ApiError::conflict("this run has no such unresolved operation (it may already be settled)");
    let call: Value = sqlx::query_scalar("SELECT call FROM unresolved_invocations WHERE run_id=$1 AND call_id=$2")
        .bind(db::id(id))
        .bind(&input.tool_call_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(unsettled)?;
    let call: ToolCall = serde_json::from_value(call)?;
    let user = principal.user_id;
    let (result, outcome) = match input.outcome {
        OperationOutcome::NotApplied => (
            ToolResult {
                content: json!({"error":format!("This {} call's outcome was never confirmed; the user checked and confirmed it did not happen (not applied). Nothing was re-sent: if it is still needed, call it again.", call.name),"outcome":"not_applied","resolved_by_user":user}),
                is_error: true,
                remote_job_id: None,
                disposition: Some("remote_not_started".into()),
            },
            "not_applied",
        ),
        OperationOutcome::Applied => (
            ToolResult {
                content: json!({"message":format!("This {} call's outcome was never confirmed; the user attested that it happened (applied). Its result details were never received: verify its effect before relying on specifics.", call.name),"outcome":"applied","resolved_by_user":user}),
                is_error: false,
                remote_job_id: None,
                disposition: Some("remote_finished".into()),
            },
            "applied",
        ),
    };
    if !store::settle_invocation(&mut tx, id, &call.id, &result, json!({"by":"user","user_id":user,"outcome":outcome}))
        .await
        .map_err(failed("could not persist the resolution"))?
    {
        return Err(unsettled());
    }
    let remaining = store::has_unresolved(&mut tx, run.session_id, None, None)
        .await
        .map_err(failed("could not inspect remaining unresolved operations"))?;
    let resumed = if remaining { None } else { resume_paused_run(&mut tx, run.session_id).await? };
    let event = json!({"tool_call_id":call.id,"tool":call.name,"outcome":outcome,"user_id":user,"remaining_uncertainty":remaining,"resumed_run_id":resumed});
    store::append_event(&mut tx, id, "operation_resolved", event.clone())
        .await
        .map_err(failed("could not persist the resolution"))?;
    audit(&mut tx, &principal, "operation_resolved", id, &event).await?;
    let run = reload_run(&mut tx, id).await?;
    tx.commit().await?;
    if resumed.is_some() {
        state.wake.notify_one();
    }
    Ok(Json(run))
}

// ── todos and plans ──────────────────────────────────────────────────────────

/// Live todo list held in process memory (cleared on restart).
#[derive(serde::Serialize, utoipa::ToSchema)]
pub struct SessionTodo {
    #[schema(value_type = Vec<Object>)]
    pub phases: Vec<TodoPhase>,
    pub revision: u64,
}
#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateTodo {
    #[schema(value_type = Vec<Object>)]
    pub phases: Vec<TodoPhase>,
    pub expected_revision: u64,
}
#[utoipa::path(get,path="/api/v3/bots/{bot_id}/sessions/{session_id}/todo",params(("bot_id"=Uuid,Path),("session_id"=Uuid,Path)),responses((status=200,body=SessionTodo),(status=404,body=ErrorBody)),tag="Agent Chat",security(("cookie"=[]),("bearer"=[])))]
pub async fn todo(
    State(state): State<AppState>,
    principal: Principal,
    Path(SessionPath { bot_id, session_id: id }): Path<SessionPath>,
) -> ApiResult<Json<SessionTodo>> {
    owned_session(&state, &principal, bot_id, id).await?;
    let (revision, phases) = store::todo(&state, id);
    Ok(Json(SessionTodo { phases, revision }))
}
/// Replace the todo list (control authority, no active run, compare-and-set on
/// `expected_revision`); the agent sees the edit as a user reminder.
#[utoipa::path(put,path="/api/v3/bots/{bot_id}/sessions/{session_id}/todo",request_body=UpdateTodo,params(("bot_id"=Uuid,Path),("session_id"=Uuid,Path)),responses((status=200,body=SessionTodo),(status=403,body=ErrorBody),(status=409,body=ErrorBody)),tag="Agent Chat",security(("cookie"=[]),("bearer"=[])))]
pub async fn update_todo(
    State(state): State<AppState>,
    principal: Principal,
    Path(SessionPath { bot_id, session_id: id }): Path<SessionPath>,
    Json(input): Json<UpdateTodo>,
) -> ApiResult<Json<SessionTodo>> {
    principal.control()?;
    let phases = starkbot_agent::todo::normalize_phases(input.phases).map_err(ApiError::bad)?;
    let mut tx = principal.write(&state).await?;
    let session = session_in(&mut tx, bot_id, id).await?;
    // Same rule as policy changes: an edit can never land between a tool call and its result.
    if session_run_active(&mut tx, id).await? {
        return Err(ApiError::conflict("finish or cancel the active run before editing the todo list"));
    }
    if store::todo(&state, id).0 != input.expected_revision {
        return Err(ApiError::conflict("the todo list changed; reload it and apply your edit again"));
    }
    let mut text = String::from("<system-reminder>The user edited the todo list. It is now:\n");
    for phase in &phases {
        text.push_str(&format!("## {}\n", phase.name));
        for task in &phase.tasks {
            let status = serde_json::to_value(task.status)?;
            text.push_str(&format!("- [{}] {}", status.as_str().unwrap_or_default(), task.content));
            if let Some(blocker) = &task.blocker {
                text.push_str(&format!(" (blocked: {blocker})"));
            }
            text.push('\n');
        }
    }
    if phases.is_empty() {
        text.push_str("(empty)\n");
    }
    text.push_str("Follow this list from now on.</system-reminder>");
    let mut message = Message::text("user", store::redact_text(&text, &state.config));
    message.user_id = Some(principal.user_id);
    message.provider_data = Some(json!({"todo":phases}));
    let message = serde_json::to_value(&message)?;
    // The transcript row needs a run; before the first run the edit lives only in provider context.
    let latest_run = sqlx::query("SELECT id FROM runs WHERE session_id=$1 ORDER BY created_at DESC,id DESC LIMIT 1")
        .bind(db::id(id))
        .fetch_optional(&mut *tx)
        .await?
        .map(|row| row.uuid("id"))
        .transpose()?;
    if let Some(run_id) = latest_run {
        insert_message(&mut tx, id, run_id, Some(principal.user_id), &message).await?;
    }
    append_context(&mut tx, id, &message).await?;
    store::session_update(&mut tx, &session, "session.updated")
        .await
        .map_err(failed("could not persist session update"))?;
    // The single writer serializes concurrent edits through this compare-and-set.
    let revision = store::compare_set_todo(&state, id, input.expected_revision, phases.clone())
        .ok_or_else(|| ApiError::conflict("the todo list changed; reload it and apply your edit again"))?;
    tx.commit().await?;
    Ok(Json(SessionTodo { phases, revision }))
}

/// A plan proposed in this session, derived from its `propose_plan` approvals.
#[derive(serde::Serialize, utoipa::ToSchema)]
pub struct SessionPlan {
    pub approval_id: Uuid,
    pub run_id: Uuid,
    pub call_id: String,
    pub title: String,
    pub body: String,
    pub status: String,
    pub note: Option<String>,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub resolved_by: Option<Uuid>,
}
/// Plan reviews of the session, newest first (at most 100).
#[utoipa::path(get,path="/api/v3/bots/{bot_id}/sessions/{session_id}/plans",params(("bot_id"=Uuid,Path),("session_id"=Uuid,Path)),responses((status=200,body=[SessionPlan]),(status=404,body=ErrorBody)),tag="Agent Chat",security(("cookie"=[]),("bearer"=[])))]
pub async fn plans(
    State(state): State<AppState>,
    principal: Principal,
    Path(SessionPath { bot_id, session_id: id }): Path<SessionPath>,
) -> ApiResult<Json<Vec<SessionPlan>>> {
    let mut tx = principal.read(&state).await?;
    session_in(&mut tx, bot_id, id).await?;
    let rows = sqlx::query("SELECT a.* FROM approvals a JOIN runs r ON r.id=a.run_id WHERE r.session_id=$1 AND json_extract(a.tool_call,'$.name')='propose_plan' ORDER BY a.created_at DESC,a.id DESC LIMIT 100")
        .bind(db::id(id))
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    let now = db::now();
    let mut plans = Vec::with_capacity(rows.len());
    for row in rows {
        let call: ToolCall = serde_json::from_value(row.try_get("tool_call")?)?;
        let status: String = row.try_get("status")?;
        let expires_at = row.time("expires_at")?;
        plans.push(SessionPlan {
            approval_id: row.uuid("id")?,
            run_id: row.uuid("run_id")?,
            title: store::redact_text(call.arguments["title"].as_str().unwrap_or_default(), &state.config),
            body: store::redact_text(call.arguments["body"].as_str().unwrap_or_default(), &state.config),
            call_id: call.id,
            status: if status == "pending" && expires_at < now { "expired".into() } else { status },
            note: row.try_get("note")?,
            created_at: row.time("created_at")?,
            resolved_by: row.opt_uuid("resolved_by")?,
        });
    }
    Ok(Json(plans))
}

// ── pending inputs ───────────────────────────────────────────────────────────

fn pending_input(row: &SqliteRow) -> Result<PendingInput, sqlx::Error> {
    Ok(PendingInput {
        id: row.uuid("id")?,
        session_id: row.uuid("session_id")?,
        user_id: row.uuid("user_id")?,
        message: row.try_get("message")?,
        created_at: row.time("created_at")?,
    })
}
/// Inputs queued behind the active run, oldest first (at most 32).
#[utoipa::path(get,path="/api/v3/bots/{bot_id}/sessions/{session_id}/inputs",params(("bot_id"=Uuid,Path),("session_id"=Uuid,Path)),responses((status=200,body=[PendingInput]),(status=404,body=ErrorBody)),tag="Agent Chat",security(("cookie"=[]),("bearer"=[])))]
pub async fn inputs(
    State(state): State<AppState>,
    principal: Principal,
    Path(SessionPath { bot_id, session_id: id }): Path<SessionPath>,
) -> ApiResult<Json<Vec<PendingInput>>> {
    let mut tx = principal.read(&state).await?;
    session_in(&mut tx, bot_id, id).await?;
    let rows = sqlx::query("SELECT * FROM pending_inputs WHERE session_id=$1 AND status='pending' ORDER BY created_at,id LIMIT 32")
        .bind(db::id(id))
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Json(rows.iter().map(pending_input).collect::<Result<_, _>>()?))
}
/// Queue an input that starts the next run once the session is idle (control authority).
#[utoipa::path(post,path="/api/v3/bots/{bot_id}/sessions/{session_id}/inputs",request_body=Input,params(("bot_id"=Uuid,Path),("session_id"=Uuid,Path)),responses((status=202,body=PendingInput),(status=403,body=ErrorBody),(status=409,body=ErrorBody)),tag="Agent Chat",security(("cookie"=[]),("bearer"=[])))]
pub async fn queue_input(
    State(state): State<AppState>,
    principal: Principal,
    Path(SessionPath { bot_id, session_id: id }): Path<SessionPath>,
    Json(input): Json<Input>,
) -> ApiResult<(StatusCode, Json<PendingInput>)> {
    principal.control()?;
    validate_input(&input)?;
    let session = owned_session(&state, &principal, bot_id, id).await?;
    if session.archived {
        return Err(ApiError::conflict("unarchive the session before queuing input"));
    }
    let scoped = crate::integrations::state_for_session(&state, &session).await?;
    let mut tx = principal.write(&state).await?;
    let current = session_in(&mut tx, bot_id, id).await?;
    let (text, invoke_skill) = crate::skills::parse_invocation(&input.message);
    let text = store::redact_text(&text, &scoped.config);
    if let Some(command) = input.command_id {
        if let Some(previous) = sqlx::query("SELECT * FROM pending_inputs WHERE user_id=$1 AND command_id=$2")
            .bind(db::id(principal.user_id))
            .bind(db::id(command))
            .fetch_optional(&mut *tx)
            .await?
        {
            if previous.uuid("session_id")? != id
                || previous.try_get::<String, _>("message")? != text
                || previous.try_get::<Option<String>, _>("invoke_skill")? != invoke_skill
            {
                return Err(ApiError::conflict("command_id was already used for different input"));
            }
            return Ok((StatusCode::ACCEPTED, Json(pending_input(&previous)?)));
        }
        let sent: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM runs WHERE user_id=$1 AND command_id=$2)")
            .bind(db::id(principal.user_id))
            .bind(db::id(command))
            .fetch_one(&mut *tx)
            .await?;
        if sent {
            return Err(ApiError::conflict("command_id already belongs to a submitted turn"));
        }
    }
    if current.archived {
        return Err(ApiError::conflict("unarchive the session before queuing input"));
    }
    if let Some(name) = &invoke_skill {
        crate::skills::validate_invocation(&mut tx, bot_id, id, name).await?;
    }
    execution_allowed(&mut tx).await?;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM pending_inputs WHERE session_id=$1 AND status='pending'")
        .bind(db::id(id))
        .fetch_one(&mut *tx)
        .await?;
    if count >= 32 {
        return Err(ApiError::conflict("pending input queue is full"));
    }
    let row = sqlx::query("INSERT INTO pending_inputs(id,session_id,user_id,user_version,credential_id,credential_kind,command_id,message,invoke_skill,created_at) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10) RETURNING *")
        .bind(db::id(Uuid::new_v4()))
        .bind(db::id(id))
        .bind(db::id(principal.user_id))
        .bind(principal.user_version)
        .bind(db::id(principal.credential_id))
        .bind(&principal.credential_kind)
        .bind(db::opt_id(input.command_id))
        .bind(&text)
        .bind(&invoke_skill)
        .bind(db::ts(db::now()))
        .fetch_one(&mut *tx)
        .await?;
    let pending = pending_input(&row)?;
    crate::outbox::emit(&mut tx, "bot", bot_id, "session.input_queued", json!({"session_id":id,"input_id":pending.id,"user_id":principal.user_id}))
        .await
        .map_err(failed("could not persist queued input"))?;
    crate::outbox::emit(&mut tx, "session", id, "session.input_queued", serde_json::to_value(&pending)?)
        .await
        .map_err(failed("could not persist queued input"))?;
    tx.commit().await?;
    state.wake.notify_one();
    Ok((StatusCode::ACCEPTED, Json(pending)))
}
/// Withdraw a queued input (control authority).
#[utoipa::path(delete,path="/api/v3/bots/{bot_id}/sessions/{session_id}/inputs/{input_id}",params(("bot_id"=Uuid,Path),("session_id"=Uuid,Path),("input_id"=Uuid,Path)),responses((status=204),(status=403,body=ErrorBody),(status=404,body=ErrorBody)),tag="Agent Chat",security(("cookie"=[]),("bearer"=[])))]
pub async fn delete_input(
    State(state): State<AppState>,
    principal: Principal,
    Path(InputPath { bot_id, session_id: id, input_id }): Path<InputPath>,
) -> ApiResult<StatusCode> {
    principal.control()?;
    let mut tx = principal.write(&state).await?;
    session_in(&mut tx, bot_id, id).await?;
    let removed = sqlx::query("UPDATE pending_inputs SET status='withdrawn' WHERE session_id=$1 AND id=$2 AND status='pending' RETURNING user_id")
        .bind(db::id(id))
        .bind(db::id(input_id))
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(ApiError::not_found)?;
    crate::outbox::emit(&mut tx, "bot", bot_id, "session.input_deleted", json!({"session_id":id,"input_id":input_id,"user_id":principal.user_id,"contributor_id":removed.uuid("user_id")?}))
        .await
        .map_err(failed("could not persist input removal"))?;
    crate::outbox::emit(&mut tx, "session", id, "session.input_deleted", json!({"input_id":input_id,"user_id":principal.user_id}))
        .await
        .map_err(failed("could not persist input removal"))?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

// ── read positions ───────────────────────────────────────────────────────────

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MarkSessionRead {
    /// Session stream position (decimal string) read up to.
    pub position: String,
}
fn read_view(session_id: Uuid, position: i64, head: i64) -> SessionReadState {
    SessionReadState {
        session_id,
        position: position.to_string(),
        head: head.to_string(),
        unread: head.saturating_sub(position).to_string(),
    }
}
const READ_STATE: &str = "SELECT s.id,COALESCE(r.position,0) AS read_position,COALESCE(h.position,0) AS head FROM sessions s
  LEFT JOIN session_reads r ON r.session_id=s.id AND r.user_id=$2
  LEFT JOIN realtime_heads h ON h.stream='session' AND h.resource_id=s.id";
/// The caller's read position against each session's stream head, newest session first.
#[utoipa::path(get,path="/api/v3/bots/{bot_id}/sessions/read-state",params(("bot_id"=Uuid,Path),Page),responses((status=200,body=[SessionReadState]),(status=404,body=ErrorBody)),tag="Agent Chat",security(("cookie"=[]),("bearer"=[])))]
pub async fn read_state(
    State(state): State<AppState>,
    principal: Principal,
    Path(BotPath { bot_id }): Path<BotPath>,
    Query(page): Query<Page>,
) -> ApiResult<Json<Vec<SessionReadState>>> {
    let mut tx = principal.read(&state).await?;
    bot_exists(&mut tx, bot_id).await?;
    let rows = sqlx::query(&format!("{READ_STATE} WHERE s.bot_id=$1 AND ($3 IS NULL OR (s.created_at,s.id)<(SELECT created_at,id FROM sessions WHERE bot_id=$1 AND id=$3)) ORDER BY s.created_at DESC,s.id DESC LIMIT $4"))
        .bind(db::id(bot_id))
        .bind(db::id(principal.user_id))
        .bind(db::opt_id(page.uuid()?))
        .bind(page.limit(100))
        .fetch_all(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Json(
        rows.iter()
            .map(|row| Ok(read_view(row.uuid("id")?, row.try_get("read_position")?, row.try_get("head")?)))
            .collect::<Result<_, sqlx::Error>>()?,
    ))
}
#[utoipa::path(get,path="/api/v3/bots/{bot_id}/sessions/{session_id}/read",params(("bot_id"=Uuid,Path),("session_id"=Uuid,Path)),responses((status=200,body=SessionReadState),(status=404,body=ErrorBody)),tag="Agent Chat",security(("cookie"=[]),("bearer"=[])))]
pub async fn read_session(
    State(state): State<AppState>,
    principal: Principal,
    Path(SessionPath { bot_id, session_id: id }): Path<SessionPath>,
) -> ApiResult<Json<SessionReadState>> {
    let mut tx = principal.read(&state).await?;
    let row = sqlx::query(&format!("{READ_STATE} WHERE s.bot_id=$1 AND s.id=$3"))
        .bind(db::id(bot_id))
        .bind(db::id(principal.user_id))
        .bind(db::id(id))
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(ApiError::not_found)?;
    tx.commit().await?;
    Ok(Json(read_view(id, row.try_get("read_position")?, row.try_get("head")?)))
}
/// Advance the caller's read position (never backwards, never past the stream head).
#[utoipa::path(post,path="/api/v3/bots/{bot_id}/sessions/{session_id}/read",params(("bot_id"=Uuid,Path),("session_id"=Uuid,Path)),request_body=MarkSessionRead,responses((status=200,body=SessionReadState),(status=400,body=ErrorBody),(status=404,body=ErrorBody)),tag="Agent Chat",security(("cookie"=[]),("bearer"=[])))]
pub async fn mark_session_read(
    State(state): State<AppState>,
    principal: Principal,
    Path(SessionPath { bot_id, session_id: id }): Path<SessionPath>,
    Json(input): Json<MarkSessionRead>,
) -> ApiResult<Json<SessionReadState>> {
    if input.position.is_empty() || input.position.len() > 19 || !input.position.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ApiError::bad("position must be a nonnegative decimal i64 string"));
    }
    let position: i64 = input.position.parse().map_err(|_| ApiError::bad("position exceeds i64 range"))?;
    let mut tx = principal.write(&state).await?;
    session_in(&mut tx, bot_id, id).await?;
    let head = crate::outbox::head(&mut tx, "session", id).await.map_err(failed("could not read session position"))?;
    if position > head {
        return Err(ApiError::bad("read position cannot exceed the committed session head"));
    }
    let advanced: Option<i64> = sqlx::query_scalar("INSERT INTO session_reads(user_id,session_id,position,updated_at) VALUES($1,$2,$3,$4) ON CONFLICT(user_id,session_id) DO UPDATE SET position=excluded.position,updated_at=excluded.updated_at WHERE session_reads.position<excluded.position RETURNING position")
        .bind(db::id(principal.user_id))
        .bind(db::id(id))
        .bind(position)
        .bind(db::ts(db::now()))
        .fetch_optional(&mut *tx)
        .await?;
    let actual = match advanced {
        Some(actual) => actual,
        None => sqlx::query_scalar("SELECT position FROM session_reads WHERE user_id=$1 AND session_id=$2")
            .bind(db::id(principal.user_id))
            .bind(db::id(id))
            .fetch_one(&mut *tx)
            .await?,
    };
    tx.commit().await?;
    Ok(Json(read_view(id, actual, head)))
}
