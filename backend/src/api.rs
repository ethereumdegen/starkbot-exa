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
        Html, IntoResponse, Response, Sse,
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
fn validate_input(input: &Input) -> ApiResult<()> {
    if input.message.trim().is_empty() || input.message.len() > 32_768 {
        Err(ApiError::bad("message must contain 1..32768 bytes"))
    } else {
        Ok(())
    }
}
fn dependencies(state: &AppState, provider: &str, model: &str) -> ApiResult<()> {
    state.pool()?;
    state
        .config
        .provider(provider, model)
        .map_err(|e| ApiError::unavailable(e.to_string()))?;
    if state.buildr.is_none() {
        return Err(ApiError::unavailable("Buildr client is not configured"));
    }
    Ok(())
}
pub async fn owned_session(state: &AppState, owner: &str, id: Uuid) -> ApiResult<Session> {
    let row = sqlx::query("SELECT * FROM sessions WHERE id=$1 AND owner=$2")
        .bind(id)
        .bind(owner)
        .fetch_optional(state.pool()?)
        .await?
        .ok_or_else(ApiError::not_found)?;
    Ok(store::session(&row)?)
}
pub async fn owned_run(state: &AppState, owner: &str, id: Uuid) -> ApiResult<Run> {
    let row = sqlx::query("SELECT * FROM runs WHERE id=$1 AND owner=$2")
        .bind(id)
        .bind(owner)
        .fetch_optional(state.pool()?)
        .await?
        .ok_or_else(ApiError::not_found)?;
    Ok(store::run(&row)?)
}

