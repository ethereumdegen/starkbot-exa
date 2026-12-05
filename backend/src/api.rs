use crate::{
    AppState,
    auth::{ApiError, ApiResult, Principal},
    store,
};
use axum::{
    Json,
    extract::{Path, Query, State},
    http::{HeaderMap, HeaderValue, StatusCode},
    response::{
        IntoResponse, Response, Sse,
        sse::{Event as SseEvent, KeepAlive},
    },
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::Row;
use starkbot_core::*;
use std::{convert::Infallible, time::Duration};
use uuid::Uuid;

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
            .map(|s| {
                s.parse::<i64>()
                    .map_err(|_| ApiError::bad("after must be a nonnegative event/message id"))
            })
            .transpose()
            .map(|n| n.unwrap_or(0).max(0))
    }
}
fn validate_inference(provider: Option<&str>, model: Option<&str>) -> ApiResult<()> {
    match (provider, model) {
        (None, None) => Ok(()),
        (Some("openai" | "anthropic"), Some(model))
            if !model.is_empty()
                && model.len() <= 128
                && model.chars().all(|c| {
                    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '/')
                }) =>
        {
            Ok(())
        }
        _ => Err(ApiError::bad(
            "provider and model must be supplied together; provider must be openai or anthropic and model a 1..128 character model identifier",
        )),
    }
}
fn validate_session_model(model: Option<&str>, config: &crate::config::Config) -> ApiResult<()> {
    let binding = serde_json::to_string(&json!({"model":model}))?;
    if store::redact_text(&binding, config) != binding {
        return Err(ApiError::bad(
            "protected credential data cannot be used in a session binding",
        ));
    }
    Ok(())
}
#[derive(Default, Deserialize, utoipa::IntoParams)]
pub struct MessagePage {
    pub limit: Option<i64>,
    pub after: Option<String>,
    pub before: Option<i64>,
    pub tail: Option<bool>,
}
fn validate_input(input: &Input) -> ApiResult<()> {
    if input.message.trim().is_empty() || input.message.len() > 32_768 {
        Err(ApiError::bad("message must contain 1..32768 bytes"))
    } else {
        Ok(())
    }
}
#[derive(Deserialize)]
pub struct ProjectResource {
    pub id: Uuid,
}
pub async fn owned_session(
    state: &AppState,
    principal: &Principal,
    id: Uuid,
) -> ApiResult<Session> {
    let mut tx = principal.transaction(state).await?;
    let row = sqlx::query("SELECT * FROM sessions WHERE id=$1 AND project_id=$2")
        .bind(id)
        .bind(principal.project_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(ApiError::not_found)?;
    Ok(store::session(&row)?)
}
pub async fn owned_run(state: &AppState, principal: &Principal, id: Uuid) -> ApiResult<Run> {
    let mut tx = principal.transaction(state).await?;
    let row = sqlx::query("SELECT * FROM runs WHERE id=$1 AND project_id=$2")
        .bind(id)
        .bind(principal.project_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(ApiError::not_found)?;
    Ok(store::run(&row)?)
}

#[utoipa::path(post,path="/api/v2/projects/{project_id}/sessions",request_body=CreateSession,params(("project_id"=Uuid,Path)),responses((status=201,body=Session),(status=503,body=ErrorBody)),security(("bearer"=[])))]
pub async fn create_session(
    State(state): State<AppState>,
    principal: Principal,
    Json(mut input): Json<CreateSession>,
) -> ApiResult<(StatusCode, Json<Session>)> {
    let principal = principal.refresh(&state).await?;
    principal.control()?;
    validate_inference(input.provider.as_deref(), input.model.as_deref())?;
    if input.provider.is_none() && input.model.is_none() {
        input.provider = Some(crate::model_catalog::DEFAULT_PROVIDER.into());
        input.model = Some(crate::model_catalog::DEFAULT_MODEL.into());
    }
    let id = Uuid::new_v4();
    let title = input.title.unwrap_or_else(|| "Untitled session".into());
    if title.trim().is_empty() || title.len() > 160 {
        return Err(ApiError::bad("title must contain 1..160 bytes"));
    }
    let mut session = Session {
        id,
        user_id: Some(principal.user_id),
        title,
        project_id: principal.project_id,
        task_id: input.task_id,
        archived: false,
        run_status: None,
        updated_at: chrono::Utc::now(),
        provider: input.provider,
        model: input.model,
        workspace_id: None,
        policy: input.policy,
        created_at: chrono::Utc::now(),
        mode: starkbot_core::SessionMode::Default,
        auto_approve: false,
    };
    session.title = store::redact_text(&session.title, &state.config);
    validate_session_model(session.model.as_deref(), &state.config)?;
    let mut tx = principal.transaction(&state).await?;
    let task_board = if let Some(note) = session.task_id {
        let board: Uuid =
            sqlx::query_scalar("SELECT n.board_id FROM notes n JOIN boards b ON b.project_id=n.project_id AND b.id=n.board_id WHERE n.project_id=$1 AND n.id=$2")
                .bind(principal.project_id)
                .bind(note)
                .fetch_optional(&mut *tx)
                .await?
                .ok_or_else(ApiError::not_found)?;
        crate::collaboration::lock_resource(&mut tx, principal.project_id, "board", board, true)
            .await?;
        sqlx::query("SELECT id FROM notes WHERE project_id=$1 AND id=$2 AND board_id=$3")
            .bind(principal.project_id)
            .bind(note)
            .bind(board)
            .fetch_one(&mut *tx)
            .await?;
        Some(board)
    } else {
        None
    };
    let row=sqlx::query("INSERT INTO sessions(id,project_id,user_id,title,task_id,provider,model,policy,context) VALUES($1,$2,$3,$4,$5,$6,$7,$8,'[]') RETURNING *")
        .bind(id).bind(principal.project_id).bind(principal.user_id).bind(&session.title).bind(session.task_id)
        .bind(&session.provider).bind(&session.model)
        .bind(serde_json::to_value(&session.policy)?).fetch_one(&mut *tx).await?;
    if let Some(note) = session.task_id {
        sqlx::query("INSERT INTO note_session_links(project_id,note_id,session_id,created_by) VALUES($1,$2,$3,$4)")
            .bind(principal.project_id).bind(note).bind(id).bind(principal.user_id).execute(&mut *tx).await?;
        crate::realtime::emit(
            &mut tx,
            principal.project_id,
            "board",
            task_board.ok_or_else(ApiError::not_found)?,
            "board.link_created",
            json!({"note_id":note,"session_id":id,"user_id":principal.user_id}),
        )
        .await
        .map_err(|_| ApiError::unavailable("could not publish task link"))?;
    }
    let saved = store::session(&row)?;
    store::session_update(&mut tx, &saved, "session.created")
        .await
        .map_err(|_| ApiError::unavailable("could not publish session"))?;
    tx.commit().await?;
    Ok((StatusCode::CREATED, Json(saved)))
}
#[utoipa::path(get,path="/api/v2/projects/{project_id}/sessions",params(("project_id"=Uuid,Path),Page),responses((status=200,body=[Session])),security(("bearer"=[])))]
pub async fn sessions(
    State(state): State<AppState>,
    principal: Principal,
    Query(page): Query<Page>,
) -> ApiResult<Json<Vec<Session>>> {
    let mut tx = principal.transaction(&state).await?;
    let rows=sqlx::query("SELECT * FROM sessions WHERE project_id=$1 AND ($2::uuid IS NULL OR (created_at,id)<(SELECT created_at,id FROM sessions WHERE id=$2 AND project_id=$1)) ORDER BY created_at DESC,id DESC LIMIT $3").bind(principal.project_id).bind(page.uuid()?).bind(page.limit(100)).fetch_all(&mut *tx).await?;
    Ok(Json(
        rows.iter().map(store::session).collect::<Result<_, _>>()?,
    ))
}
#[utoipa::path(get,path="/api/v2/projects/{project_id}/sessions/{id}",params(("project_id"=Uuid,Path),("id"=Uuid,Path)),responses((status=200,body=Session)),security(("bearer"=[])))]
pub async fn session(
    State(state): State<AppState>,
    principal: Principal,
    Path(ProjectResource { id, .. }): Path<ProjectResource>,
) -> ApiResult<Json<Session>> {
    Ok(Json(owned_session(&state, &principal, id).await?))
}
#[utoipa::path(get,path="/api/v2/projects/{project_id}/sessions/{id}/runs",params(("project_id"=Uuid,Path),("id"=Uuid,Path),Page),responses((status=200,body=[Run])),security(("bearer"=[])))]
pub async fn session_runs(
    State(state): State<AppState>,
    principal: Principal,
    Path(ProjectResource { id, .. }): Path<ProjectResource>,
    Query(page): Query<Page>,
) -> ApiResult<Json<Vec<Run>>> {
    owned_session(&state, &principal, id).await?;
    let mut tx = principal.transaction(&state).await?;
    let rows=sqlx::query("SELECT * FROM runs WHERE session_id=$1 AND project_id=$2 AND ($3::uuid IS NULL OR (created_at,id)<(SELECT created_at,id FROM runs WHERE id=$3 AND session_id=$1 AND project_id=$2)) ORDER BY created_at DESC,id DESC LIMIT $4").bind(id).bind(principal.project_id).bind(page.uuid()?).bind(page.limit(100)).fetch_all(&mut *tx).await?;
    Ok(Json(rows.iter().map(store::run).collect::<Result<_, _>>()?))
}
#[utoipa::path(get,path="/api/v2/projects/{project_id}/sessions/{id}/messages",params(("project_id"=Uuid,Path),("id"=Uuid,Path),MessagePage),responses((status=200,body=[Message])),security(("bearer"=[])))]
pub async fn messages(
    State(state): State<AppState>,
    principal: Principal,
    Path(ProjectResource { id, .. }): Path<ProjectResource>,
    Query(query): Query<MessagePage>,
) -> ApiResult<Response> {
    owned_session(&state, &principal, id).await?;
    if query.before.is_some_and(|n| n < 0)
        || (query.after.is_some() && (query.before.is_some() || query.tail == Some(true)))
    {
        return Err(ApiError::bad(
            "before must be nonnegative; after cannot be combined with before or tail",
        ));
    }
    let before = query.before;
    let tail = query.tail.unwrap_or(false) || before.is_some();
    let page = Page {
        limit: query.limit,
        after: query.after,
    };
    let mut tx = principal.transaction(&state).await?;
    let rows = if tail {
        sqlx::query("SELECT id,message,user_id FROM (SELECT id,message,user_id FROM messages WHERE session_id=$1 AND ($2::bigint IS NULL OR id<$2) ORDER BY id DESC LIMIT $3) m ORDER BY id")
        .bind(id).bind(before).bind(page.limit(100)).fetch_all(&mut *tx).await?
    } else {
        sqlx::query("SELECT id,message,user_id FROM messages WHERE session_id=$1 AND id>$2 ORDER BY id LIMIT $3")
        .bind(id).bind(page.cursor()?).bind(page.limit(100)).fetch_all(&mut *tx).await?
    };
    let mut headers = HeaderMap::new();
    if let Some(first) = rows.first() {
        headers.insert(
            "x-prev-cursor",
            HeaderValue::from_str(&first.try_get::<i64, _>("id")?.to_string())
                .map_err(|_| ApiError::bad("invalid cursor"))?,
        );
    }
    if let Some(last) = rows.last() {
        let cursor = last.try_get::<i64, _>("id")?.to_string();
        headers.insert(
            "x-next-cursor",
            HeaderValue::from_str(&cursor).map_err(|_| ApiError::bad("invalid cursor"))?,
        );
    }
    let messages: Vec<Value> = rows
        .iter()
        .map(|row| -> ApiResult<Value> {
            let message: Message = serde_json::from_value(row.try_get("message")?)?;
            let invoke_skill = message.provider_data.as_ref().and_then(|data| data["invoke_skill"].as_str()).map(str::to_owned);
            let mut safe = store::sanitize_message(&message, &state.config);
            safe.user_id = row.try_get("user_id")?;
            let mut value = serde_json::to_value(safe)?;
            if let Some(name) = invoke_skill {
                value["invoke_skill"] = Value::String(name);
            }
            Ok(value)
        })
        .collect::<Result<_, _>>()?;
    Ok((headers, Json(messages)).into_response())
}
#[utoipa::path(post,path="/api/v2/projects/{project_id}/sessions/{id}/messages",params(("project_id"=Uuid,Path),("id"=Uuid,Path)),request_body=Input,responses((status=202,body=Accepted),(status=409,body=ErrorBody)),security(("bearer"=[])))]
pub async fn send(
    State(state): State<AppState>,
    principal: Principal,
    Path(ProjectResource { id, .. }): Path<ProjectResource>,
    Json(input): Json<Input>,
) -> ApiResult<(StatusCode, Json<Accepted>)> {
    principal.control()?;
    validate_input(&input)?;
    if state.shutdown.is_cancelled() {
        return Err(ApiError::unavailable("server is draining"));
    }
    let session = owned_session(&state, &principal, id).await?;
    if session.provider.is_none() || session.model.is_none() {
        return Err(ApiError::bad(
            "select a provider and model in this session before sending",
        ));
    }
    let state = crate::integrations::state_for_session(&state, &session).await?;
    let mut tx = principal.transaction(&state).await?;
    store::command_lock(
        &mut tx,
        principal.project_id,
        principal.user_id,
        input.command_id,
    )
    .await
    .map_err(|_| ApiError::unavailable("could not serialize input command"))?;
    let binding = sqlx::query(
        "SELECT archived,provider,model FROM sessions WHERE id=$1 AND project_id=$2 FOR UPDATE",
    )
    .bind(id)
    .bind(principal.project_id)
    .fetch_one(&mut *tx)
    .await?;
    if binding.try_get::<Option<String>, _>("provider")? != session.provider
        || binding.try_get::<Option<String>, _>("model")? != session.model
    {
        return Err(ApiError::conflict(
            "session provider/model changed before admission; send again with the current selection",
        ));
    }
    let archived: bool = binding.try_get("archived")?;
    let input_digest = store::digest(&json!({"session_id":id,"message":input.message}))
        .map_err(|_| ApiError::bad("invalid input"))?;
    if let Some(command) = input.command_id {
        if let Some(previous)=sqlx::query("SELECT id,session_id,input_digest FROM runs WHERE project_id=$1 AND user_id=$2 AND command_id=$3")
        .bind(principal.project_id).bind(principal.user_id).bind(command).fetch_optional(&mut *tx).await? {
        if previous.try_get::<Uuid,_>("session_id")?!=id || previous.try_get::<Option<String>,_>("input_digest")?.as_deref()!=Some(input_digest.as_str()) {
            return Err(ApiError::conflict("command_id was already used for different input"));
        }
        return Ok((StatusCode::ACCEPTED,Json(Accepted{session_id:id,run_id:previous.try_get("id")?})));
    }
        let queued:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pending_inputs WHERE project_id=$1 AND user_id=$2 AND command_id=$3)")
        .bind(principal.project_id).bind(principal.user_id).bind(command).fetch_one(&mut *tx).await?;
        if queued {
            return Err(ApiError::conflict(
                "command_id already belongs to a queued input",
            ));
        }
    }
    if archived {
        return Err(ApiError::conflict("archived sessions cannot start runs"));
    }
    crate::integrations::execution_allowed(&mut tx, principal.project_id).await?;
    let active:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM runs WHERE session_id=$1 AND status IN ('queued','running','awaiting_input'))").bind(id).fetch_one(&mut *tx).await?;
    if active {
        return Err(ApiError::conflict(
            "session already has an active run; steer, resolve its approval, or cancel it",
        ));
    }
    store::repair_terminal_tools(&mut tx, id)
        .await
        .map_err(|_| {
            ApiError::unavailable("could not reconcile interrupted terminal tool calls")
        })?;
    if store::has_unresolved(&mut *tx, id, None, None)
        .await
        .map_err(|_| ApiError::unavailable("could not inspect unresolved remote processes"))?
    {
        tx.commit().await?;
        return Err(ApiError::conflict(
            "session contains an unresolved remote process/mutation; reconcile known jobs before sending new input",
        ));
    }
    let (text, invoke_skill) = crate::skills::parse_invocation(&input.message);
    if let Some(name) = &invoke_skill {
        crate::skills::validate_invocation(&mut tx, principal.project_id, id, name).await?;
    }
    let run_id = store::insert_run(&mut tx, &session, &principal, input.command_id)
        .await
        .map_err(|_| ApiError::unavailable("project execution connections unavailable"))?;
    sqlx::query("UPDATE runs SET input_digest=$2 WHERE id=$1")
        .bind(run_id)
        .bind(input_digest)
        .execute(&mut *tx)
        .await?;
    let mut user_message = Message::text("user", store::redact_text(&text, &state.config));
    user_message.user_id = Some(principal.user_id);
    user_message.provider_data = invoke_skill.map(|name| json!({"invoke_skill":name}));
    let message = serde_json::to_value(user_message)?;
    sqlx::query("INSERT INTO messages(session_id,run_id,user_id,message) VALUES($1,$2,$3,$4)")
        .bind(id)
        .bind(run_id)
        .bind(principal.user_id)
        .bind(&message)
        .execute(&mut *tx)
        .await?;
    store::append_event(&mut tx, run_id, "message", json!({"message":message}))
        .await
        .map_err(|_| ApiError::unavailable("could not persist accepted message"))?;
    store::append_event(
        &mut tx,
        run_id,
        "run_queued",
        json!({"user_id":principal.user_id}),
    )
    .await
    .map_err(|_| ApiError::unavailable("could not persist queued run"))?;
    tx.commit().await?;
    state.wake.notify_one();
    Ok((
        StatusCode::ACCEPTED,
        Json(Accepted {
            session_id: id,
            run_id,
        }),
    ))
}
#[utoipa::path(get,path="/api/v2/projects/{project_id}/runs/{id}",params(("project_id"=Uuid,Path),("id"=Uuid,Path)),responses((status=200,body=Run)),security(("bearer"=[])))]
pub async fn run(
    State(state): State<AppState>,
    principal: Principal,
    Path(ProjectResource { id, .. }): Path<ProjectResource>,
) -> ApiResult<Json<Run>> {
    Ok(Json(owned_run(&state, &principal, id).await?))
}
#[utoipa::path(get,path="/api/v2/projects/{project_id}/runs/{id}/trace",params(("project_id"=Uuid,Path),("id"=Uuid,Path),Page),responses((status=200,body=[Event])),security(("bearer"=[])))]
pub async fn trace(
    State(state): State<AppState>,
    principal: Principal,
    Path(ProjectResource { id, .. }): Path<ProjectResource>,
    Query(page): Query<Page>,
) -> ApiResult<Json<Vec<Event>>> {
    owned_run(&state, &principal, id).await?;
    Ok(Json(
        store::events(
            state.pool()?,
            principal.project_id,
            id,
            page.cursor()?,
            page.limit(1000),
        )
        .await?,
    ))
}
#[utoipa::path(get,path="/api/v2/projects/{project_id}/runs/{id}/events",params(("project_id"=Uuid,Path),("id"=Uuid,Path),Page),responses((status=200,description="Persistent SSE. data is Event JSON; id is the event cursor. Stops after terminal/awaiting_input replay.")),security(("bearer"=[])))]
pub async fn events(
    State(state): State<AppState>,
    principal: Principal,
    Path(ProjectResource { id, .. }): Path<ProjectResource>,
    Query(page): Query<Page>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    owned_run(&state, &principal, id).await?;
    let mut after = page.cursor()?;
    if page.after.is_none() {
        if let Some(last) = headers.get("last-event-id") {
            after = last
                .to_str()
                .ok()
                .and_then(|s| s.parse::<i64>().ok())
                .filter(|i| *i >= 0)
                .ok_or_else(|| ApiError::bad("invalid Last-Event-ID"))?;
        }
    }
    let pool = state.pool()?.clone();
    let stream = async_stream::stream! {
        loop {
            if principal.refresh(&state).await.is_err() {break;}
            let batch=match store::events(&pool,principal.project_id,id,after,100).await {Ok(batch)=>batch,Err(_)=>break};
            let empty=batch.is_empty();
            for event in batch {after=event.id;if let Ok(data)=serde_json::to_string(&event) {yield Ok::<_,Infallible>(SseEvent::default().id(event.id.to_string()).event(event.kind).data(data));}}
            if empty {
                let Ok(mut tx)=principal.transaction(&state).await else {break;};
                let status=sqlx::query("SELECT status,EXISTS(SELECT 1 FROM events WHERE run_id=$1 AND id>$3) AS remaining FROM runs WHERE id=$1 AND project_id=$2").bind(id).bind(principal.project_id).bind(after).fetch_optional(&mut *tx).await;
                let Ok(Some(status))=status else {break;};
                if status.try_get::<bool,_>("remaining").unwrap_or(false) {continue;}
                if !matches!(status.try_get::<String,_>("status"),Ok(s) if s=="queued"||s=="running") {break;}
                tokio::select! {_=state.shutdown.cancelled()=>break,_=tokio::time::sleep(Duration::from_millis(350))=>{}}
            }
        }
    };
    Ok(Sse::new(stream)
        .keep_alive(KeepAlive::new().interval(Duration::from_secs(10)))
        .into_response())
}
#[utoipa::path(post,path="/api/v2/projects/{project_id}/runs/{id}/steer",params(("project_id"=Uuid,Path),("id"=Uuid,Path)),request_body=Input,responses((status=202,body=Run)),security(("bearer"=[])))]
pub async fn steer(
    State(state): State<AppState>,
    principal: Principal,
    Path(ProjectResource { id, .. }): Path<ProjectResource>,
    Json(input): Json<Input>,
) -> ApiResult<(StatusCode, Json<Run>)> {
    principal.control()?;
    validate_input(&input)?;
    let existing = owned_run(&state, &principal, id).await?;
    let session = owned_session(&state, &principal, existing.session_id).await?;
    let state = crate::integrations::state_for_run(&state, &session, id).await?;
    let mut tx = principal.transaction(&state).await?;
    store::command_lock(
        &mut tx,
        principal.project_id,
        principal.user_id,
        input.command_id,
    )
    .await
    .map_err(|_| ApiError::unavailable("could not serialize steering command"))?;
    let row = sqlx::query("SELECT * FROM runs WHERE id=$1 AND project_id=$2 FOR UPDATE")
        .bind(id)
        .bind(&principal.project_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(ApiError::not_found)?;
    let mut run = store::run(&row)?;
    let (text, invoke_skill) = crate::skills::parse_invocation(&input.message);
    if let Some(command) = input.command_id {
        if let Some(previous) = sqlx::query(
            "SELECT run_id,message,invoke_skill FROM steering WHERE project_id=$1 AND user_id=$2 AND command_id=$3",
        )
        .bind(principal.project_id)
        .bind(principal.user_id)
        .bind(command)
        .fetch_optional(&mut *tx)
        .await?
        {
            if previous.try_get::<Uuid, _>("run_id")? != id
                || previous.try_get::<String, _>("message")?
                    != store::redact_text(&text, &state.config)
                || previous.try_get::<Option<String>, _>("invoke_skill")? != invoke_skill
            {
                return Err(ApiError::conflict(
                    "command_id was already used for different steering",
                ));
            }
            return Ok((StatusCode::ACCEPTED, Json(run)));
        }
    }
    if let Some(name) = &invoke_skill {
        crate::skills::validate_invocation(&mut tx, principal.project_id, existing.session_id, name).await?;
    }
    if run.status.terminal() {
        return Err(ApiError::conflict("run is already complete"));
    }
    if run.status == RunStatus::AwaitingInput {
        let approvals: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM approvals WHERE run_id=$1 AND status='pending')",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        let uncertain:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM tool_invocations WHERE run_id=$1 AND state='indeterminate')").bind(id).fetch_one(&mut *tx).await?;
        if approvals {
            return Err(ApiError::conflict(
                "resolve this run's exact-action approval before resuming",
            ));
        }
        if uncertain {
            return Err(ApiError::conflict(
                "indeterminate mutation must be reconciled externally; cancel this run to prevent replay",
            ));
        }
        sqlx::query("UPDATE runs SET status='queued',error=NULL WHERE id=$1")
            .bind(id)
            .execute(&mut *tx)
            .await?;
        run.status = RunStatus::Queued;
        run.error = None;
    }
    let count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM steering WHERE run_id=$1 AND NOT consumed")
            .bind(id)
            .fetch_one(&mut *tx)
            .await?;
    if count >= 32 {
        return Err(ApiError::conflict("pending steering queue is full"));
    }
    sqlx::query("INSERT INTO steering(run_id,user_id,membership_id,membership_version,credential_id,credential_kind,command_id,message,invoke_skill) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9) ON CONFLICT DO NOTHING")
    .bind(id).bind(principal.user_id).bind(principal.membership_id).bind(principal.membership_version).bind(principal.credential_id)
    .bind(&principal.credential_kind).bind(input.command_id).bind(store::redact_text(&text,&state.config)).bind(&invoke_skill).execute(&mut *tx).await?;
    store::append_event(
        &mut tx,
        id,
        "steering_queued",
        json!({"user_id":principal.user_id}),
    )
    .await
    .map_err(|_| ApiError::unavailable("could not persist steering"))?;
    tx.commit().await?;
    state.wake.notify_one();
    Ok((StatusCode::ACCEPTED, Json(run)))
}
#[utoipa::path(post,path="/api/v2/projects/{project_id}/runs/{id}/cancel",params(("project_id"=Uuid,Path),("id"=Uuid,Path)),responses((status=200,body=Run)),security(("bearer"=[])))]
pub async fn cancel(
    State(state): State<AppState>,
    principal: Principal,
    Path(ProjectResource { id, .. }): Path<ProjectResource>,
) -> ApiResult<Json<Run>> {
    principal.control()?;
    let mut tx = principal.transaction(&state).await?;
    let row = sqlx::query("SELECT * FROM runs WHERE id=$1 AND project_id=$2 FOR UPDATE")
        .bind(id)
        .bind(&principal.project_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(ApiError::not_found)?;
    let current = store::run(&row)?;
    if !current.status.terminal() {
        sqlx::query("UPDATE runs SET cancel_requested=true,cancelled_by=$2,status=CASE WHEN status IN ('queued','awaiting_input') THEN 'cancelled' ELSE status END WHERE id=$1").bind(id).bind(principal.user_id).execute(&mut *tx).await?;
        store::append_event(&mut tx,id,"cancel_requested",json!({"user_id":principal.user_id,"message":"Provider/new tool execution will stop; existing remote jobs may still be running","remote_job":current.remote_job})).await.map_err(|_|ApiError::unavailable("could not persist cancellation"))?;
        if current.status != RunStatus::Running {
            store::repair_terminal_tools(&mut tx, current.session_id)
                .await
                .map_err(|_| ApiError::unavailable("could not persist interrupted tool results"))?;
            store::append_event(&mut tx, id, "run_end", json!({"status":"cancelled"}))
                .await
                .map_err(|_| ApiError::unavailable("could not persist cancellation"))?;
        }
    }
    let row = sqlx::query("SELECT * FROM runs WHERE id=$1")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Json(store::run(&row)?))
}
#[utoipa::path(get,path="/api/v2/projects/{project_id}/runs/{id}/approvals",params(("project_id"=Uuid,Path),("id"=Uuid,Path),Page),responses((status=200,body=[Approval])),security(("bearer"=[])))]
pub async fn approvals(
    State(state): State<AppState>,
    principal: Principal,
    Path(ProjectResource { id, .. }): Path<ProjectResource>,
    Query(page): Query<Page>,
) -> ApiResult<Json<Vec<Approval>>> {
    owned_run(&state, &principal, id).await?;
    let mut tx = principal.transaction(&state).await?;
    let rows=sqlx::query("SELECT * FROM approvals WHERE run_id=$1 AND ($2::uuid IS NULL OR (created_at,id)>(SELECT created_at,id FROM approvals WHERE id=$2 AND run_id=$1)) ORDER BY created_at,id LIMIT $3").bind(id).bind(page.uuid()?).bind(page.limit(100)).fetch_all(&mut *tx).await?;
    let mut result = Vec::with_capacity(rows.len());
    for row in rows {
        let expires_at = row.try_get("expires_at")?;
        let status: String = row.try_get("status")?;
        let call: ToolCall = serde_json::from_value(row.try_get("tool_call")?)?;
        // Approval is an executable contract, not a lossy trace preview. Keep all
        // bounded arguments, with credentials redacted but no content truncation.
        let encoded = serde_json::to_string(&call)
            .map_err(|_| ApiError::unavailable("invalid stored approval"))?;
        let safe_call = serde_json::from_str(&store::redact_text(&encoded, &state.config))
            .map_err(|_| ApiError::unavailable("invalid stored approval"))?;
        result.push(Approval {
            id: row.try_get("id")?,
            run_id: id,
            resolved_by: row.try_get("resolved_by")?,
            tool_call: safe_call,
            binding: store::sanitize(&row.try_get::<Value,_>("binding")?, &state.config),
            status: if status == "pending" && expires_at < chrono::Utc::now() {
                "expired".into()
            } else {
                status
            },
            expires_at,
        });
    }
    Ok(Json(result))
}
#[utoipa::path(post,path="/api/v2/projects/{project_id}/approvals/{id}/resolve",params(("project_id"=Uuid,Path),("id"=Uuid,Path)),request_body=ResolveApproval,responses((status=200,body=Run),(status=409,body=ErrorBody)),security(("bearer"=[])))]
pub async fn resolve(
    State(state): State<AppState>,
    principal: Principal,
    Path(ProjectResource { id, .. }): Path<ProjectResource>,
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
    let mut tx = principal.transaction(&state).await?;
    // Lock run first, matching cancel/steer. No database transaction is ever held over network I/O.
    let run_id:Uuid=sqlx::query_scalar("SELECT a.run_id FROM approvals a JOIN runs r ON r.id=a.run_id WHERE a.id=$1 AND r.project_id=$2").bind(id).bind(&principal.project_id).fetch_optional(&mut *tx).await?.ok_or_else(ApiError::not_found)?;
    let row = sqlx::query("SELECT * FROM runs WHERE id=$1 AND project_id=$2 FOR UPDATE")
        .bind(run_id)
        .bind(&principal.project_id)
        .fetch_one(&mut *tx)
        .await?;
    let run = store::run(&row)?;
    if run.status != RunStatus::AwaitingInput {
        return Err(ApiError::conflict("run must be paused awaiting input"));
    }
    let approval = sqlx::query("SELECT * FROM approvals WHERE id=$1 FOR UPDATE")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    if approval.try_get::<String, _>("status")? != "pending" {
        return Err(ApiError::conflict("approval has already been resolved"));
    }
    let session_row =
        sqlx::query("SELECT * FROM sessions WHERE id=$1 AND project_id=$2 FOR UPDATE")
            .bind(run.session_id)
            .bind(&principal.project_id)
            .fetch_one(&mut *tx)
            .await?;
    let session = store::session(&session_row)?;
    let call: ToolCall = serde_json::from_value(approval.try_get("tool_call")?)?;
    let context = store::tool_context(&mut tx, session.id, run_id)
        .await
        .map_err(|_| ApiError::unavailable("could not inspect approval authority"))?;
    let binding = store::approval_binding(&mut tx, run_id, &context, &call)
        .await
        .map_err(|_| ApiError::unavailable("could not inspect approval authority"))?;
    let digest = store::digest(&json!({"call":call,"binding":binding}))
        .map_err(|_| ApiError::bad("invalid approval digest"))?;
    if digest != approval.try_get::<String, _>("digest")? {
        return Err(ApiError::conflict(
            "approval no longer matches exact workspace/repository/action",
        ));
    }
    let expires: chrono::DateTime<chrono::Utc> = approval.try_get("expires_at")?;
    let expired = expires <= chrono::Utc::now();
    let approved = input.approved && !expired;
    if approved
        && !store::run_authorized(&mut tx, run_id)
            .await
            .map_err(|_| ApiError::unavailable("could not inspect initiating authority"))?
    {
        return Err(ApiError::conflict(
            "initiating actor or integration authority was revoked; cancel this run",
        ));
    }
    let status = if expired {
        "expired"
    } else if approved {
        "approved"
    } else {
        "denied"
    };
    sqlx::query("UPDATE approvals SET status=$2,resolved_by=$3,approver_membership_id=$4,approver_membership_version=$5,approver_credential_id=$6,approver_credential_kind=$7,note=$8 WHERE id=$1")
    .bind(id).bind(status).bind(principal.user_id).bind(principal.membership_id).bind(principal.membership_version)
    .bind(principal.credential_id).bind(&principal.credential_kind).bind(&note).execute(&mut *tx).await?;
    if approved && call.name == "propose_plan" {
        // Leaving plan mode commits with the approval; the resumed run recomputes its tools.
        let title = crate::runtime::plan_arguments(&call)
            .ok()
            .filter(|_| session.title == "Untitled session")
            .map(|(title, _)| store::redact_text(&title, &state.config));
        let row = sqlx::query("UPDATE sessions SET mode='default',title=COALESCE($2,title) WHERE id=$1 RETURNING *")
            .bind(session.id).bind(title).fetch_one(&mut *tx).await?;
        store::session_update(&mut tx, &store::session(&row)?, "session.updated")
            .await
            .map_err(|_| ApiError::unavailable("could not persist session update"))?;
    }
    // An adoption approval belongs to no model tool call: the resumed run completes the
    // waiting original call with the outcome instead of a transcript entry here.
    if !approved && call.name != crate::runtime::ADOPTION_TOOL {
        let result = ToolResult::error(crate::runtime::denial_message(
            &call.name,
            !expired,
            note.as_deref(),
        ));
        let value = serde_json::to_value(&result)?;
        sqlx::query("UPDATE tool_invocations SET state='completed',result=$3 WHERE run_id=$1 AND call_id=$2").bind(run_id).bind(&call.id).bind(&value).execute(&mut *tx).await?;
        let mut message = Message::text("tool", serde_json::to_string(&result)?);
        message.tool_call_id = Some(call.id.clone());
        message.is_error = true;
        let message = serde_json::to_value(&message)?;
        sqlx::query("INSERT INTO messages(session_id,run_id,message) VALUES($1,$2,$3) ON CONFLICT DO NOTHING").bind(session.id).bind(run_id).bind(&message).execute(&mut *tx).await?;
        sqlx::query(
            "UPDATE sessions SET context=COALESCE(context,'[]'::jsonb)||$2::jsonb WHERE id=$1",
        )
        .bind(session.id)
        .bind(json!([message.clone()]))
        .execute(&mut *tx)
        .await?;
        store::append_event(
            &mut tx,
            run_id,
            "tool_result",
            json!({"tool_call_id":call.id,"result":value}),
        )
        .await
        .map_err(|_| ApiError::unavailable("could not persist denied result"))?;
        store::append_event(&mut tx, run_id, "message", json!({"message":message}))
            .await
            .map_err(|_| ApiError::unavailable("could not persist denied result"))?;
    }
    sqlx::query("UPDATE runs SET status='queued',error=NULL WHERE id=$1")
        .bind(run_id)
        .execute(&mut *tx)
        .await?;
    store::append_event(
        &mut tx,
        run_id,
        "approval_resolved",
        json!({"approval_id":id,"status":status,"user_id":principal.user_id}),
    )
    .await
    .map_err(|_| ApiError::unavailable("could not persist approval resolution"))?;
    let row = sqlx::query("SELECT * FROM runs WHERE id=$1")
        .bind(run_id)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    state.wake.notify_one();
    Ok(Json(store::run(&row)?))
}
#[derive(Default, Deserialize, utoipa::IntoParams)]
pub struct DiffQuery {
    /// Workspace checkout (`owner/name` or its dir); defaults like the agent's tools.
    pub repo: Option<String>,
}
#[utoipa::path(get,path="/api/v2/projects/{project_id}/sessions/{id}/diff",params(("project_id"=Uuid,Path),("id"=Uuid,Path),DiffQuery),responses((status=200,description="Read-only Buildr git diff ToolResult")),security(("bearer"=[])))]
pub async fn diff(
    State(state): State<AppState>,
    principal: Principal,
    Path(ProjectResource { id, .. }): Path<ProjectResource>,
    Query(query): Query<DiffQuery>,
) -> ApiResult<Json<Value>> {
    if query.repo.as_deref().is_some_and(|repo| repo.is_empty() || repo.len() > 201) {
        return Err(ApiError::bad("repo must be owner/name or a checkout directory"));
    }
    let session = owned_session(&state, &principal, id).await?;
    let state = crate::integrations::state_for_remote_session(&state, &session).await?;
    let workspace = session
        .workspace_id
        .ok_or_else(|| ApiError::conflict("session has no bound workspace"))?;
    let client = state
        .buildr
        .as_ref()
        .ok_or_else(|| ApiError::unavailable("Buildr not configured"))?;
    client
        .verify_workspace(workspace)
        .await
        .map_err(|e| {
            ApiError::new(
                StatusCode::BAD_GATEWAY,
                "workspace_verification_failed",
                store::redact_text(&e.to_string(), &state.config),
            )
        })?;
    let context = {
        let mut tx = principal.transaction(&state).await?;
        store::tool_context(&mut tx, session.id, Uuid::nil())
            .await
            .map_err(|_| ApiError::unavailable("could not inspect session checkouts"))?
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
        .map_err(|e| {
            ApiError::new(
                StatusCode::BAD_GATEWAY,
                "remote_error",
                store::redact_text(&e.to_string(), &state.config),
            )
        })?;
    Ok(Json(store::sanitize(
        &serde_json::to_value(value)?,
        &state.config,
    )))
}
#[utoipa::path(get,path="/api/v2/projects/{project_id}/sessions/{id}/checkouts",params(("project_id"=Uuid,Path),("id"=Uuid,Path)),responses((status=200,body=[Checkout],description="Checkouts of the session's bound workspace (shared with the bot's other sessions for a bot workspace), with this session's branch and each lease holder; empty when unbound")),security(("bearer"=[])))]
pub async fn checkouts(
    State(state): State<AppState>,
    principal: Principal,
    Path(ProjectResource { id, .. }): Path<ProjectResource>,
) -> ApiResult<Json<Vec<Checkout>>> {
    let session = owned_session(&state, &principal, id).await?;
    let mut tx = principal.transaction(&state).await?;
    let checkouts = store::workspace_checkouts(&mut tx, session.id, session.workspace_id)
        .await
        .map_err(|_| ApiError::unavailable("could not read session checkouts"))?;
    Ok(Json(checkouts))
}
/// A bot's persistent workspace, shared by its Agent Chat sessions.
#[derive(serde::Serialize, utoipa::ToSchema)]
pub struct BotWorkspace {
    pub workspace_id: Uuid,
    pub created_at: chrono::DateTime<chrono::Utc>,
    pub created_by_session: Uuid,
    /// Owned by the project's live Buildr connection; only then do sessions reuse it.
    pub current_connection: bool,
    /// Live Buildr status (for example `ready` or `hibernated`) when observable.
    pub status: Option<String>,
    pub status_error: Option<String>,
    pub checkouts: Vec<BotWorkspaceCheckout>,
    /// Sessions currently attached (most recently active first, at most 100).
    pub sessions: Vec<AttachedSession>,
    /// Whether the caller may force-release checkout leases (the bot's owner or an admin,
    /// with control authority): `POST .../bot-workspace/release-lease`.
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
#[utoipa::path(get,path="/api/v2/projects/{project_id}/bot-workspace",params(("project_id"=Uuid,Path)),responses((status=200,body=Option<BotWorkspace>,description="The bot's shared workspace with its checkouts and lease holders; null when the bot has none")),security(("bearer"=[])))]
pub async fn bot_workspace(
    State(state): State<AppState>,
    principal: Principal,
) -> ApiResult<Json<Option<BotWorkspace>>> {
    let mut tx = principal.transaction(&state).await?;
    let Some(row) = sqlx::query("SELECT workspace_id,integration_id,integration_version,created_by_session,created_at FROM bot_workspaces WHERE project_id=$1")
        .bind(principal.project_id).fetch_optional(&mut *tx).await?
    else {
        return Ok(Json(None));
    };
    let workspace_id: Uuid = row.try_get("workspace_id")?;
    let checkouts = sqlx::query(&format!("SELECT w.repo,w.dir,w.default_branch,w.created_by_session,w.lease_session_id,s.title AS lease_session_title,CASE WHEN w.lease_session_id IS NULL THEN NULL ELSE {} END AS holder,u.run_id AS unresolved_run,ARRAY(SELECT b.branch FROM checkout_branches b WHERE b.workspace_id=w.workspace_id AND b.dir=w.dir ORDER BY b.created_at,b.branch) AS branches FROM workspace_checkouts w LEFT JOIN sessions s ON s.id=w.lease_session_id LEFT JOIN LATERAL (SELECT starkbot_unresolved_run(w.lease_session_id,NULL,NULL) AS run_id WHERE w.lease_session_id IS NOT NULL) u ON true WHERE w.workspace_id=$1 ORDER BY w.created_at,w.dir", store::LEASE_HOLDER_STATE))
        .bind(workspace_id).fetch_all(&mut *tx).await?
        .iter()
        .map(|row| Ok(BotWorkspaceCheckout {
            repo: row.try_get("repo")?,
            dir: row.try_get("dir")?,
            default_branch: row.try_get("default_branch")?,
            created_by_session: row.try_get("created_by_session")?,
            lease_session_id: row.try_get("lease_session_id")?,
            lease_session_title: row.try_get("lease_session_title")?,
            lease: match (row.try_get::<Option<Uuid>, _>("lease_session_id")?, row.try_get::<Option<String>, _>("holder")?) {
                (Some(session_id), Some(holder)) => Some(LeaseHolder {
                    run_id: if holder == "unreconciled" { row.try_get("unresolved_run")? } else { None },
                    session_id,
                    holder,
                }),
                _ => None,
            },
            branches: row.try_get("branches")?,
        }))
        .collect::<Result<Vec<_>, sqlx::Error>>()?;
    let can_release_leases = lease_authority(&mut tx, &principal).await?;
    let sessions = sqlx::query("SELECT id,title FROM sessions WHERE workspace_id=$1 ORDER BY updated_at DESC,id LIMIT 100")
        .bind(workspace_id).fetch_all(&mut *tx).await?
        .iter()
        .map(|row| Ok(AttachedSession { id: row.try_get("id")?, title: row.try_get("title")? }))
        .collect::<Result<Vec<_>, sqlx::Error>>()?;
    tx.commit().await?;
    // Live status is observed only through the connection that owns the workspace.
    let owner = (row.try_get::<Uuid, _>("integration_id")?, row.try_get::<i64, _>("integration_version")?);
    let (current_connection, status, status_error) =
        match crate::integrations::project_buildr(&state, principal.project_id).await {
            Ok(Some((connection, client))) if connection == owner => {
                match client.workspace_status(workspace_id).await {
                    Ok(workspace) => (true, workspace["status"].as_str().map(str::to_owned), None),
                    Err(error) => (true, None, Some(store::redact_text(&error.to_string(), &state.config))),
                }
            }
            Ok(_) => (false, None, Some("created by a Buildr connection that is no longer this bot's; the next workspace_create provisions a new one".into())),
            Err(error) => (false, None, Some(error.2)),
        };
    Ok(Json(Some(BotWorkspace {
        workspace_id,
        created_at: row.try_get("created_at")?,
        created_by_session: row.try_get("created_by_session")?,
        current_connection,
        status,
        status_error,
        checkouts,
        sessions,
        can_release_leases,
    })))
}
#[utoipa::path(get,path="/health/live",responses((status=200,description="Process is live")))]
pub async fn live() -> Json<Value> {
    Json(json!({"status":"ok"}))
}
#[utoipa::path(get,path="/health/ready",responses((status=200,description="Configured with database schema available; external credentials not probed"),(status=503,description="Missing/unavailable dependency")))]
pub async fn ready(State(state): State<AppState>) -> (StatusCode, Json<Value>) {
    let mut missing = state.config.missing();
    missing.extend(state.config_errors.iter().cloned());
    if let Some(pool) = &state.db {
        if !sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM scheduler_lease WHERE singleton)",
        )
        .fetch_one(pool)
        .await
        .unwrap_or(false)
        {
            missing.push("Postgres connectivity or migrations".into());
        }
    }
    if state.shutdown.is_cancelled() {
        missing.push("server draining".into());
    }
    let status = if missing.is_empty() {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (
        status,
        Json(
            json!({"ready":missing.is_empty(),"missing":missing,"external_credentials":"configured only; not authenticated or quota-checked"}),
        ),
    )
}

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
        return ApiError::new(
            status,
            code,
            status.canonical_reason().unwrap_or("request rejected"),
        )
        .into_response();
    }
    response
}

