use crate::{
    AppState,
    prompts::PROMPTS,
    runtime::configured_runtime,
    store::{self, Fence},
};
use anyhow::Result;
use serde_json::json;
use sqlx::Row;
use starkbot_agent::AgentConfig;
use starkbot_core::{Permission, RunStatus, SessionMode};
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub fn start(state: AppState) {
    tokio::spawn(async move {
        loop {
            if state.shutdown.is_cancelled() {
                break;
            }
            match claim(&state).await {
                Ok(Some((session, fence))) => {
                    if let Err(error) = drive(state.clone(), session, fence).await {
                        tracing::warn!(error=%store::redact_text(&error.to_string(),&state.config),"run worker stopped");
                    }
                }
                Ok(None) => {}
                Err(error) => tracing::warn!(error=%error,"scheduler cannot claim run"),
            }
            tokio::select! { _=state.shutdown.cancelled()=>break,_=state.wake.notified()=>{},_=tokio::time::sleep(Duration::from_millis(500))=>{} }
        }
        state.scheduler_done.cancel();
    });
}
pub(crate) async fn claim(state: &AppState) -> Result<Option<(starkbot_core::Session, Fence)>> {
    let Some(pool) = &state.db else {
        return Ok(None);
    };
    // Queue promotion and claim each touch exactly one tenant per transaction.
    // The session row/active-run index serialize concurrent promotions across replicas.
    let mut promotion = pool.begin().await?;
    promote_input(&mut promotion).await?;
    promotion.commit().await?;
    let mut tx = pool.begin().await?;
    let lease=sqlx::query("SELECT token,expires_at<clock_timestamp() AS available FROM scheduler_lease WHERE singleton FOR UPDATE SKIP LOCKED").fetch_optional(&mut *tx).await?;
    let Some(lease) = lease else { return Ok(None) };
    if !lease.try_get::<bool, _>("available")? {
        return Ok(None);
    }
    let selected = sqlx::query("SELECT * FROM starkbot_next_run()")
        .fetch_optional(&mut *tx)
        .await?;
    let Some(selected) = selected else {
        tx.commit().await?;
        return Ok(None);
    };
    let id: Uuid = selected.try_get("id")?;
    let project_id: Uuid = selected.try_get("project_id")?;
    sqlx::query("SELECT set_config('app.project_id',$1,true)")
        .bind(project_id.to_string())
        .execute(&mut *tx)
        .await?;
    let current = sqlx::query(
        "SELECT status,session_id,fence FROM runs WHERE id=$1 AND project_id=$2 FOR UPDATE",
    )
    .bind(id)
    .bind(project_id)
    .fetch_one(&mut *tx)
    .await?;
    if !matches!(
        current.try_get::<String, _>("status")?.as_str(),
        "queued" | "running"
    ) {
        tx.commit().await?;
        return Ok(None);
    }
    // Explicit per-workspace guard (starkbot_next_run already skips such runs): never
    // admit a second running run into a workspace shared by a bot's sessions.
    let workspace: Option<Uuid> = sqlx::query_scalar("SELECT workspace_id FROM sessions WHERE id=$1")
        .bind(current.try_get::<Uuid, _>("session_id")?)
        .fetch_one(&mut *tx)
        .await?;
    if let Some(workspace) = workspace
        && store::workspace_busy(&mut tx, workspace, id).await?
    {
        tx.commit().await?;
        return Ok(None);
    }
    sqlx::query("INSERT INTO agent_queue_fairness(project_id,served_at) VALUES($1,clock_timestamp()) ON CONFLICT(project_id) DO UPDATE SET served_at=EXCLUDED.served_at")
        .bind(project_id).execute(&mut *tx).await?;
    if !store::run_authorized(&mut tx, id).await? {
        sqlx::query("UPDATE runs SET status='cancelled',cancel_requested=true,error='Initiating authority or integration revoked before claim' WHERE id=$1").bind(id).execute(&mut *tx).await?;
        store::repair_terminal_tools(&mut tx, current.try_get("session_id")?).await?;
        store::append_event(
            &mut tx,
            id,
            "run_end",
            json!({"status":"cancelled","reason":"authority_revoked"}),
        )
        .await?;
        tx.commit().await?;
        return Ok(None);
    }
    if current.try_get::<i64, _>("fence")? == 0 {
        // The audit message is accepted at submission, but becomes executable only
        // at the first authorized claim. Recovery/resume retains a nonzero fence.
        let message: serde_json::Value = sqlx::query_scalar(
            "SELECT message FROM messages WHERE run_id=$1 AND message->>'role'='user' ORDER BY id LIMIT 1",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query("UPDATE sessions SET context=COALESCE(context,'[]'::jsonb)||jsonb_build_array($2::jsonb) WHERE id=$1")
            .bind(current.try_get::<Uuid, _>("session_id")?)
            .bind(message)
            .execute(&mut *tx)
            .await?;
    }
    let token = lease.try_get::<i64, _>("token")? + 1;
    let holder = Uuid::new_v4();
    sqlx::query("UPDATE scheduler_lease SET holder=$1,token=$2,run_id=$3,expires_at=clock_timestamp()+interval '30 seconds' WHERE singleton").bind(holder).bind(token).bind(id).execute(&mut *tx).await?;
    sqlx::query("UPDATE runs SET status='running',fence=$2 WHERE id=$1")
        .bind(id)
        .bind(token)
        .execute(&mut *tx)
        .await?;
    let row = sqlx::query("SELECT * FROM sessions WHERE id=$1")
        .bind(selected.try_get::<Uuid, _>("session_id")?)
        .fetch_one(&mut *tx)
        .await?;
    store::append_event(&mut tx, id, "run_start", json!({"fence":token})).await?;
    tx.commit().await?;
    Ok(Some((
        store::session(&row)?,
        Fence {
            pool: pool.clone(),
            project_id,
            run_id: id,
            holder,
            token,
        },
    )))
}
/// How long a run that exceeded its wall-clock limit gets to observe cancellation (tools
/// stop observing remote jobs promptly and report honestly) before the worker abandons it.
const RUN_STOP_GRACE: Duration = Duration::from_secs(30);

async fn drive(state: AppState, session: starkbot_core::Session, fence: Fence) -> Result<()> {
    // The limit counts from claim: it bounds how long this run holds the lease.
    let deadline = tokio::time::Instant::now()
        + Duration::from_secs(u64::try_from(state.config.max_run_secs).unwrap_or(u64::MAX));
    let mut over_budget = false;
    let configured = crate::integrations::state_for_run(&state, &session, fence.run_id).await;
    let configuration_error = configured.as_ref().err().map(|e| e.2.clone());
    let state = configured.unwrap_or(state);
    let runtime = configured_runtime(state.clone(), session.clone(), fence.clone());
    let cancel = CancellationToken::new();
    let heartbeat_stop = CancellationToken::new();
    let hb_state = state.clone();
    let hb_fence = fence.clone();
    let hb_cancel = cancel.clone();
    let hb_stop = heartbeat_stop.clone();
    let heartbeat = tokio::spawn(async move {
        let mut timer = tokio::time::interval(Duration::from_secs(2));
        loop {
            tokio::select! {
                _=hb_stop.cancelled()=>break,
                _=timer.tick()=> {
                    let renewal=tokio::time::timeout(Duration::from_secs(3),sqlx::query("UPDATE scheduler_lease SET expires_at=clock_timestamp()+interval '30 seconds' WHERE singleton AND holder=$1 AND token=$2 AND run_id=$3 AND expires_at>clock_timestamp()+interval '3 seconds'")
                        .bind(hb_fence.holder).bind(hb_fence.token).bind(hb_fence.run_id).execute(&hb_fence.pool)).await;
                    if !matches!(renewal,Ok(Ok(r)) if r.rows_affected()==1) {hb_cancel.cancel();break;}
                    let cancellation=async {
                        let mut tx=store::tenant_tx(&hb_fence.pool,hb_fence.project_id).await?;
                        let requested:bool=sqlx::query_scalar("SELECT cancel_requested FROM runs WHERE id=$1").bind(hb_fence.run_id).fetch_one(&mut *tx).await?;
                        Ok::<_,anyhow::Error>(requested || !store::run_authorized(&mut tx,hb_fence.run_id).await?)
                    };
                    match tokio::time::timeout(Duration::from_secs(3),cancellation).await {
                        Ok(Ok(true))=>hb_cancel.cancel(),Ok(Ok(false))=>{},_=>{hb_cancel.cancel();break;}
                    }
                    if hb_state.shutdown.is_cancelled() {hb_cancel.cancel();}
                }
            }
        }
    });
    let outcome = if let Some(error) = configuration_error {
        Err(anyhow::anyhow!(error))
    } else if let (Some(provider_name), Some(model)) =
        (session.provider.as_deref(), session.model.as_deref())
    {
        match state.config.provider(provider_name, model) {
            Ok(provider) => {
                let prepared = async {
                    let workspace = session.workspace_id.map_or_else(|| "none".into(), |id| id.to_string());
                    let base = PROMPTS.run_instructions(state.executor.is_some(), &workspace);
                    let tools = run_tools(&fence, state.executor.is_some(), session.mode).await?;
                    let plan = if session.mode == SessionMode::Plan { format!("\n{}", PROMPTS.plan_mode) } else { String::new() };
                    let skills = crate::skills::prompt_block(&state, &session).await?;
                    let skills = if skills.is_empty() { String::new() } else { format!("\n{skills}") };
                    Ok::<_, anyhow::Error>((format!("{base}{plan}{skills}"), tools))
                }
                .await;
                match prepared {
                    Ok((instructions, tools)) => {
                        let config = AgentConfig {
                            provider,
                            instructions,
                            max_turns: state.config.max_turns,
                            context_bytes: state.config.context_bytes,
                        };
                        let operation = starkbot_agent::run(&config, runtime.as_ref(), &tools, &cancel);
                        let (value, exceeded) = supervise(operation, &cancel, &state.shutdown, deadline, RUN_STOP_GRACE).await;
                        over_budget = exceeded;
                        value
                    }
                    Err(error) => Err(error),
                }
            }
            Err(error) => Err(error),
        }
    } else {
        Err(anyhow::anyhow!(
            "select a provider and model in this session before sending"
        ))
    };
    let outcome = match runtime.flush_text().await {
        Ok(()) => outcome,
        Err(error) => Err(error),
    };
    let finalization = if state.shutdown.is_cancelled() {
        Ok(())
    } else {
        finish(&state, session.id, &fence, outcome, over_budget).await
    };
    heartbeat_stop.cancel();
    let _ = heartbeat.await;
    // Shutdown leaves running work recoverable; uncertain in-flight mutations are inspected before replay.
    if state.shutdown.is_cancelled() {
        let _=sqlx::query("UPDATE scheduler_lease SET expires_at=clock_timestamp(),holder=NULL WHERE singleton AND holder=$1 AND token=$2").bind(fence.holder).bind(fence.token).execute(&fence.pool).await;
    }
    finalization
}

/// Await the agent loop, bounded by server shutdown and the run's wall-clock limit
/// (`STARKBOT_MAX_RUN_SECS`). Returns the outcome and whether the limit expired.
///
/// One deployment-wide scheduler lease admits one run at a time, and its holder renews it
/// for as long as the run lasts. Unbounded, a single project could hold it for a day
/// (a build/test poll may last 24h, plus slow model turns) and starve every other
/// project's queued runs. Per-project leases would mean redesigning the singleton lease,
/// every fence check built on it and the agent's one-root-run semaphore; a bounded hold
/// caps the stall instead, and the fair queue (`starkbot_next_run` serves the least
/// recently served project first) then hands the lease to the waiting projects.
pub(crate) async fn supervise(
    operation: impl Future<Output = Result<starkbot_agent::RunOutcome>>,
    cancel: &CancellationToken,
    shutdown: &CancellationToken,
    deadline: tokio::time::Instant,
    grace: Duration,
) -> (Result<starkbot_agent::RunOutcome>, bool) {
    tokio::pin!(operation);
    tokio::select! {
        biased;
        value = &mut operation => (value, false),
        _ = shutdown.cancelled() => {
            cancel.cancel();
            let _ = tokio::time::timeout(Duration::from_secs(20), &mut operation).await;
            (Err(anyhow::anyhow!("server shutting down; run will recover from durable state")), false)
        }
        _ = tokio::time::sleep_until(deadline) => {
            cancel.cancel();
            // Never wait unboundedly on work that ignores cancellation: that would keep the
            // lease (and this worker) busy again. Dropping it leaves interrupted tool calls
            // to the terminal repair, as on shutdown.
            let value = tokio::time::timeout(grace, &mut operation).await.unwrap_or_else(|_| {
                Err(anyhow::anyhow!("run did not stop within {}s of reaching its time limit", grace.as_secs()))
            });
            (value, true)
        }
    }
}

/// Record the run's outcome and release the scheduler lease in one fenced transaction.
/// The heartbeat keeps the lease renewed through the final commit; never finish work
/// using an expired token.
pub(crate) async fn finish(
    state: &AppState,
    session_id: Uuid,
    fence: &Fence,
    outcome: Result<starkbot_agent::RunOutcome>,
    over_budget: bool,
) -> Result<()> {
    let mut tx=fence.transaction().await?;
    let requested:bool=sqlx::query_scalar("SELECT cancel_requested FROM runs WHERE id=$1 FOR UPDATE").bind(fence.run_id).fetch_one(&mut *tx).await?;
    let (mut status,text,mut error)=match outcome {
        Ok(result)=>(if requested {RunStatus::Cancelled}else{result.status},result.final_text,result.error),
        Err(error)=>(if requested {RunStatus::Cancelled}else{RunStatus::AwaitingInput},String::new(),Some(error.to_string())),
    };
    if over_budget {
        // The agent reports any stop as cancelled; only a user's request is a cancellation.
        // Terminal rather than awaiting input/requeued: the run must not take the lease
        // straight back. The session stays usable; a new message starts a fresh run.
        status = if requested { RunStatus::Cancelled } else { RunStatus::Failed };
        error = Some(format!("Run exceeded the {}-second execution time limit and was stopped so other queued runs can proceed. Remote jobs it started may still be running; send a new message to continue.", state.config.max_run_secs));
    }
    if status == RunStatus::Succeeded {
        let pending: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM steering WHERE run_id=$1 AND NOT consumed)")
            .bind(fence.run_id).fetch_one(&mut *tx).await?;
        if pending { status = RunStatus::Queued; }
    }
    let text=store::truncate(&store::redact_text(&text,&state.config),196_608);
    let error=error.map(|e|store::truncate(&store::redact_text(&e,&state.config),4096));
    sqlx::query("UPDATE runs SET status=$2,final_text=$3,error=$4 WHERE id=$1").bind(fence.run_id).bind(status.as_str()).bind(&text).bind(&error).execute(&mut *tx).await?;
    if status.terminal() {store::repair_terminal_tools(&mut tx,session_id).await?;}
    store::append_event(&mut tx,fence.run_id,"run_end",json!({"status":status,"final_text":text,"error":error})).await?;
    sqlx::query("UPDATE scheduler_lease SET expires_at=clock_timestamp(),holder=NULL,run_id=NULL WHERE singleton AND holder=$1 AND token=$2").bind(fence.holder).bind(fence.token).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(())
}
/// The run's tool list. An approved plan flips the session to default mode before its run
/// resumes; that run's pending propose_plan call must still reach the runtime to consume it.
pub(crate) async fn run_tools(
    fence: &Fence,
    remote_available: bool,
    mode: SessionMode,
) -> Result<Vec<starkbot_core::ToolDefinition>> {
    let mut tools = tools_for_run(remote_available, mode);
    if mode == SessionMode::Default {
        let mut tx = fence.transaction().await?;
        let resuming: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM approvals WHERE run_id=$1 AND status='approved' AND tool_call->>'name'='propose_plan')")
            .bind(fence.run_id).fetch_one(&mut *tx).await?;
        tx.commit().await?;
        if resuming {
            tools.push(propose_plan_definition());
        }
    }
    Ok(tools)
}
/// Tools a run may call. Plan mode keeps read-only exploration, workspace lifecycle
/// (still policy/approval-gated), todo/task/skill, and adds `propose_plan`.
pub(crate) fn tools_for_run(
    remote_available: bool,
    mode: SessionMode,
) -> Vec<starkbot_core::ToolDefinition> {
    let mut tools = if remote_available {
        starkbot_buildr::ToolExecutor::definitions()
    } else {
        Vec::new()
    };
    tools.extend(starkbot_agent::definitions());
    tools.push(crate::skills::definition());
    if mode == SessionMode::Plan {
        tools.retain(|tool| PLAN_TOOLS.contains(&tool.name.as_str()));
        tools.push(propose_plan_definition());
    }
    tools
}
const PLAN_TOOLS: [&str; 19] = [
    "read",
    "glob",
    "grep",
    "git",
    "workspace_status",
    "buildr_limits",
    "serve_logs",
    "github_installations",
    "github_repos",
    "buildr_workspaces",
    "repo_list",
    "browser",
    "workspace_create",
    "workspace_wake",
    "repo_clone",
    "pull_request_read",
    "todo",
    "task",
    "skill",
];
/// Runtime enforcement of plan mode: plan tools with a read or provisioning permission,
/// plus `repo_clone` (needed to read code) and `propose_plan`. Never creates approvals.
pub(crate) fn plan_allows(name: &str, permission: &Permission) -> bool {
    matches!(name, "propose_plan" | "repo_clone")
        || (PLAN_TOOLS.contains(&name) && matches!(permission, Permission::Read | Permission::Provision))
}