#[utoipa::path(post,path="/api/v1/sessions",request_body=CreateSession,responses((status=201,body=Session),(status=503,body=ErrorBody)),security(("bearer"=[])))]
pub async fn create_session(
    State(state): State<AppState>,
    principal: Principal,
    Json(input): Json<CreateSession>,
) -> ApiResult<(StatusCode, Json<Session>)> {
    principal.control()?;
    let parts: Vec<&str> = input.repo.split('/').collect();
    if input.repo.len() > 200
        || parts.len() != 2
        || parts.iter().any(|part| {
            part.is_empty()
                || *part == "."
                || *part == ".."
                || !part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        })
    {
        return Err(ApiError::bad("repo must be owner/repository"));
    }
    if !matches!(input.provider.as_str(), "openai" | "anthropic") {
        return Err(ApiError::bad("provider must be openai or anthropic"));
    }
    if input.model.is_empty()
        || input.model.len() > 128
        || !input
            .model
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':' | '/'))
    {
        return Err(ApiError::bad(
            "model must contain 1..128 provider model identifier characters",
        ));
    }
    if input.branch.as_ref().is_some_and(|b| {
        b.is_empty()
            || b.len() > 128
            || b.starts_with('-')
            || b.contains("..")
            || b.chars()
                .any(|c| !c.is_ascii_alphanumeric() && !matches!(c, '-' | '_' | '.' | '/'))
    }) {
        return Err(ApiError::bad("invalid branch name"));
    }
    dependencies(&state, &input.provider, &input.model)?;
    if let Some(id) = input.workspace_id {
        state
            .buildr
            .as_ref()
            .ok_or_else(|| ApiError::unavailable("Buildr not configured"))?
            .verify_workspace(id, &input.repo)
            .await
            .map_err(|e| {
                ApiError::new(
                    StatusCode::BAD_GATEWAY,
                    "workspace_verification_failed",
                    store::redact_text(&e.to_string(), &state.config),
                )
            })?;
    }
    let row=sqlx::query("INSERT INTO sessions(id,owner,repo,provider,model,workspace_id,branch,policy,context) VALUES($1,$2,$3,$4,$5,$6,$7,$8,'[]') RETURNING *")
        .bind(Uuid::new_v4()).bind(&principal.owner).bind(input.repo).bind(input.provider).bind(input.model).bind(input.workspace_id).bind(input.branch).bind(serde_json::to_value(input.policy)?).fetch_one(state.pool()?).await?;
    Ok((StatusCode::CREATED, Json(store::session(&row)?)))
}
#[utoipa::path(get,path="/api/v1/sessions",params(Page),responses((status=200,body=[Session])),security(("bearer"=[])))]
pub async fn sessions(
    State(state): State<AppState>,
    principal: Principal,
    Query(page): Query<Page>,
) -> ApiResult<Json<Vec<Session>>> {
    let rows=sqlx::query("SELECT * FROM sessions WHERE owner=$1 AND ($2::uuid IS NULL OR (created_at,id)>(SELECT created_at,id FROM sessions WHERE id=$2 AND owner=$1)) ORDER BY created_at,id LIMIT $3").bind(&principal.owner).bind(page.uuid()?).bind(page.limit(100)).fetch_all(state.pool()?).await?;
    Ok(Json(
        rows.iter().map(store::session).collect::<Result<_, _>>()?,
    ))
}
#[utoipa::path(get,path="/api/v1/sessions/{id}",params(("id"=Uuid,Path)),responses((status=200,body=Session)),security(("bearer"=[])))]
pub async fn session(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<Session>> {
    Ok(Json(owned_session(&state, &principal.owner, id).await?))
}
#[utoipa::path(get,path="/api/v1/sessions/{id}/runs",params(("id"=Uuid,Path),Page),responses((status=200,body=[Run])),security(("bearer"=[])))]
pub async fn session_runs(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<Uuid>,
    Query(page): Query<Page>,
) -> ApiResult<Json<Vec<Run>>> {
    owned_session(&state, &principal.owner, id).await?;
    let rows=sqlx::query("SELECT * FROM runs WHERE session_id=$1 AND owner=$2 AND ($3::uuid IS NULL OR (created_at,id)>(SELECT created_at,id FROM runs WHERE id=$3 AND session_id=$1 AND owner=$2)) ORDER BY created_at,id LIMIT $4").bind(id).bind(&principal.owner).bind(page.uuid()?).bind(page.limit(100)).fetch_all(state.pool()?).await?;
    Ok(Json(rows.iter().map(store::run).collect::<Result<_, _>>()?))
}
#[utoipa::path(get,path="/api/v1/sessions/{id}/messages",params(("id"=Uuid,Path),Page),responses((status=200,body=[Message])),security(("bearer"=[])))]
pub async fn messages(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<Uuid>,
    Query(page): Query<Page>,
) -> ApiResult<Response> {
    owned_session(&state, &principal.owner, id).await?;
    let rows = sqlx::query(
        "SELECT id,message FROM messages WHERE session_id=$1 AND id>$2 ORDER BY id LIMIT $3",
    )
    .bind(id)
    .bind(page.cursor()?)
    .bind(page.limit(100))
    .fetch_all(state.pool()?)
    .await?;
    let mut headers = HeaderMap::new();
    if let Some(last) = rows.last() {
        let cursor = last.try_get::<i64, _>("id")?.to_string();
        headers.insert(
            "x-next-cursor",
            HeaderValue::from_str(&cursor).map_err(|_| ApiError::bad("invalid cursor"))?,
        );
    }
    let messages: Vec<Message> = rows
        .iter()
        .map(|row| -> ApiResult<Message> {
            let message: Message = serde_json::from_value(row.try_get("message")?)?;
            Ok(store::sanitize_message(&message, &state.config))
        })
        .collect::<Result<_, _>>()?;
    Ok((headers, Json(messages)).into_response())
}
#[utoipa::path(post,path="/api/v1/sessions/{id}/messages",params(("id"=Uuid,Path)),request_body=Input,responses((status=202,body=Accepted),(status=409,body=ErrorBody)),security(("bearer"=[])))]
pub async fn send(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<Uuid>,
    Json(input): Json<Input>,
) -> ApiResult<(StatusCode, Json<Accepted>)> {
    principal.control()?;
    validate_input(&input)?;
    if state.shutdown.is_cancelled() {
        return Err(ApiError::unavailable("server is draining"));
    }
    let session = owned_session(&state, &principal.owner, id).await?;
    dependencies(&state, &session.provider, &session.model)?;
    let mut tx = state.pool()?.begin().await?;
    sqlx::query("SELECT id FROM sessions WHERE id=$1 AND owner=$2 FOR UPDATE")
        .bind(id)
        .bind(&principal.owner)
        .fetch_one(&mut *tx)
        .await?;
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
    let run_id = Uuid::new_v4();
    sqlx::query("INSERT INTO runs(id,session_id,owner,status) VALUES($1,$2,$3,'queued')")
        .bind(run_id)
        .bind(id)
        .bind(&principal.owner)
        .execute(&mut *tx)
        .await?;
    let message = serde_json::to_value(Message::text(
        "user",
        store::redact_text(&input.message, &state.config),
    ))?;
    sqlx::query("INSERT INTO messages(session_id,run_id,message) VALUES($1,$2,$3)")
        .bind(id)
        .bind(run_id)
        .bind(&message)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE sessions SET context=COALESCE(context,'[]'::jsonb)||$2::jsonb WHERE id=$1")
        .bind(id)
        .bind(json!([message.clone()]))
        .execute(&mut *tx)
        .await?;
    store::append_event(&mut tx, run_id, "message", json!({"message":message}))
        .await
        .map_err(|_| ApiError::unavailable("could not persist accepted message"))?;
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
#[utoipa::path(get,path="/api/v1/runs/{id}",params(("id"=Uuid,Path)),responses((status=200,body=Run)),security(("bearer"=[])))]
pub async fn run(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<Run>> {
    Ok(Json(owned_run(&state, &principal.owner, id).await?))
}
#[utoipa::path(get,path="/api/v1/runs/{id}/trace",params(("id"=Uuid,Path),Page),responses((status=200,body=[Event])),security(("bearer"=[])))]
pub async fn trace(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<Uuid>,
    Query(page): Query<Page>,
) -> ApiResult<Json<Vec<Event>>> {
    owned_run(&state, &principal.owner, id).await?;
    Ok(Json(
        store::events(state.pool()?, id, page.cursor()?, page.limit(1000)).await?,
    ))
}
#[utoipa::path(get,path="/api/v1/runs/{id}/events",params(("id"=Uuid,Path),Page),responses((status=200,description="Persistent SSE. data is Event JSON; id is the event cursor. Stops after terminal/awaiting_input replay.")),security(("bearer"=[])))]
pub async fn events(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<Uuid>,
    Query(page): Query<Page>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    owned_run(&state, &principal.owner, id).await?;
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
    let hash = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .map(crate::auth::key_hash)
        .ok_or_else(|| ApiError::bad("missing authorization"))?;
    let stream = async_stream::stream! {
        loop {
            // Revalidate revocation on every bounded poll rather than granting a permanent stream capability.
            let valid=sqlx::query_scalar::<_,bool>("SELECT EXISTS(SELECT 1 FROM api_keys WHERE key_hash=$1 AND owner=$2 AND revoked_at IS NULL)").bind(&hash).bind(&principal.owner).fetch_one(&pool).await;
            if !valid.unwrap_or(false) {break;}
            let batch=match store::events(&pool,id,after,100).await {Ok(batch)=>batch,Err(_)=>break};
            let empty=batch.is_empty();
            for event in batch {after=event.id;if let Ok(data)=serde_json::to_string(&event) {yield Ok::<_,Infallible>(SseEvent::default().id(event.id.to_string()).event(event.kind).data(data));}}
            if empty {
                let status=sqlx::query("SELECT status,EXISTS(SELECT 1 FROM events WHERE run_id=$1 AND id>$3) AS remaining FROM runs WHERE id=$1 AND owner=$2").bind(id).bind(&principal.owner).bind(after).fetch_optional(&pool).await;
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
#[utoipa::path(post,path="/api/v1/runs/{id}/steer",params(("id"=Uuid,Path)),request_body=Input,responses((status=202,body=Run)),security(("bearer"=[])))]
pub async fn steer(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<Uuid>,
    Json(input): Json<Input>,
) -> ApiResult<(StatusCode, Json<Run>)> {
    principal.control()?;
    validate_input(&input)?;
    let mut tx = state.pool()?.begin().await?;
    let row = sqlx::query("SELECT * FROM runs WHERE id=$1 AND owner=$2 FOR UPDATE")
        .bind(id)
        .bind(&principal.owner)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(ApiError::not_found)?;
    let mut run = store::run(&row)?;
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
    sqlx::query("INSERT INTO steering(run_id,message) VALUES($1,$2)")
        .bind(id)
        .bind(store::redact_text(&input.message, &state.config))
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    state.wake.notify_one();
    Ok((StatusCode::ACCEPTED, Json(run)))
}
#[utoipa::path(post,path="/api/v1/runs/{id}/cancel",params(("id"=Uuid,Path)),responses((status=200,body=Run)),security(("bearer"=[])))]
pub async fn cancel(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<Run>> {
    principal.control()?;
    let mut tx = state.pool()?.begin().await?;
    let row = sqlx::query("SELECT * FROM runs WHERE id=$1 AND owner=$2 FOR UPDATE")
        .bind(id)
        .bind(&principal.owner)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(ApiError::not_found)?;
    let current = store::run(&row)?;
    if !current.status.terminal() {
        sqlx::query("UPDATE runs SET cancel_requested=true,status=CASE WHEN status IN ('queued','awaiting_input') THEN 'cancelled' ELSE status END WHERE id=$1").bind(id).execute(&mut *tx).await?;
        store::append_event(&mut tx,id,"cancel_requested",json!({"message":"Provider/new tool execution will stop; existing remote jobs may still be running","remote_job":current.remote_job})).await.map_err(|_|ApiError::unavailable("could not persist cancellation"))?;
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
#[utoipa::path(get,path="/api/v1/runs/{id}/approvals",params(("id"=Uuid,Path),Page),responses((status=200,body=[Approval])),security(("bearer"=[])))]
pub async fn approvals(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<Uuid>,
    Query(page): Query<Page>,
) -> ApiResult<Json<Vec<Approval>>> {
    owned_run(&state, &principal.owner, id).await?;
    let rows=sqlx::query("SELECT * FROM approvals WHERE run_id=$1 AND ($2::uuid IS NULL OR (created_at,id)>(SELECT created_at,id FROM approvals WHERE id=$2 AND run_id=$1)) ORDER BY created_at,id LIMIT $3").bind(id).bind(page.uuid()?).bind(page.limit(100)).fetch_all(state.pool()?).await?;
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
            tool_call: safe_call,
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
#[utoipa::path(post,path="/api/v1/approvals/{id}/resolve",params(("id"=Uuid,Path)),request_body=ResolveApproval,responses((status=200,body=Run),(status=409,body=ErrorBody)),security(("bearer"=[])))]
pub async fn resolve(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<Uuid>,
    Json(input): Json<ResolveApproval>,
) -> ApiResult<Json<Run>> {
    principal.control()?;
    let mut tx = state.pool()?.begin().await?;
    // Lock run first, matching cancel/steer. No database transaction is ever held over network I/O.
    let run_id:Uuid=sqlx::query_scalar("SELECT a.run_id FROM approvals a JOIN runs r ON r.id=a.run_id WHERE a.id=$1 AND r.owner=$2").bind(id).bind(&principal.owner).fetch_optional(&mut *tx).await?.ok_or_else(ApiError::not_found)?;
    let row = sqlx::query("SELECT * FROM runs WHERE id=$1 AND owner=$2 FOR UPDATE")
        .bind(run_id)
        .bind(&principal.owner)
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
    let session_row = sqlx::query("SELECT * FROM sessions WHERE id=$1 AND owner=$2 FOR UPDATE")
        .bind(run.session_id)
        .bind(&principal.owner)
        .fetch_one(&mut *tx)
        .await?;
    let session = store::session(&session_row)?;
    let binding = json!({"session_id":session.id,"repo":session.repo,"workspace_id":session.workspace_id,"branch":session.branch});
    let call: ToolCall = serde_json::from_value(approval.try_get("tool_call")?)?;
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
    let status = if expired {
        "expired"
    } else if approved {
        "approved"
    } else {
        "denied"
    };
    sqlx::query("UPDATE approvals SET status=$2 WHERE id=$1")
        .bind(id)
        .bind(status)
        .execute(&mut *tx)
        .await?;
    if !approved {
        let result = ToolResult::error(if expired {
            "Exact-action approval expired; action was not executed"
        } else {
            "Owner denied this exact action; action was not executed"
        });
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
        json!({"approval_id":id,"status":status}),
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
#[utoipa::path(get,path="/api/v1/sessions/{id}/diff",params(("id"=Uuid,Path)),responses((status=200,description="Read-only Buildr git diff ToolResult")),security(("bearer"=[])))]
pub async fn diff(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<Value>> {
    let session = owned_session(&state, &principal.owner, id).await?;
    let workspace = session
        .workspace_id
        .ok_or_else(|| ApiError::conflict("session has no bound workspace"))?;
    let client = state
        .buildr
        .as_ref()
        .ok_or_else(|| ApiError::unavailable("Buildr not configured"))?;
    client
        .verify_workspace(workspace, &session.repo)
        .await
        .map_err(|e| {
            ApiError::new(
                StatusCode::BAD_GATEWAY,
                "workspace_verification_failed",
                store::redact_text(&e.to_string(), &state.config),
            )
        })?;
    let context = ToolContext {
        session_id: session.id,
        run_id: Uuid::nil(),
        repo: session.repo,
        workspace_id: Some(workspace),
        branch: session.branch,
    };
    let value = state
        .executor
        .as_ref()
        .ok_or_else(|| ApiError::unavailable("Buildr not configured"))?
        .diff(&context)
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
pub async fn index() -> Html<&'static str> {
    Html(include_str!("../static/index.html"))
}
pub async fn docs() -> Html<&'static str> {
    Html(
        r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width"><title>starkbot-exa API</title><style>body{font:16px system-ui;max-width:980px;margin:3rem auto;padding:0 1rem;line-height:1.5}code,pre{background:#eee;padding:.2rem}td,th{text-align:left;padding:.5rem;border-bottom:1px solid #ddd}</style></head><body>
<h1>starkbot-exa API</h1><p><a href="/api/v1/openapi.json">Generated OpenAPI document</a> · <a href="/">Desktop client</a></p>
<h2>Authentication</h2><p>Send <code>Authorization: Bearer sbe_…</code>; never put keys in URLs. Keys are generated out-of-band by <code>admin-key create --name NAME --scope admin</code> using <code>DATABASE_URL</code>, printed once, and stored as SHA-256 hashes. There is no default key. <code>read</code> views owned history and diffs; <code>control</code> and <code>admin</code> also submit commands. Revoked keys cannot reconnect or keep polling an event stream. No permissive cross-origin access is enabled.</p>
<h2>Lifecycle routes</h2><p>Paths below are relative to <code>/api/v1</code>. JSON errors have <code>{error:{code,message}}</code>. Command acceptance is not completion.</p>
<table><thead><tr><th>Method</th><th>Path</th><th>Response</th></tr></thead><tbody>
<tr><td>POST / GET</td><td>/sessions</td><td>Session / Session[]</td></tr>
<tr><td>GET</td><td>/sessions/{id}</td><td>Session</td></tr>
<tr><td>POST / GET</td><td>/sessions/{id}/messages</td><td>202 Accepted IDs / Message[]</td></tr>
<tr><td>GET</td><td>/sessions/{id}/runs</td><td>Run[]</td></tr>
<tr><td>GET</td><td>/sessions/{id}/diff</td><td>Read-only remote ToolResult</td></tr>
<tr><td>POST</td><td>/sessions/{id}/release-workspace</td><td>Session with workspace_id null; no remote deletion</td></tr>
<tr><td>GET</td><td>/runs/{id}</td><td>Run including usage and remote job disposition</td></tr>
<tr><td>GET</td><td>/runs/{id}/events</td><td>Authenticated persistent SSE</td></tr>
<tr><td>GET</td><td>/runs/{id}/trace</td><td>Event[]</td></tr>
<tr><td>POST</td><td>/runs/{id}/steer</td><td>202 Run; body {message}</td></tr>
<tr><td>POST</td><td>/runs/{id}/cancel</td><td>Run; stops new work, not a remote process kill</td></tr>
<tr><td>POST</td><td>/runs/{id}/reconcile</td><td>Run; independently observe known jobs, never automatically resume</td></tr>
<tr><td>GET</td><td>/runs/{id}/approvals</td><td>Approval[]</td></tr>
<tr><td>POST</td><td>/approvals/{id}/resolve</td><td>Same Run; body {approved:true/false}</td></tr>
</tbody></table>
<h2>Approval and recovery semantics</h2><p>One active root run globally and one active run per session. A session awaiting approval rejects another user message. Resolve the exact action to resume that same run. Approvals bind the full arguments, repository, branch and workspace and expire after 30 minutes; denial or expiry records a real error result without dispatching. Shell policy is broad: it authorizes arbitrary code and network access inside the remote workspace. It never authorizes execution on the control plane.</p>
<p>Known detached job IDs are checkpointed immediately and recovered by polling, never relaunching. A paused known-job observation or resolved dependency can be resumed by steering the same run when no approval remains pending. An unknown mutating outcome cannot be replayed. Cancelling or failing a run pairs unfinished assistant calls with truthful interrupted results; old side effects are never silently adopted into another journal. A remote job may still run after local cancellation. Unresolved effects block new input, new tools and workspace release even when the root run is terminal.</p>
<p>Use <code>POST /runs/{id}/reconcile</code> on a paused or terminal run to independently inspect saved known jobs. An explicit <code>disposition: process_exited</code> with a terminal state and exit code from 0 through 255 proves completion. A failed/complete <code>not_started</code> state with null exit code proves no command launched, without inventing an exit. Either clears process uncertainty. A stopped/indeterminate tracker, legacy numeric exit or unknown-ID mutation remains blocked. Reconciliation preserves original transcript evidence and never requeues; steer the same awaiting-input run after successful reconciliation. Unknown-ID operations require real external investigation.</p>
<p>Workspace ownership and repository identity are verified remotely before binding; database bindings are exclusive. Releasing a workspace requires all runs terminal and no unresolved remote effects, then clears only the local binding with an audit record. It neither deletes nor alters the remote machine or repository.</p>
<h2>Replay and bounds</h2><p>SSE <code>data</code> is a complete Event object; <code>id</code> is its durable numeric cursor. Reconnect with <code>Last-Event-ID</code> or <code>?after=</code>, and deduplicate by ID. Streams stop after replaying terminal or awaiting-input state; disconnecting does not cancel a run. List routes return arrays with <code>?limit=100&amp;after=</code> UUID cursors. Messages use numeric cursors and return <code>X-Next-Cursor</code>; traces use event IDs with maximum limit 1000. Provider text is batched, secrets are redacted, events are output-bounded, and full durable messages are stored separately from compacted model context.</p>
<h2>Configuration and readiness</h2><p><code>web</code> binds <code>HOST</code> (default 0.0.0.0) and <code>PORT</code> (8080). Apply <code>migrate</code> first. Configure <code>DATABASE_URL</code>, <code>BUILDR_API_KEY</code>, and at least one of <code>OPENAI_API_KEY</code> / <code>ANTHROPIC_API_KEY</code>. Optional origins are <code>BUILDR_BASE_URL</code>, <code>OPENAI_BASE_URL</code>, and <code>ANTHROPIC_BASE_URL</code>. Missing dependencies produce 503, not fake persistence or local tool fallbacks. <code>/health/live</code> needs no credentials. <code>/health/ready</code> verifies configuration and database/schema availability; it explicitly does not certify upstream authentication, billing, quota or real build capacity.</p>
</body></html>"#,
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

#[utoipa::path(post,path="/api/v1/sessions/{id}/release-workspace",params(("id"=Uuid,Path)),responses((status=200,body=Session),(status=409,body=ErrorBody)),security(("bearer"=[])))]
pub async fn release_workspace(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<Session>> {
    principal.control()?;
    let mut tx = state.pool()?.begin().await?;
    let row = sqlx::query("SELECT * FROM sessions WHERE id=$1 AND owner=$2 FOR UPDATE")
        .bind(id)
        .bind(&principal.owner)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(ApiError::not_found)?;
    let session = store::session(&row)?;
    let active:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM runs WHERE session_id=$1 AND status IN ('queued','running','awaiting_input'))").bind(id).fetch_one(&mut *tx).await?;
    if active {
        return Err(ApiError::conflict(
            "workspace cannot be released while any run is queued, running, or awaiting input",
        ));
    }
    if store::has_unresolved(&mut *tx, id, None, None)
        .await
        .map_err(|_| ApiError::unavailable("could not inspect unresolved remote processes"))?
    {
        return Err(ApiError::conflict(
            "workspace has unresolved remote effects; reconcile known jobs before release",
        ));
    }
    sqlx::query("INSERT INTO audit_log(owner,action,resource_id,data) VALUES($1,'workspace_released',$2,$3)").bind(&principal.owner).bind(id).bind(json!({"workspace_id":session.workspace_id,"repo":session.repo})).execute(&mut *tx).await?;
    let row = sqlx::query("UPDATE sessions SET workspace_id=NULL WHERE id=$1 RETURNING *")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Json(store::session(&row)?))
}

#[utoipa::path(post,path="/api/v1/runs/{id}/reconcile",params(("id"=Uuid,Path)),responses((status=200,body=Run),(status=409,body=ErrorBody),(status=503,body=ErrorBody)),security(("bearer"=[])))]
pub async fn reconcile(
    State(state): State<AppState>,
    principal: Principal,
    Path(id): Path<Uuid>,
) -> ApiResult<Json<Run>> {
    principal.control()?;
    let run = owned_run(&state, &principal.owner, id).await?;
    if matches!(run.status, RunStatus::Running | RunStatus::Queued) {
        return Err(ApiError::conflict(
            "pause or cancel the run before reconciling remote jobs",
        ));
    }
    let session = owned_session(&state, &principal.owner, run.session_id).await?;
    let rows=sqlx::query("SELECT call_id,checkpoint,result FROM tool_invocations WHERE run_id=$1 AND (state IN ('started','indeterminate') OR COALESCE(result->>'disposition','') NOT IN ('','remote_finished','remote_not_started','cancelled_before_dispatch','blocked_dependency')) AND (checkpoint->>'job_id' IS NOT NULL OR checkpoint#>>'{result,remote_job_id}' IS NOT NULL OR result->>'remote_job_id' IS NOT NULL) ORDER BY call_id LIMIT 1024").bind(id).fetch_all(state.pool()?).await?;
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
            .verify_workspace(workspace, &session.repo)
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
    let mut tx = state.pool()?.begin().await?;
    let current = sqlx::query("SELECT * FROM runs WHERE id=$1 AND owner=$2 FOR UPDATE")
        .bind(id)
        .bind(&principal.owner)
        .fetch_one(&mut *tx)
        .await?;
    let current = store::run(&current)?;
    if matches!(current.status, RunStatus::Running | RunStatus::Queued) {
        return Err(ApiError::conflict(
            "run resumed while remote evidence was being collected; retry after it pauses",
        ));
    }
    let session_row = sqlx::query(
        "SELECT workspace_id,context FROM sessions WHERE id=$1 AND owner=$2 FOR UPDATE",
    )
    .bind(session.id)
    .bind(&principal.owner)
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
    let remaining = store::has_unresolved(&mut *tx, session.id, None, None)
        .await
        .map_err(|_| ApiError::unavailable("could not inspect remaining process uncertainty"))?;
    let audit = json!({"resolved_call_ids":resolved,"remaining_uncertainty":remaining,"automatically_resumed":false});
    sqlx::query("INSERT INTO audit_log(owner,action,resource_id,data) VALUES($1,'remote_jobs_reconciled',$2,$3)").bind(&principal.owner).bind(id).bind(&audit).execute(&mut *tx).await?;
    store::append_event(&mut tx, id, "reconciliation", audit)
        .await
        .map_err(|_| ApiError::unavailable("could not persist reconciliation summary"))?;
    let row = sqlx::query("SELECT * FROM runs WHERE id=$1")
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Json(store::run(&row)?))
}