#[utoipa::path(post,path="/api/v2/projects/{project_id}/sessions/{id}/release-workspace",params(("project_id"=Uuid,Path),("id"=Uuid,Path)),responses((status=200,body=Session),(status=409,body=ErrorBody)),security(("bearer"=[])))]
pub async fn release_workspace(
    State(state): State<AppState>,
    principal: Principal,
    Path(ProjectResource { id, .. }): Path<ProjectResource>,
) -> ApiResult<Json<Session>> {
    principal.control()?;
    // Detaching from a bot's shared workspace releases this session's working-tree
    // leases only where the tree is verified clean. Remote checks happen before the
    // transaction, and only while no run of this session is active; the commit
    // rechecks the binding, the lease holder, and that no run started since.
    let (workspace, leased, checked_at) = {
        let mut tx = principal.transaction(&state).await?;
        let binding = sqlx::query("SELECT workspace_id,clock_timestamp() AS checked_at,EXISTS(SELECT 1 FROM runs WHERE session_id=$1 AND status IN ('queued','running','awaiting_input')) AS active FROM sessions WHERE id=$1 AND project_id=$2")
            .bind(id).bind(principal.project_id).fetch_optional(&mut *tx).await?
            .ok_or_else(ApiError::not_found)?;
        if binding.try_get::<bool, _>("active")? {
            return Err(ApiError::conflict(
                "workspace cannot be released while any run is queued, running, or awaiting input",
            ));
        }
        let workspace: Option<Uuid> = binding.try_get("workspace_id")?;
        let leased = sqlx::query("SELECT repo,dir,default_branch FROM workspace_checkouts WHERE workspace_id=$1 AND lease_session_id=$2 ORDER BY dir")
            .bind(workspace).bind(id).fetch_all(&mut *tx).await?
            .iter()
            .map(|row| Ok(Checkout { repo: row.try_get("repo")?, dir: row.try_get("dir")?, branch: None,
                default_branch: row.try_get("default_branch")?, lease_session_id: Some(id), lease: None }))
            .collect::<Result<Vec<_>, sqlx::Error>>()?;
        (workspace, leased, binding.try_get::<chrono::DateTime<chrono::Utc>, _>("checked_at")?)
    };
    // The unpublished app checkout has no git state to verify; an unfinished
    // publication of it refuses the whole release below.
    let mut clean: Vec<String> = leased.iter().filter(|c| c.repo.is_none()).map(|c| c.dir.clone()).collect();
    if let Some(workspace) = workspace.filter(|_| leased.iter().any(|c| c.repo.is_some())) {
        // Unverifiable trees keep their lease: uncommitted work is never handed over.
        let session = owned_session(&state, &principal, id).await?;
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
    let mut tx = principal.transaction(&state).await?;
    let row = sqlx::query("SELECT * FROM sessions WHERE id=$1 AND project_id=$2 FOR UPDATE")
        .bind(id)
        .bind(&principal.project_id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(ApiError::not_found)?;
    let session = store::session(&row)?;
    if session.workspace_id != workspace {
        return Err(ApiError::conflict("session workspace binding changed; retry the release"));
    }
    let active:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM runs WHERE session_id=$1 AND (status IN ('queued','running','awaiting_input') OR created_at>=$2))").bind(id).bind(checked_at).fetch_one(&mut *tx).await?;
    if active {
        return Err(ApiError::conflict(
            "workspace cannot be released while any run is queued, running, or awaiting input",
        ));
    }
    let publishing: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM session_publications WHERE session_id=$1 AND state->>'stage'<>'succeeded')")
        .bind(id).fetch_one(&mut *tx).await?;
    if publishing {
        return Err(ApiError::conflict("workspace is retained by a durable publication; resume/reconcile that publication before release"));
    }
    if store::has_unresolved(&mut *tx, id, None, None)
        .await
        .map_err(|_| ApiError::unavailable("could not inspect unresolved remote processes"))?
    {
        return Err(ApiError::conflict(
            "workspace has unresolved remote effects; reconcile known jobs before release",
        ));
    }
    // The bot's workspace and its checkouts stay for the bot's other sessions; this
    // session keeps its branches there and the leases of trees it left dirty.
    let released: Vec<String> = sqlx::query_scalar("UPDATE workspace_checkouts SET lease_session_id=NULL WHERE workspace_id=$1 AND lease_session_id=$2 AND dir=ANY($3) RETURNING dir")
        .bind(session.workspace_id).bind(id).bind(&clean).fetch_all(&mut *tx).await?;
    let kept: Vec<String> = sqlx::query_scalar("SELECT dir FROM workspace_checkouts WHERE workspace_id=$1 AND lease_session_id=$2 ORDER BY dir")
        .bind(session.workspace_id).bind(id).fetch_all(&mut *tx).await?;
    let audit = json!({"workspace_id":session.workspace_id,"leases_released":released,"leases_kept":kept});
    sqlx::query("INSERT INTO audit_log(project_id,user_id,action,resource_id,data) VALUES($1,$2,'workspace_released',$3,$4)").bind(principal.project_id).bind(principal.user_id).bind(id).bind(audit).execute(&mut *tx).await?;
    let row = sqlx::query("UPDATE sessions SET workspace_id=NULL WHERE id=$1 RETURNING *")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    store::session_update(&mut tx, &store::session(&row)?, "session.updated")
        .await
        .map_err(|_| ApiError::unavailable("could not publish workspace release"))?;
    tx.commit().await?;
    Ok(Json(store::session(&row)?))
}