pub(crate) fn propose_plan_definition() -> starkbot_core::ToolDefinition {
    starkbot_core::ToolDefinition {
        name: "propose_plan".into(),
        description: PROMPTS.tool("propose_plan"),
        parameters: json!({"type":"object","additionalProperties":false,"properties":{
            "title":{"type":"string","minLength":1,"maxLength":120,"description":"Short plan title"},
            "body":{"type":"string","minLength":1,"maxLength":65536,"description":"Plan in Markdown: Goal, Evidence, Changes per file, Verification, Risks, Open questions"}
        },"required":["title","body"]}),
    }
}

async fn promote_input(tx: &mut sqlx::Transaction<'_, sqlx::Postgres>) -> Result<()> {
    let Some(candidate) = sqlx::query("SELECT * FROM starkbot_next_input()")
        .fetch_optional(&mut **tx)
        .await?
    else {
        return Ok(());
    };
    let project: Uuid = candidate.try_get("project_id")?;
    sqlx::query("SELECT set_config('app.project_id',$1,true)")
        .bind(project.to_string())
        .execute(&mut **tx)
        .await?;
    let Some(input)=sqlx::query("SELECT * FROM pending_inputs WHERE project_id=$1 AND id=$2 AND status='pending' FOR UPDATE SKIP LOCKED")
        .bind(project).bind(candidate.try_get::<Uuid,_>("id")?).fetch_optional(&mut **tx).await? else {return Ok(());};
    let session_id: Uuid = input.try_get("session_id")?;
    let valid = store::actor_authorized(
        tx,
        project,
        Some(input.try_get("user_id")?),
        Some(input.try_get("membership_id")?),
        Some(input.try_get("membership_version")?),
        Some(input.try_get("credential_id")?),
        Some(input.try_get::<String, _>("credential_kind")?.as_str()),
    )
    .await?;
    if !valid {
        sqlx::query("UPDATE pending_inputs SET status='rejected' WHERE id=$1")
            .bind(input.try_get::<Uuid, _>("id")?)
            .execute(&mut **tx)
            .await?;
        crate::realtime::emit(tx,project,"project",project,"session.input_rejected",json!({"session_id":session_id,"input_id":input.try_get::<Uuid,_>("id")?,"reason":"contributor authority revoked"})).await?;
        crate::realtime::emit(tx,project,"session",session_id,"session.input_rejected",json!({"input_id":input.try_get::<Uuid,_>("id")?,"reason":"contributor authority revoked"})).await?;
        return Ok(());
    }
    let row = sqlx::query("SELECT * FROM sessions WHERE project_id=$1 AND id=$2 FOR UPDATE")
        .bind(project)
        .bind(session_id)
        .fetch_one(&mut **tx)
        .await?;
    let session = store::session(&row)?;
    let active:bool=sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM runs WHERE session_id=$1 AND status IN ('queued','running','awaiting_input'))")
        .bind(session_id).fetch_one(&mut **tx).await?;
    if active
        || session.archived
        || store::has_unresolved(&mut **tx, session_id, None, None).await?
    {
        return Ok(());
    }
    if crate::integrations::execution_allowed(tx, project)
        .await
        .is_err()
    {
        return Ok(());
    }
    let actor = sqlx::query("SELECT * FROM starkbot_principal($1,$2,$3)")
        .bind(input.try_get::<Uuid, _>("credential_id")?)
        .bind(input.try_get::<String, _>("credential_kind")?)
        .bind(project)
        .fetch_one(&mut **tx)
        .await?;
    let principal = crate::auth::Principal {
        project_id: project,
        user_id: actor.try_get("user_id")?,
        membership_id: actor.try_get("membership_id")?,
        membership_version: actor.try_get("membership_version")?,
        credential_id: actor.try_get("credential_id")?,
        credential_kind: actor.try_get("credential_kind")?,
        role: actor.try_get("role")?,
        scope: actor.try_get("scope")?,
    };
    let run_id = store::insert_run(tx, &session, &principal, input.try_get("command_id")?).await?;
    store::repair_terminal_tools(tx, session_id).await?;
    let mut user_message =
        starkbot_core::Message::text("user", input.try_get::<String, _>("message")?);
    user_message.user_id = Some(principal.user_id);
    if let Some(name) = input.try_get::<Option<String>, _>("invoke_skill")? {
        user_message.provider_data = Some(json!({"invoke_skill":name}));
    }
    let message = serde_json::to_value(user_message)?;
    sqlx::query("UPDATE runs SET input_digest=$2 WHERE id=$1")
        .bind(run_id)
        .bind(store::digest(
            &json!({"session_id":session_id,"message":input.try_get::<String,_>("message")?}),
        )?)
        .execute(&mut **tx)
        .await?;
    sqlx::query("INSERT INTO messages(session_id,run_id,user_id,message) VALUES($1,$2,$3,$4)")
        .bind(session_id)
        .bind(run_id)
        .bind(principal.user_id)
        .bind(&message)
        .execute(&mut **tx)
        .await?;
    sqlx::query("UPDATE pending_inputs SET status='consumed',run_id=$2 WHERE id=$1")
        .bind(input.try_get::<Uuid, _>("id")?)
        .bind(run_id)
        .execute(&mut **tx)
        .await?;
    store::append_event(
        tx,
        run_id,
        "message",
        json!({"message":message,"user_id":principal.user_id}),
    )
    .await?;
    store::append_event(
        tx,
        run_id,
        "run_queued",
        json!({"input_id":input.try_get::<Uuid,_>("id")?,"user_id":principal.user_id}),
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use starkbot_agent::RunOutcome;
    use starkbot_core::RunStatus;
    use std::time::Duration;
    use tokio::time::Instant;
    use tokio_util::sync::CancellationToken;

    /// The run instructions carry the efficiency and pull-request guidance whenever
    /// remote tools are available.
    #[test]
    fn repository_guidance_covers_narrow_validation_environment_limits_and_pull_requests() {
        let guidance = crate::prompts::PROMPTS.repository.as_str();
        for expected in [
            "narrowest command that covers the change first",
            "report it as an environment limit with the evidence",
            "grep and targeted read ranges",
            "commit, git push, then pull_request",
            "Report the PR URL",
            "pass base only when the user names the branch to merge into",
            "use Resolve on that run",
            "Release lease on that checkout on the bot's page",
            "never send the user to Buildr",
            "read it with pull_request_read",
            "post exactly one pull_request_review",
            "Never invent issues",
            "idle holders never block",
            "never take over unrelated work just to run commands or tests",
            "never modify other checkouts from shell",
            "doc comments, names and messages match what the code actually does",
            "before concluding a change is already on main",
        ] {
            assert!(guidance.contains(expected), "missing: {expected}");
        }
    }

    fn outcome(status: RunStatus) -> RunOutcome {
        RunOutcome { status, final_text: String::new(), error: None }
    }

    /// A run that reaches its wall-clock limit is cancelled; one that ignores cancellation
    /// is abandoned after the grace period instead of holding the worker and lease.
    #[tokio::test]
    async fn supervise_cancels_runs_at_their_time_limit_and_abandons_ones_that_ignore_it() {
        let shutdown = CancellationToken::new();
        let cancel = CancellationToken::new();
        let observed = cancel.clone();
        // Like a build/test poll: runs until cancelled, then stops observing.
        let polling = async move {
            observed.cancelled().await;
            Ok::<_, anyhow::Error>(outcome(RunStatus::Cancelled))
        };
        let started = Instant::now();
        let (value, over) = super::supervise(polling, &cancel, &shutdown, started + Duration::from_millis(50), Duration::from_secs(30)).await;
        assert!(over && cancel.is_cancelled());
        assert_eq!(value.unwrap().status, RunStatus::Cancelled);
        assert!(started.elapsed() < Duration::from_secs(5));

        let cancel = CancellationToken::new();
        let started = Instant::now();
        let stuck = std::future::pending::<anyhow::Result<RunOutcome>>();
        let (value, over) = super::supervise(stuck, &cancel, &shutdown, started + Duration::from_millis(50), Duration::from_millis(50)).await;
        assert!(over && cancel.is_cancelled());
        let error = value.err().expect("abandoned run reports an error").to_string();
        assert!(error.contains("did not stop"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(5));

        let cancel = CancellationToken::new();
        let started = Instant::now();
        let done = async { Ok::<_, anyhow::Error>(outcome(RunStatus::Succeeded)) };
        let (value, over) = super::supervise(done, &cancel, &shutdown, started + Duration::from_secs(60), Duration::from_secs(30)).await;
        assert!(!over && !cancel.is_cancelled());
        assert_eq!(value.unwrap().status, RunStatus::Succeeded);
    }
}