#[utoipa::path(post,path="/api/v2/projects/{project_id}/runs/{id}/reconcile",params(("project_id"=Uuid,Path),("id"=Uuid,Path)),responses((status=200,body=Run),(status=409,body=ErrorBody),(status=503,body=ErrorBody)),security(("bearer"=[])))]
pub async fn reconcile(
    State(state): State<AppState>,
    principal: Principal,
    Path(ProjectResource { id, .. }): Path<ProjectResource>,
) -> ApiResult<Json<Run>> {
    principal.control()?;
    let run = owned_run(&state, &principal, id).await?;
    if matches!(run.status, RunStatus::Running | RunStatus::Queued) {
        return Err(ApiError::conflict(
            "pause or cancel the run before reconciling remote jobs",
        ));
    }
    let session = owned_session(&state, &principal, run.session_id).await?;
    let state = crate::integrations::state_for_remote_run(&state, &session, id).await?;
    let mut read_tx = principal.transaction(&state).await?;
    let rows=sqlx::query("SELECT call_id,checkpoint,result FROM tool_invocations WHERE run_id=$1 AND (state IN ('started','indeterminate') OR COALESCE(result->>'disposition','') NOT IN ('','remote_finished','remote_not_started','cancelled_before_dispatch','blocked_dependency','remote_unknown_settled')) AND (checkpoint->>'job_id' IS NOT NULL OR checkpoint#>>'{result,remote_job_id}' IS NOT NULL OR result->>'remote_job_id' IS NOT NULL) ORDER BY call_id LIMIT 1024").bind(id).fetch_all(&mut *read_tx).await?;
    // Unresolved write/edit calls of an ended run have no job; they settle by reading
    // their files back (never re-dispatched), in the session's bound workspace only.
    // An unresolved pull_request (its run paused or ended) settles by re-issuing it once:
    // Buildr returns the open pull request for the same head and base, never a duplicate.
    let stale = crate::settle::stale(&mut read_tx, &crate::settle::Scope::Run(id))
        .await
        .map_err(|_| ApiError::unavailable("could not inspect unresolved remote operations"))?;
    read_tx.commit().await?;
    let mut observed = Vec::with_capacity(stale.len());
    // A hibernated workspace needs no read-back (nor wake): its file mutations settle
    // without one. Only job rows below need the workspace verified.
    for item in stale.into_iter().filter(|item| Some(item.workspace_id) == session.workspace_id) {
        let client = state.buildr.as_ref().ok_or_else(|| {
            ApiError::unavailable("Buildr is required to settle unresolved remote operations")
        })?;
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
    // All remote checks happen before a transaction is opened. The final commit rechecks binding/state.
    if !rows.is_empty() {
        let client = state.buildr.as_ref().ok_or_else(|| {
            ApiError::unavailable("Buildr is required for independent job reconciliation")
        })?;
        let workspace = session.workspace_id.ok_or_else(|| {
            ApiError::conflict("known remote jobs have no current session workspace binding")
        })?;
        client
            .verify_workspace(workspace)
            .await
            .map_err(|e| {
                ApiError::new(
                    StatusCode::BAD_GATEWAY,
                    "workspace_verification_failed",
                    store::redact_text(&e.to_string(), &state.config),
                )
            })?;
        for row in rows {
            let call_id: String = row.try_get("call_id")?;
            let checkpoint: Option<Value> = row.try_get("checkpoint")?;
            let saved: Option<Value> = row.try_get("result")?;
            let checkpoint = checkpoint.unwrap_or(Value::Null);
            if checkpoint["workspace_id"] != json!(workspace) {
                return Err(ApiError::conflict(
                    "stored job workspace does not match the session binding",
                ));
            }
            let job = checkpoint["job_id"]
                .as_str()
                .or_else(|| checkpoint["result"]["remote_job_id"].as_str())
                .or_else(|| saved.as_ref().and_then(|v| v["remote_job_id"].as_str()))
                .ok_or_else(|| {
                    ApiError::conflict("remote operation has no independently recoverable job ID")
                })?;
            let job: Uuid = job
                .parse()
                .map_err(|_| ApiError::conflict("stored remote job ID is not valid"))?;
            let remote = client
                .request(
                    "GET",
                    &format!("/api/v1/workspaces/{workspace}/runs/{job}"),
                    None,
                )
                .await
                .map_err(|e| {
                    ApiError::new(
                        StatusCode::BAD_GATEWAY,
                        "remote_reconciliation_failed",
                        store::redact_text(&e.to_string(), &state.config),
                    )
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
                disposition: Some(
                    if not_started {
                        "remote_not_started"
                    } else {
                        "remote_finished"
                    }
                    .into(),
                ),
            };
            evidence.push((call_id, workspace, job, result));
        }
    }
    let mut tx = principal.transaction(&state).await?;
    let current = sqlx::query("SELECT * FROM runs WHERE id=$1 AND project_id=$2 FOR UPDATE")
        .bind(id)
        .bind(&principal.project_id)
        .fetch_one(&mut *tx)
        .await?;
    let current = store::run(&current)?;
    if matches!(current.status, RunStatus::Running | RunStatus::Queued) {
        return Err(ApiError::conflict(
            "run resumed while remote evidence was being collected; retry after it pauses",
        ));
    }
    let session_row = sqlx::query(
        "SELECT workspace_id,context FROM sessions WHERE id=$1 AND project_id=$2 FOR UPDATE",
    )
    .bind(session.id)
    .bind(&principal.project_id)
    .fetch_one(&mut *tx)
    .await?;
    if session_row.try_get::<Option<Uuid>, _>("workspace_id")? != session.workspace_id {
        return Err(ApiError::conflict(
            "session workspace binding changed while reconciling",
        ));
    }
    let context: Option<Value> = session_row.try_get("context")?;
    let mut context: Vec<Message> = serde_json::from_value(context.unwrap_or_else(|| json!([])))?;
    let mut resolved = Vec::with_capacity(evidence.len());
    for (call_id, workspace, job, result) in evidence {
        let value = serde_json::to_value(&result)?;
        let checkpoint = json!({"tool_call_id":call_id,"workspace_id":workspace,"job_id":job,"phase":"completed","result":value,"independently_reconciled":true});
        sqlx::query("UPDATE tool_invocations SET state='completed',result=$3,checkpoint=$4 WHERE run_id=$1 AND call_id=$2").bind(id).bind(&call_id).bind(&value).bind(&checkpoint).execute(&mut *tx).await?;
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
            let encoded = serde_json::to_value(&tool)?;
            let inserted=sqlx::query("INSERT INTO messages(session_id,run_id,message) VALUES($1,$2,$3) ON CONFLICT DO NOTHING RETURNING id").bind(session.id).bind(id).bind(&encoded).fetch_optional(&mut *tx).await?;
            if inserted.is_some() {
                store::append_event(
                    &mut tx,
                    id,
                    "message",
                    json!({"message":store::sanitize_message(&tool,&state.config)}),
                )
                .await
                .map_err(|_| ApiError::unavailable("could not persist reconciled tool evidence"))?;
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
        notice.provider_data = Some(
            json!({"remote_reconciliation":{"run_id":id,"tool_call_id":call_id,"job_id":job}}),
        );
        let encoded = serde_json::to_value(&notice)?;
        sqlx::query("INSERT INTO messages(session_id,run_id,message) VALUES($1,$2,$3)")
            .bind(session.id)
            .bind(id)
            .bind(&encoded)
            .execute(&mut *tx)
            .await?;
        store::append_event(
            &mut tx,
            id,
            "message",
            json!({"message":store::sanitize_message(&notice,&state.config)}),
        )
        .await
        .map_err(|_| ApiError::unavailable("could not persist reconciliation notice"))?;
        context.push(notice);
        store::append_event(
            &mut tx,
            id,
            "remote_reconciled",
            json!({"tool_call_id":call_id,"job_id":job,"workspace_id":workspace,"result":value}),
        )
        .await
        .map_err(|_| ApiError::unavailable("could not persist reconciliation event"))?;
        sqlx::query("UPDATE runs SET remote_job=$2 WHERE id=$1")
            .bind(id)
            .bind(checkpoint)
            .execute(&mut *tx)
            .await?;
        resolved.push(call_id);
    }
    if !resolved.is_empty() {
        sqlx::query("UPDATE sessions SET context=$2 WHERE id=$1")
            .bind(session.id)
            .bind(serde_json::to_value(context)?)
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
            .map_err(|_| ApiError::unavailable("could not persist settled remote operations"))?
            .is_some()
        {
            settled.push(item.call.id.clone());
            reissued |= item.call.name == "pull_request";
        }
    }
    let remaining = store::has_unresolved(&mut *tx, session.id, None, None)
        .await
        .map_err(|_| ApiError::unavailable("could not inspect remaining process uncertainty"))?;
    // A run paused on a pull_request now settled continues like after an approval: the
    // call returns its settled result when the run resumes.
    let resumed = reissued && !remaining && resume_paused_run(&mut tx, session.id).await?.is_some();
    let audit = json!({"resolved_call_ids":resolved,"settled_call_ids":settled,"remaining_uncertainty":remaining,"automatically_resumed":resumed});
    sqlx::query("INSERT INTO audit_log(project_id,user_id,action,resource_id,data) VALUES($1,$2,'remote_jobs_reconciled',$3,$4)").bind(principal.project_id).bind(principal.user_id).bind(id).bind(&audit).execute(&mut *tx).await?;
    store::append_event(&mut tx, id, "reconciliation", audit)
        .await
        .map_err(|_| ApiError::unavailable("could not persist reconciliation summary"))?;
    let row = sqlx::query("SELECT * FROM runs WHERE id=$1")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    if resumed {
        state.wake.notify_one();
    }
    Ok(Json(store::run(&row)?))
}
/// Queue `session_id`'s run paused awaiting input again when it has no pending approval
/// (the session's unresolved operations were just settled, so nothing holds it), like
/// resolving an approval. Returns the queued run.
async fn resume_paused_run(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, session_id: Uuid) -> ApiResult<Option<Uuid>> {
    Ok(sqlx::query_scalar("UPDATE runs r SET status='queued',error=NULL WHERE r.session_id=$1 AND r.status='awaiting_input' AND NOT r.cancel_requested AND NOT EXISTS(SELECT 1 FROM approvals a WHERE a.run_id=r.id AND a.status='pending') RETURNING r.id")
        .bind(session_id)
        .fetch_optional(&mut **tx)
        .await?)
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
#[utoipa::path(get,path="/api/v2/projects/{project_id}/sessions/{id}/unresolved",params(("project_id"=Uuid,Path),("id"=Uuid,Path)),responses((status=200,body=[UnresolvedOperation],description="The session's unresolved remote operations, oldest first (at most 100)")),security(("bearer"=[])))]
pub async fn unresolved(
    State(state): State<AppState>,
    principal: Principal,
    Path(ProjectResource { id, .. }): Path<ProjectResource>,
) -> ApiResult<Json<Vec<UnresolvedOperation>>> {
    let session = owned_session(&state, &principal, id).await?;
    let mut tx = principal.transaction(&state).await?;
    let rows = sqlx::query("SELECT i.run_id,r.status,r.error,i.call,i.result,i.created_at FROM tool_invocations i JOIN runs r ON r.project_id=i.project_id AND r.id=i.run_id WHERE r.session_id=$1 AND r.status NOT IN ('queued','running') AND COALESCE(starkbot_invocation_unresolved(i),false) ORDER BY i.created_at,i.call_id LIMIT 100")
        .bind(session.id).fetch_all(&mut *tx).await?;
    tx.commit().await?;
    let mut operations = Vec::with_capacity(rows.len());
    for row in rows {
        let call: ToolCall = serde_json::from_value(row.try_get("call")?)?;
        let call = store::sanitize_call(&call, &state.config);
        let result: Option<Value> = row.try_get("result")?;
        let detail = result.as_ref().and_then(|r| r["content"]["error"].as_str().map(str::to_owned))
            .or(row.try_get::<Option<String>, _>("error")?)
            .map(|text| store::truncate(&store::redact_text(&text, &state.config), 2000));
        operations.push(UnresolvedOperation {
            run_id: row.try_get("run_id")?,
            run_status: serde_json::from_value(json!(row.try_get::<String, _>("status")?))?,
            tool_call_id: call.id,
            tool: call.name,
            arguments: call.arguments,
            detail,
            created_at: row.try_get("created_at")?,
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
#[utoipa::path(post,path="/api/v2/projects/{project_id}/runs/{id}/resolve",request_body=ResolveOperation,params(("project_id"=Uuid,Path),("id"=Uuid,Path)),responses((status=200,body=Run,description="The run (queued again when it was paused and nothing else is unresolved in its session)"),(status=409,body=ErrorBody)),security(("bearer"=[])))]
/// A member with control authority settles one unresolved operation of a paused or
/// ended run from their own knowledge: the call completes with a result saying what the
/// user confirmed (`not_applied`: an error result, nothing re-sent; `applied`: success
/// by attestation), recorded as `operation_resolved` naming them. Its session no longer
/// counts it as unresolved; a paused run of the session resumes once nothing is.
pub async fn resolve_operation(
    State(state): State<AppState>,
    principal: Principal,
    Path(ProjectResource { id, .. }): Path<ProjectResource>,
    Json(input): Json<ResolveOperation>,
) -> ApiResult<Json<Run>> {
    principal.control()?;
    if input.tool_call_id.is_empty() || input.tool_call_id.len() > 256 {
        return Err(ApiError::bad("tool_call_id must contain 1..256 bytes"));
    }
    let mut tx = principal.transaction(&state).await?;
    let row = sqlx::query("SELECT * FROM runs WHERE id=$1 AND project_id=$2 FOR UPDATE")
        .bind(id).bind(principal.project_id).fetch_optional(&mut *tx).await?
        .ok_or_else(ApiError::not_found)?;
    let run = store::run(&row)?;
    if matches!(run.status, RunStatus::Running | RunStatus::Queued) {
        return Err(ApiError::conflict("pause or cancel the run before resolving its operations"));
    }
    let call: Value = sqlx::query_scalar("SELECT i.call FROM tool_invocations i WHERE i.run_id=$1 AND i.call_id=$2 AND COALESCE(starkbot_invocation_unresolved(i),false) FOR UPDATE")
        .bind(id).bind(&input.tool_call_id).fetch_optional(&mut *tx).await?
        .ok_or_else(|| ApiError::conflict("this run has no such unresolved operation (it may already be settled)"))?;
    let call: ToolCall = serde_json::from_value(call)?;
    let user = principal.user_id;
    let result = match input.outcome {
        OperationOutcome::NotApplied => ToolResult {
            content: json!({"error":format!("This {} call's outcome was never confirmed; the user checked and confirmed it did not happen (not applied). Nothing was re-sent: if it is still needed, call it again.", call.name),"outcome":"not_applied","resolved_by_user":user}),
            is_error: true,
            remote_job_id: None,
            disposition: Some("remote_not_started".into()),
        },
        OperationOutcome::Applied => ToolResult {
            content: json!({"message":format!("This {} call's outcome was never confirmed; the user attested that it happened (applied). Its result details were never received: verify its effect before relying on specifics.", call.name),"outcome":"applied","resolved_by_user":user}),
            is_error: false,
            remote_job_id: None,
            disposition: Some("remote_finished".into()),
        },
    };
    let outcome = if input.outcome == OperationOutcome::Applied { "applied" } else { "not_applied" };
    let settled = store::settle_invocation(&mut tx, id, &call.id, &result, json!({"by":"user","user_id":user,"outcome":outcome}))
        .await
        .map_err(|_| ApiError::unavailable("could not persist the resolution"))?;
    if !settled {
        return Err(ApiError::conflict("this run has no such unresolved operation (it may already be settled)"));
    }
    let remaining = store::has_unresolved(&mut *tx, run.session_id, None, None)
        .await
        .map_err(|_| ApiError::unavailable("could not inspect remaining unresolved operations"))?;
    let resumed = if remaining { None } else { resume_paused_run(&mut tx, run.session_id).await? };
    let event = json!({"tool_call_id":call.id,"tool":call.name,"outcome":outcome,"user_id":user,"remaining_uncertainty":remaining,"resumed_run_id":resumed});
    store::append_event(&mut tx, id, "operation_resolved", event.clone())
        .await
        .map_err(|_| ApiError::unavailable("could not persist the resolution"))?;
    sqlx::query("INSERT INTO audit_log(project_id,user_id,action,resource_id,data) VALUES($1,$2,'operation_resolved',$3,$4)")
        .bind(principal.project_id).bind(user).bind(id).bind(&event).execute(&mut *tx).await?;
    let row = sqlx::query("SELECT * FROM runs WHERE id=$1").bind(id).fetch_one(&mut *tx).await?;
    tx.commit().await?;
    if resumed.is_some() {
        state.wake.notify_one();
    }
    Ok(Json(store::run(&row)?))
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
/// Whether the caller may force-release the bot's checkout leases: its admins, and its
/// owner (creator) while still a member, with control authority.
async fn lease_authority(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>, principal: &Principal) -> ApiResult<bool> {
    if principal.control().is_err() {
        return Ok(false);
    }
    let owner: Option<Uuid> = sqlx::query_scalar("SELECT b.created_by FROM bots b JOIN projects p ON p.bot_id=b.id WHERE p.id=$1")
        .bind(principal.project_id).fetch_optional(&mut **tx).await?.flatten();
    Ok(principal.role == "admin" || owner == Some(principal.user_id))
}
#[utoipa::path(post,path="/api/v2/projects/{project_id}/bot-workspace/release-lease",request_body=ReleaseLease,params(("project_id"=Uuid,Path)),responses((status=200,body=LeaseRelease),(status=403,body=ErrorBody),(status=409,body=ErrorBody)),security(("bearer"=[])))]
/// The bot's owner or an admin force-releases a checkout's working-tree lease held by a
/// stuck session: the holder's queued, awaiting or running runs are cancelled (cancel
/// semantics), its unresolved operations are settled as abandoned by the user
/// (`operation_abandoned` events naming them), and the lease is cleared. Files are
/// never touched: a dirty tree's uncommitted changes become an orphaned checkout, which
/// the next session to change it must adopt with the user's approval.
pub async fn release_lease(
    State(state): State<AppState>,
    principal: Principal,
    Json(input): Json<ReleaseLease>,
) -> ApiResult<Json<LeaseRelease>> {
    // Read the checkout and check authority first; the tree is inspected before the
    // transaction that releases it (no transaction is held over network I/O).
    let (workspace, owner, checkout) = {
        let mut tx = principal.transaction(&state).await?;
        if !lease_authority(&mut tx, &principal).await? {
            return Err(ApiError::forbidden());
        }
        let bot = sqlx::query("SELECT workspace_id,integration_id,integration_version FROM bot_workspaces WHERE project_id=$1")
            .bind(principal.project_id).fetch_optional(&mut *tx).await?
            .ok_or_else(|| ApiError::conflict("this bot has no workspace"))?;
        let workspace: Uuid = bot.try_get("workspace_id")?;
        let row = sqlx::query("SELECT repo,dir,default_branch,lease_session_id FROM workspace_checkouts WHERE workspace_id=$1 AND dir=$2")
            .bind(workspace).bind(&input.dir).fetch_optional(&mut *tx).await?
            .ok_or_else(ApiError::not_found)?;
        let checkout = Checkout { repo: row.try_get("repo")?, dir: row.try_get("dir")?, branch: None,
            default_branch: row.try_get("default_branch")?, lease_session_id: row.try_get("lease_session_id")?, lease: None };
        if checkout.lease_session_id != Some(input.session_id) {
            return Err(ApiError::conflict("the checkout's lease is no longer held by that session; refresh and retry"));
        }
        let owner = (bot.try_get::<Uuid, _>("integration_id")?, bot.try_get::<i64, _>("integration_version")?);
        tx.commit().await?;
        (workspace, owner, checkout)
    };
    let holder = input.session_id;
    let dirty = match &checkout.repo {
        // The unpublished app checkout has no git history to tell.
        None => None,
        Some(_) => match crate::integrations::project_buildr(&state, principal.project_id).await {
            Ok(Some((connection, client))) if connection == owner => client.checkout_clean(workspace, &checkout).await.ok().map(|clean| !clean),
            _ => None,
        },
    };
    let mut tx = principal.transaction(&state).await?;
    let lease: Option<Option<Uuid>> = sqlx::query_scalar("SELECT lease_session_id FROM workspace_checkouts WHERE workspace_id=$1 AND dir=$2 FOR UPDATE")
        .bind(workspace).bind(&checkout.dir).fetch_optional(&mut *tx).await?;
    if lease != Some(Some(holder)) {
        return Err(ApiError::conflict("the checkout's lease is no longer held by that session; refresh and retry"));
    }
    if checkout.repo.is_none() {
        let publishing: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM session_publications WHERE session_id=$1 AND state->>'stage'<>'succeeded')")
            .bind(holder).fetch_one(&mut *tx).await?;
        if publishing {
            return Err(ApiError::conflict("the holder's publication of this app checkout is unfinished; resume or reconcile that publication before releasing its lease"));
        }
    }
    let user = principal.user_id;
    // Existing cancel semantics: queued and awaiting runs end now, running ones are asked to stop.
    let active = sqlx::query("SELECT id,status,remote_job FROM runs WHERE session_id=$1 AND project_id=$2 AND status IN ('queued','running','awaiting_input') ORDER BY created_at FOR UPDATE")
        .bind(holder).bind(principal.project_id).fetch_all(&mut *tx).await?;
    let (mut cancelled, mut stopping) = (Vec::new(), Vec::new());
    for row in &active {
        let run: Uuid = row.try_get("id")?;
        let running = row.try_get::<String, _>("status")? == "running";
        sqlx::query("UPDATE runs SET cancel_requested=true,cancelled_by=$2,status=CASE WHEN status IN ('queued','awaiting_input') THEN 'cancelled' ELSE status END WHERE id=$1")
            .bind(run).bind(user).execute(&mut *tx).await?;
        store::append_event(&mut tx, run, "cancel_requested", json!({"user_id":user,"reason":"checkout_lease_released","dir":checkout.dir,
            "message":"Provider/new tool execution will stop; existing remote jobs may still be running","remote_job":row.try_get::<Option<Value>, _>("remote_job")?}))
            .await.map_err(|_| ApiError::unavailable("could not persist cancellation"))?;
        if running {
            stopping.push(run);
        } else {
            store::append_event(&mut tx, run, "run_end", json!({"status":"cancelled"}))
                .await.map_err(|_| ApiError::unavailable("could not persist cancellation"))?;
            cancelled.push(run);
        }
    }
    if !cancelled.is_empty() {
        store::repair_terminal_tools(&mut tx, holder)
            .await
            .map_err(|_| ApiError::unavailable("could not persist interrupted tool results"))?;
    }
    let label = checkout.label().to_owned();
    let unresolved = sqlx::query("SELECT i.run_id,i.call FROM tool_invocations i JOIN runs r ON r.project_id=i.project_id AND r.id=i.run_id WHERE r.session_id=$1 AND r.status NOT IN ('queued','running') AND COALESCE(starkbot_invocation_unresolved(i),false) ORDER BY i.created_at,i.call_id LIMIT 1024")
        .bind(holder).fetch_all(&mut *tx).await?;
    let mut abandoned = Vec::with_capacity(unresolved.len());
    for row in unresolved {
        let run: Uuid = row.try_get("run_id")?;
        let call: ToolCall = serde_json::from_value(row.try_get("call")?)?;
        let result = ToolResult {
            content: json!({"error":format!("This {} call's outcome was never confirmed, and the user force-released this session's lease of checkout {label}, abandoning it: whether it applied is unknown. Nothing of this session is in flight any more; inspect its effect before relying on it.", call.name),"outcome":"abandoned","abandoned_by_user":user}),
            is_error: true,
            remote_job_id: None,
            disposition: Some("remote_unknown_settled".into()),
        };
        if store::settle_invocation(&mut tx, run, &call.id, &result, json!({"by":"lease_release","user_id":user,"dir":checkout.dir}))
            .await
            .map_err(|_| ApiError::unavailable("could not persist abandoned operations"))?
        {
            store::append_event(&mut tx, run, "operation_abandoned", json!({"tool_call_id":call.id,"tool":call.name,"user_id":user,"reason":"checkout_lease_released","dir":checkout.dir}))
                .await.map_err(|_| ApiError::unavailable("could not persist abandoned operations"))?;
            abandoned.push(AbandonedOperation { run_id: run, tool_call_id: call.id, tool: call.name });
        }
    }
    sqlx::query("UPDATE workspace_checkouts SET lease_session_id=NULL WHERE workspace_id=$1 AND dir=$2 AND lease_session_id=$3")
        .bind(workspace).bind(&checkout.dir).bind(holder).execute(&mut *tx).await?;
    let message = match dirty {
        Some(true) => format!("Released the lease of {label}. Its tree still holds the previous holder's uncommitted changes, untouched: they are now an orphaned checkout, so the next session that changes it asks the user's approval to adopt them."),
        Some(false) => format!("Released the lease of {label}. Its tree is clean; the next session that changes it takes the lease."),
        None if checkout.repo.is_none() => format!("Released the lease of {label}. It has no git history, so whether it holds the previous holder's changes cannot be told; they were left untouched."),
        None => format!("Released the lease of {label}. Whether its tree holds uncommitted changes could not be checked; nothing was touched, and if it does, the next session that changes it asks the user's approval to adopt them."),
    };
    let audit = json!({"workspace_id":workspace,"repo":checkout.repo,"dir":checkout.dir,"previous_session_id":holder,"cancelled_run_ids":cancelled,
        "stopping_run_ids":stopping,"abandoned_call_ids":abandoned.iter().map(|a| &a.tool_call_id).collect::<Vec<_>>(),"dirty":dirty});
    sqlx::query("INSERT INTO audit_log(project_id,user_id,action,resource_id,data) VALUES($1,$2,'checkout_lease_released',$3,$4)")
        .bind(principal.project_id).bind(user).bind(holder).bind(&audit).execute(&mut *tx).await?;
    let newest: Option<Uuid> = sqlx::query_scalar("SELECT id FROM runs WHERE session_id=$1 ORDER BY created_at DESC,id LIMIT 1")
        .bind(holder).fetch_optional(&mut *tx).await?;
    if let Some(run) = newest {
        store::append_event(&mut tx, run, "checkout_lease_released", json!({"user_id":user,"workspace_id":workspace,"repo":checkout.repo,"dir":checkout.dir,"dirty":dirty}))
            .await.map_err(|_| ApiError::unavailable("could not persist the lease release"))?;
    }
    tx.commit().await?;
    Ok(Json(LeaseRelease { workspace_id: workspace, repo: checkout.repo, dir: checkout.dir, previous_session_id: holder,
        cancelled_run_ids: cancelled, stopping_run_ids: stopping, abandoned, dirty, message }))
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct UpdateSession {
    pub title: Option<String>,
    pub archived: Option<bool>,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub policy: Option<Policy>,
    pub mode: Option<SessionMode>,
    /// Auto mode on/off. Enabling records the caller as the standing approver.
    pub auto_approve: Option<bool>,
}

#[utoipa::path(patch,path="/api/v2/projects/{project_id}/sessions/{id}",request_body=UpdateSession,params(("project_id"=Uuid,Path),("id"=Uuid,Path)),responses((status=200,body=Session)),security(("bearer"=[])))]
pub async fn update_session(
    State(state): State<AppState>,
    principal: Principal,
    Path(ProjectResource { id, .. }): Path<ProjectResource>,
    Json(input): Json<UpdateSession>,
) -> ApiResult<Json<Session>> {
    principal.control()?;
    validate_inference(input.provider.as_deref(), input.model.as_deref())?;
    if input
        .title
        .as_ref()
        .is_some_and(|s| s.trim().is_empty() || s.len() > 160)
    {
        return Err(ApiError::bad("title must contain 1..160 bytes"));
    }
    let mut tx = principal.transaction(&state).await?;
    let current = sqlx::query("SELECT * FROM sessions WHERE project_id=$1 AND id=$2 FOR UPDATE")
        .bind(principal.project_id)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(ApiError::not_found)?;
    let current = store::session(&current)?;
    if input.provider.is_some() {
        let consumed: bool = sqlx::query_scalar("SELECT COALESCE(context,'[]'::jsonb) <> '[]'::jsonb OR EXISTS(SELECT 1 FROM runs WHERE session_id=$1) FROM sessions WHERE id=$1")
            .bind(id).fetch_one(&mut *tx).await?;
        if consumed {
            return Err(ApiError::conflict(
                "provider/model cannot change after any run or consumed provider context; create a new session to change them",
            ));
        }
        validate_session_model(input.model.as_deref(), &state.config)?;
    }
    if input.policy.is_some() || input.mode.is_some_and(|mode| mode != current.mode) {
        if session_run_active(&mut tx, id).await? {
            return Err(ApiError::conflict(
                "finish or cancel the active run before changing requested permissions or plan mode",
            ));
        }
    }
    if let Some(on) = input.auto_approve {
        sqlx::query("UPDATE sessions SET auto_approve=$3,auto_approved_by=$4,auto_approver_membership_id=$5,auto_approver_membership_version=$6,auto_approver_credential_id=$7,auto_approver_credential_kind=$8 WHERE project_id=$1 AND id=$2")
            .bind(principal.project_id).bind(id).bind(on)
            .bind(on.then_some(principal.user_id)).bind(on.then_some(principal.membership_id))
            .bind(on.then_some(principal.membership_version)).bind(on.then_some(principal.credential_id))
            .bind(on.then_some(principal.credential_kind.as_str()))
            .execute(&mut *tx).await?;
    }
    let row=sqlx::query("UPDATE sessions SET title=COALESCE($3,title),archived=COALESCE($4,archived),provider=COALESCE($5,provider),model=COALESCE($6,model),policy=COALESCE($7,policy),mode=COALESCE($8,mode) WHERE project_id=$1 AND id=$2 RETURNING *")
        .bind(principal.project_id).bind(id).bind(input.title.map(|title| store::redact_text(&title, &state.config))).bind(input.archived).bind(input.provider).bind(input.model).bind(input.policy.map(serde_json::to_value).transpose()?).bind(input.mode.map(SessionMode::as_str)).fetch_one(&mut *tx).await?;
    let session = store::session(&row)?;
    store::session_update(&mut tx, &session, "session.updated")
        .await
        .map_err(|_| ApiError::unavailable("could not persist session update"))?;
    tx.commit().await?;
    state.wake.notify_one();
    Ok(Json(session))
}
async fn session_run_active(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    session: Uuid,
) -> ApiResult<bool> {
    Ok(sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM runs WHERE session_id=$1 AND status IN ('queued','running','awaiting_input'))")
        .bind(session).fetch_one(&mut **tx).await?)
}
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
#[utoipa::path(get,path="/api/v2/projects/{project_id}/sessions/{id}/todo",params(("project_id"=Uuid,Path),("id"=Uuid,Path)),responses((status=200,body=SessionTodo)),security(("bearer"=[])))]
pub async fn todo(
    State(state): State<AppState>,
    principal: Principal,
    Path(ProjectResource { id, .. }): Path<ProjectResource>,
) -> ApiResult<Json<SessionTodo>> {
    owned_session(&state, &principal, id).await?;
    let (revision, phases) = store::todo(&state, id);
    Ok(Json(SessionTodo { phases, revision }))
}
#[utoipa::path(put,path="/api/v2/projects/{project_id}/sessions/{id}/todo",request_body=UpdateTodo,params(("project_id"=Uuid,Path),("id"=Uuid,Path)),responses((status=200,body=SessionTodo),(status=409,body=ErrorBody)),security(("bearer"=[])))]
pub async fn update_todo(
    State(state): State<AppState>,
    principal: Principal,
    Path(ProjectResource { id, .. }): Path<ProjectResource>,
    Json(input): Json<UpdateTodo>,
) -> ApiResult<Json<SessionTodo>> {
    principal.control()?;
    let phases = starkbot_agent::todo::normalize_phases(input.phases).map_err(ApiError::bad)?;
    let mut tx = principal.transaction(&state).await?;
    let row = sqlx::query("SELECT * FROM sessions WHERE project_id=$1 AND id=$2 FOR UPDATE")
        .bind(principal.project_id)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(ApiError::not_found)?;
    let session = store::session(&row)?;
    // Same rule as policy changes: an edit can never land between a tool call and its result.
    if session_run_active(&mut tx, id).await? {
        return Err(ApiError::conflict(
            "finish or cancel the active run before editing the todo list",
        ));
    }
    if store::todo(&state, id).0 != input.expected_revision {
        return Err(ApiError::conflict(
            "the todo list changed; reload it and apply your edit again",
        ));
    }
    let mut text = String::from("<system-reminder>The user edited the todo list. It is now:\n");
    for phase in &phases {
        text.push_str(&format!("## {}\n", phase.name));
        for task in &phase.tasks {
            let status = serde_json::to_value(&task.status)?;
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
    let latest_run: Option<Uuid> = sqlx::query_scalar("SELECT id FROM runs WHERE session_id=$1 ORDER BY created_at DESC,id DESC LIMIT 1")
        .bind(id).fetch_optional(&mut *tx).await?;
    if let Some(run_id) = latest_run {
        sqlx::query("INSERT INTO messages(session_id,run_id,user_id,message) VALUES($1,$2,$3,$4)")
            .bind(id).bind(run_id).bind(principal.user_id).bind(&message).execute(&mut *tx).await?;
    }
    sqlx::query("UPDATE sessions SET context=COALESCE(context,'[]'::jsonb)||$2::jsonb WHERE id=$1")
        .bind(id)
        .bind(json!([message]))
        .execute(&mut *tx)
        .await?;
    store::session_update(&mut tx, &session, "session.updated")
        .await
        .map_err(|_| ApiError::unavailable("could not persist session update"))?;
    // The locked session row serializes concurrent edits through this compare-and-set.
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
#[utoipa::path(get,path="/api/v2/projects/{project_id}/sessions/{id}/plans",params(("project_id"=Uuid,Path),("id"=Uuid,Path)),responses((status=200,body=[SessionPlan])),security(("bearer"=[])))]
pub async fn plans(
    State(state): State<AppState>,
    principal: Principal,
    Path(ProjectResource { id, .. }): Path<ProjectResource>,
) -> ApiResult<Json<Vec<SessionPlan>>> {
    owned_session(&state, &principal, id).await?;
    let mut tx = principal.transaction(&state).await?;
    let rows = sqlx::query("SELECT a.* FROM approvals a JOIN runs r ON r.id=a.run_id WHERE r.session_id=$1 AND r.project_id=$2 AND a.tool_call->>'name'='propose_plan' ORDER BY a.created_at DESC,a.id DESC LIMIT 100")
        .bind(id)
        .bind(principal.project_id)
        .fetch_all(&mut *tx)
        .await?;
    let mut plans = Vec::with_capacity(rows.len());
    for row in rows {
        let call: ToolCall = serde_json::from_value(row.try_get("tool_call")?)?;
        let status: String = row.try_get("status")?;
        let expires_at: chrono::DateTime<chrono::Utc> = row.try_get("expires_at")?;
        plans.push(SessionPlan {
            approval_id: row.try_get("id")?,
            run_id: row.try_get("run_id")?,
            title: store::redact_text(call.arguments["title"].as_str().unwrap_or_default(), &state.config),
            body: store::redact_text(call.arguments["body"].as_str().unwrap_or_default(), &state.config),
            call_id: call.id,
            status: if status == "pending" && expires_at < chrono::Utc::now() {
                "expired".into()
            } else {
                status
            },
            note: row.try_get("note")?,
            created_at: row.try_get("created_at")?,
            resolved_by: row.try_get("resolved_by")?,
        });
    }
    Ok(Json(plans))
}
fn pending_input(row: &sqlx::postgres::PgRow) -> Result<PendingInput, sqlx::Error> {
    Ok(PendingInput {
        id: row.try_get("id")?,
        session_id: row.try_get("session_id")?,
        user_id: row.try_get("user_id")?,
        message: row.try_get("message")?,
        created_at: row.try_get("created_at")?,
    })
}
#[utoipa::path(get,path="/api/v2/projects/{project_id}/sessions/{id}/inputs",params(("project_id"=Uuid,Path),("id"=Uuid,Path)),responses((status=200,body=[PendingInput])),security(("bearer"=[])))]
pub async fn inputs(
    State(state): State<AppState>,
    principal: Principal,
    Path(ProjectResource { id, .. }): Path<ProjectResource>,
) -> ApiResult<Json<Vec<PendingInput>>> {
    owned_session(&state, &principal, id).await?;
    let mut tx = principal.transaction(&state).await?;
    let rows=sqlx::query("SELECT * FROM pending_inputs WHERE project_id=$1 AND session_id=$2 AND status='pending' ORDER BY created_at,id LIMIT 32")
        .bind(principal.project_id).bind(id).fetch_all(&mut *tx).await?;
    Ok(Json(
        rows.iter().map(pending_input).collect::<Result<_, _>>()?,
    ))
}
#[utoipa::path(post,path="/api/v2/projects/{project_id}/sessions/{id}/inputs",request_body=Input,params(("project_id"=Uuid,Path),("id"=Uuid,Path)),responses((status=202,body=PendingInput)),security(("bearer"=[])))]
pub async fn queue_input(
    State(state): State<AppState>,
    principal: Principal,
    Path(ProjectResource { id, .. }): Path<ProjectResource>,
    Json(input): Json<Input>,
) -> ApiResult<(StatusCode, Json<PendingInput>)> {
    principal.control()?;
    validate_input(&input)?;
    let session = owned_session(&state, &principal, id).await?;
    if session.archived {
        return Err(ApiError::conflict(
            "unarchive the session before queuing input",
        ));
    }
    let scoped = crate::integrations::state_for_session(&state, &session).await?;
    let mut tx = principal.transaction(&state).await?;
    store::command_lock(
        &mut tx,
        principal.project_id,
        principal.user_id,
        input.command_id,
    )
    .await
    .map_err(|_| ApiError::unavailable("could not serialize input command"))?;
    let archived: bool = sqlx::query_scalar(
        "SELECT archived FROM sessions WHERE project_id=$1 AND id=$2 FOR UPDATE",
    )
    .bind(principal.project_id)
    .bind(id)
    .fetch_one(&mut *tx)
    .await?;
    let (text, invoke_skill) = crate::skills::parse_invocation(&input.message);
    if let Some(command) = input.command_id {
        if let Some(previous) = sqlx::query(
            "SELECT * FROM pending_inputs WHERE project_id=$1 AND user_id=$2 AND command_id=$3",
        )
        .bind(principal.project_id)
        .bind(principal.user_id)
        .bind(command)
        .fetch_optional(&mut *tx)
        .await?
        {
            if previous.try_get::<Uuid, _>("session_id")? != id
                || previous.try_get::<String, _>("message")?
                    != store::redact_text(&text, &scoped.config)
                || previous.try_get::<Option<String>, _>("invoke_skill")? != invoke_skill
            {
                return Err(ApiError::conflict(
                    "command_id was already used for different input",
                ));
            }
            return Ok((StatusCode::ACCEPTED, Json(pending_input(&previous)?)));
        }
        let sent: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM runs WHERE project_id=$1 AND user_id=$2 AND command_id=$3)",
        )
        .bind(principal.project_id)
        .bind(principal.user_id)
        .bind(command)
        .fetch_one(&mut *tx)
        .await?;
        if sent {
            return Err(ApiError::conflict(
                "command_id already belongs to a submitted turn",
            ));
        }
    }
    if archived {
        return Err(ApiError::conflict(
            "unarchive the session before queuing input",
        ));
    }
    if let Some(name) = &invoke_skill {
        crate::skills::validate_invocation(&mut tx, principal.project_id, id, name).await?;
    }
    crate::integrations::execution_allowed(&mut tx, principal.project_id).await?;
    let count:i64=sqlx::query_scalar("SELECT count(*) FROM pending_inputs WHERE project_id=$1 AND session_id=$2 AND status='pending'").bind(principal.project_id).bind(id).fetch_one(&mut *tx).await?;
    if count >= 32 {
        return Err(ApiError::conflict("pending input queue is full"));
    }
    let row=sqlx::query("INSERT INTO pending_inputs(id,project_id,session_id,user_id,membership_id,membership_version,credential_id,credential_kind,command_id,message,invoke_skill) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11) RETURNING *")
        .bind(Uuid::new_v4()).bind(principal.project_id).bind(id).bind(principal.user_id).bind(principal.membership_id).bind(principal.membership_version)
        .bind(principal.credential_id).bind(&principal.credential_kind).bind(input.command_id).bind(store::redact_text(&text,&scoped.config)).bind(&invoke_skill).fetch_one(&mut *tx).await?;
    let pending = pending_input(&row)?;
    crate::realtime::emit(
        &mut tx,
        principal.project_id,
        "project",
        principal.project_id,
        "session.input_queued",
        json!({"session_id":id,"input_id":pending.id,"user_id":principal.user_id}),
    )
    .await
    .map_err(|_| ApiError::unavailable("could not persist queued input"))?;
    crate::realtime::emit(
        &mut tx,
        principal.project_id,
        "session",
        id,
        "session.input_queued",
        serde_json::to_value(&pending)?,
    )
    .await
    .map_err(|_| ApiError::unavailable("could not persist queued input"))?;
    tx.commit().await?;
    state.wake.notify_one();
    Ok((StatusCode::ACCEPTED, Json(pending)))
}
#[derive(Deserialize)]
pub struct InputResource {
    pub id: Uuid,
    pub input_id: Uuid,
}
#[utoipa::path(delete,path="/api/v2/projects/{project_id}/sessions/{id}/inputs/{input_id}",params(("project_id"=Uuid,Path),("id"=Uuid,Path),("input_id"=Uuid,Path)),responses((status=204)),security(("bearer"=[])))]
pub async fn delete_input(
    State(state): State<AppState>,
    principal: Principal,
    Path(InputResource { id, input_id, .. }): Path<InputResource>,
) -> ApiResult<StatusCode> {
    principal.control()?;
    let mut tx = principal.transaction(&state).await?;
    let removed=sqlx::query("UPDATE pending_inputs SET status='withdrawn' WHERE project_id=$1 AND session_id=$2 AND id=$3 AND status='pending' RETURNING user_id")
        .bind(principal.project_id).bind(id).bind(input_id).fetch_optional(&mut *tx).await?.ok_or_else(ApiError::not_found)?;
    crate::realtime::emit(&mut tx,principal.project_id,"project",principal.project_id,"session.input_deleted",json!({"session_id":id,"input_id":input_id,"user_id":principal.user_id,"contributor_id":removed.try_get::<Uuid,_>("user_id")?})).await.map_err(|_|ApiError::unavailable("could not persist input removal"))?;
    crate::realtime::emit(
        &mut tx,
        principal.project_id,
        "session",
        id,
        "session.input_deleted",
        json!({"input_id":input_id,"user_id":principal.user_id}),
    )
    .await
    .map_err(|_| ApiError::unavailable("could not persist input removal"))?;
    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}
pub fn router() -> axum::Router<AppState> {
    use axum::routing::{delete, get, post};
    axum::Router::new()
        .route("/sessions/read-state", get(read_state))
        .route(
            "/sessions/{id}/read",
            get(read_session).post(mark_session_read),
        )
        .route("/sessions", get(sessions).post(create_session))
        .route("/sessions/{id}", get(session).patch(update_session))
        .route("/sessions/{id}/runs", get(session_runs))
        .route("/sessions/{id}/messages", get(messages).post(send))
        .route("/sessions/{id}/inputs", get(inputs).post(queue_input))
        .route("/sessions/{id}/inputs/{input_id}", delete(delete_input))
        .route("/sessions/{id}/diff", get(diff))
        .route("/sessions/{id}/checkouts", get(checkouts))
        .route("/sessions/{id}/unresolved", get(unresolved))
        .route("/bot-workspace", get(bot_workspace))
        .route("/bot-workspace/release-lease", post(release_lease))
        .route("/sessions/{id}/todo", get(todo).put(update_todo))
        .route("/sessions/{id}/plans", get(plans))
        .route("/sessions/{id}/release-workspace", post(release_workspace))
        .route("/runs/{id}", get(run))
        .route("/runs/{id}/trace", get(trace))
        .route("/runs/{id}/events", get(events))
        .route("/runs/{id}/steer", post(steer))
        .route("/runs/{id}/cancel", post(cancel))
        .route("/runs/{id}/reconcile", post(reconcile))
        .route("/runs/{id}/resolve", post(resolve_operation))
        .route("/runs/{id}/approvals", get(approvals))
        .route("/approvals/{id}/resolve", post(resolve))
        .merge(crate::skills::project_router())
}

#[derive(Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct MarkSessionRead {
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
#[utoipa::path(get,path="/api/v2/projects/{project_id}/sessions/read-state",params(("project_id"=Uuid,Path),Page),responses((status=200,body=[SessionReadState])),security(("bearer"=[])))]
pub async fn read_state(
    State(state): State<AppState>,
    principal: Principal,
    Query(page): Query<Page>,
) -> ApiResult<Json<Vec<SessionReadState>>> {
    let mut tx = principal.transaction(&state).await?;
    let rows=sqlx::query("SELECT s.id,COALESCE(r.position,0) AS read_position,COALESCE(h.position,0) AS head FROM sessions s LEFT JOIN session_reads r ON r.project_id=s.project_id AND r.session_id=s.id AND r.user_id=$2 LEFT JOIN realtime_heads h ON h.project_id=s.project_id AND h.stream='session' AND h.resource_id=s.id WHERE s.project_id=$1 AND ($3::uuid IS NULL OR (s.created_at,s.id)<(SELECT created_at,id FROM sessions WHERE project_id=$1 AND id=$3)) ORDER BY s.created_at DESC,s.id DESC LIMIT $4")
        .bind(principal.project_id).bind(principal.user_id).bind(page.uuid()?).bind(page.limit(100)).fetch_all(&mut *tx).await?;
    Ok(Json(
        rows.iter()
            .map(|row| {
                Ok(read_view(
                    row.try_get("id")?,
                    row.try_get("read_position")?,
                    row.try_get("head")?,
                ))
            })
            .collect::<Result<_, sqlx::Error>>()?,
    ))
}
#[utoipa::path(get,path="/api/v2/projects/{project_id}/sessions/{id}/read",params(("project_id"=Uuid,Path),("id"=Uuid,Path)),responses((status=200,body=SessionReadState)),security(("bearer"=[])))]
pub async fn read_session(
    State(state): State<AppState>,
    principal: Principal,
    Path(ProjectResource { id, .. }): Path<ProjectResource>,
) -> ApiResult<Json<SessionReadState>> {
    let mut tx = principal.transaction(&state).await?;
    let row=sqlx::query("SELECT s.id,COALESCE(r.position,0) AS read_position,COALESCE(h.position,0) AS head FROM sessions s LEFT JOIN session_reads r ON r.project_id=s.project_id AND r.session_id=s.id AND r.user_id=$3 LEFT JOIN realtime_heads h ON h.project_id=s.project_id AND h.stream='session' AND h.resource_id=s.id WHERE s.project_id=$1 AND s.id=$2")
        .bind(principal.project_id).bind(id).bind(principal.user_id).fetch_optional(&mut *tx).await?.ok_or_else(ApiError::not_found)?;
    Ok(Json(read_view(
        id,
        row.try_get("read_position")?,
        row.try_get("head")?,
    )))
}
#[utoipa::path(post,path="/api/v2/projects/{project_id}/sessions/{id}/read",params(("project_id"=Uuid,Path),("id"=Uuid,Path)),request_body=MarkSessionRead,responses((status=200,body=SessionReadState)),security(("bearer"=[])))]
pub async fn mark_session_read(
    State(state): State<AppState>,
    principal: Principal,
    Path(ProjectResource { id, .. }): Path<ProjectResource>,
    Json(input): Json<MarkSessionRead>,
) -> ApiResult<Json<SessionReadState>> {
    if input.position.is_empty()
        || input.position.len() > 19
        || !input.position.bytes().all(|b| b.is_ascii_digit())
    {
        return Err(ApiError::bad(
            "position must be a nonnegative decimal i64 string",
        ));
    }
    let position: i64 = input
        .position
        .parse()
        .map_err(|_| ApiError::bad("position exceeds i64 range"))?;
    let mut tx = principal.transaction(&state).await?;
    sqlx::query("SELECT id FROM sessions WHERE project_id=$1 AND id=$2")
        .bind(principal.project_id)
        .bind(id)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(ApiError::not_found)?;
    let head = crate::realtime::head(&mut tx, principal.project_id, "session", id)
        .await
        .map_err(|_| ApiError::unavailable("could not read session position"))?;
    if position > head {
        return Err(ApiError::bad(
            "read position cannot exceed the committed session head",
        ));
    }
    let advanced:Option<i64>=sqlx::query_scalar("INSERT INTO session_reads(project_id,user_id,session_id,position) VALUES($1,$2,$3,$4) ON CONFLICT(project_id,user_id,session_id) DO UPDATE SET position=EXCLUDED.position,updated_at=clock_timestamp() WHERE session_reads.position<EXCLUDED.position RETURNING position")
        .bind(principal.project_id).bind(principal.user_id).bind(id).bind(position).fetch_optional(&mut *tx).await?;
    let actual = if let Some(actual) = advanced {
        actual
    } else {
        sqlx::query_scalar(
            "SELECT position FROM session_reads WHERE project_id=$1 AND user_id=$2 AND session_id=$3",
        )
        .bind(principal.project_id)
        .bind(principal.user_id)
        .bind(id)
        .fetch_one(&mut *tx)
        .await?
    };
    tx.commit().await?;
    Ok(Json(read_view(id, actual, head)))
}
