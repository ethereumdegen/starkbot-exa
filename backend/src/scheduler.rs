//! The deployment-wide scheduler lease: one run executes at a time. [`claim`] promotes a
//! pending input, then takes the lease for the next run of the least recently served bot,
//! bumping the lease `token` and stamping it on the run as its `fence`. The holder renews
//! the lease every two seconds ([`heartbeat`]); a renewal that waits on the writer keeps
//! waiting, and only a lease that is actually lost (or could no longer be renewed before
//! its fence margin) cancels the run, which is then recorded `failed` ([`fail_lost_lease`]).
//! Every fenced write ([`Fence::transaction`]) re-checks holder, token, run and expiry
//! inside its write transaction. [`finish`] records the outcome and frees the lease in one
//! fenced transaction. The run loop that drives the agent lives in `worker.rs`.
use crate::{
    AppState,
    auth::Principal,
    db::{self, RowExt},
    store::{self, Fence},
};
use anyhow::Result;
use serde_json::json;
use sqlx::{Row, SqliteConnection};
use starkbot_core::RunStatus;
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// How long a claim or renewal keeps the lease.
pub const LEASE_TTL: chrono::Duration = chrono::Duration::seconds(30);
/// How often the holder renews the lease.
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(2);

/// Promotes one pending input, then claims the lease for the next runnable run. `None`
/// when the lease is held, nothing is runnable, or the selected run lost its authority
/// (it is cancelled instead).
pub async fn claim(state: &AppState) -> Result<Option<(starkbot_core::Session, Fence)>> {
    let mut promotion = state.db.write().await?;
    promote_input(&mut promotion).await?;
    promotion.commit().await?;
    let now = db::now();
    let mut tx = state.db.write().await?;
    let lease = sqlx::query("SELECT token,expires_at FROM scheduler_lease WHERE singleton=1")
        .fetch_one(&mut *tx)
        .await?;
    if lease.opt_time("expires_at")?.is_some_and(|expires| expires >= now) {
        return Ok(None);
    }
    // The fair queue: the least recently served bot first, then oldest run. A run whose
    // shared workspace already has another session's running run is skipped.
    let selected = sqlx::query(
        "SELECT r.id,r.session_id,r.status,r.fence,s.bot_id FROM runs r JOIN sessions s ON s.id=r.session_id
          LEFT JOIN agent_queue_fairness f ON f.bot_id=s.bot_id
          WHERE r.status IN ('queued','running')
          AND (s.workspace_id IS NULL OR NOT EXISTS(SELECT 1 FROM sessions o JOIN runs x ON x.session_id=o.id
           WHERE o.workspace_id=s.workspace_id AND o.id<>s.id AND x.status='running'))
          ORDER BY f.served_at NULLS FIRST,r.created_at,r.id LIMIT 1",
    )
    .fetch_optional(&mut *tx)
    .await?;
    let Some(selected) = selected else {
        return Ok(None);
    };
    let id = selected.uuid("id")?;
    let session_id = selected.uuid("session_id")?;
    let bot_id = selected.uuid("bot_id")?;
    // Explicit per-workspace guard: never admit a second running run into a workspace
    // shared by a bot's sessions.
    let workspace = sqlx::query("SELECT workspace_id FROM sessions WHERE id=$1")
        .bind(db::id(session_id))
        .fetch_one(&mut *tx)
        .await?
        .opt_uuid("workspace_id")?;
    if let Some(workspace) = workspace
        && store::workspace_busy(&mut tx, workspace, id).await?
    {
        return Ok(None);
    }
    let stamp = db::ts(now);
    sqlx::query("INSERT INTO agent_queue_fairness(bot_id,served_at) VALUES($1,$2) ON CONFLICT(bot_id) DO UPDATE SET served_at=excluded.served_at")
        .bind(db::id(bot_id))
        .bind(&stamp)
        .execute(&mut *tx)
        .await?;
    if !store::run_authorized(&mut tx, id).await? {
        sqlx::query("UPDATE runs SET status='cancelled',cancel_requested=1,error='Initiating authority or integration revoked before claim' WHERE id=$1")
            .bind(db::id(id))
            .execute(&mut *tx)
            .await?;
        store::sync_run_status(&mut tx, id).await?;
        store::repair_terminal_tools(&mut tx, session_id).await?;
        store::append_event(&mut tx, id, "run_end", json!({"status":"cancelled","reason":"authority_revoked"})).await?;
        tx.commit().await?;
        return Ok(None);
    }
    if selected.try_get::<i64, _>("fence")? == 0 {
        // The audit message is accepted at submission, but becomes executable only
        // at the first authorized claim. Recovery/resume retains a nonzero fence.
        let message: String = sqlx::query_scalar(
            "SELECT message FROM messages WHERE run_id=$1 AND json_extract(message,'$.role')='user' ORDER BY id LIMIT 1",
        )
        .bind(db::id(id))
        .fetch_one(&mut *tx)
        .await?;
        sqlx::query("UPDATE sessions SET context=json_insert(COALESCE(context,'[]'),'$[#]',json($2)),updated_at=$3 WHERE id=$1")
            .bind(db::id(session_id))
            .bind(message)
            .bind(&stamp)
            .execute(&mut *tx)
            .await?;
    }
    let token = lease.try_get::<i64, _>("token")? + 1;
    let holder = Uuid::new_v4();
    sqlx::query("UPDATE scheduler_lease SET holder=$1,token=$2,run_id=$3,expires_at=$4 WHERE singleton=1")
        .bind(db::id(holder))
        .bind(token)
        .bind(db::id(id))
        .bind(db::ts(now + LEASE_TTL))
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE runs SET status='running',fence=$2 WHERE id=$1")
        .bind(db::id(id))
        .bind(token)
        .execute(&mut *tx)
        .await?;
    store::sync_run_status(&mut tx, id).await?;
    let row = sqlx::query("SELECT * FROM sessions WHERE id=$1")
        .bind(db::id(session_id))
        .fetch_one(&mut *tx)
        .await?;
    store::append_event(&mut tx, id, "run_start", json!({"fence":token})).await?;
    tx.commit().await?;
    Ok(Some((store::session(&row)?, Fence { db: state.db.clone(), run_id: id, holder, token })))
}

/// Extends the lease by [`LEASE_TTL`] if `fence` still holds it with more than the
/// fence margin left. One small write transaction; the time is read once the writer is
/// held, so a renewal that waited never extends a lease that expired meanwhile.
pub async fn renew(fence: &Fence) -> Result<bool> {
    let mut tx = fence.db.write().await?;
    let now = db::now();
    let renewed = sqlx::query("UPDATE scheduler_lease SET expires_at=$4 WHERE singleton=1 AND holder=$1 AND token=$2 AND run_id=$3 AND expires_at>$5")
        .bind(db::id(fence.holder))
        .bind(fence.token)
        .bind(db::id(fence.run_id))
        .bind(db::ts(now + LEASE_TTL))
        .bind(db::ts(now + store::LEASE_MARGIN))
        .execute(&mut *tx)
        .await?
        .rows_affected()
        == 1;
    tx.commit().await?;
    Ok(renewed)
}

/// Why the heartbeat cancelled its run (the first reason wins).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    /// A user asked to cancel (`cancel_requested`).
    Requested,
    /// The initiating authority or a pinned integration was revoked.
    AuthorityRevoked,
    /// The lease was taken over or could not be renewed before its fence margin.
    LeaseLost,
    /// The server is shutting down.
    Shutdown,
}

/// The holder's renewal task: every [`HEARTBEAT_INTERVAL`] it renews the lease and checks
/// (on a read snapshot) that the run is neither cancelled nor unauthorized. A renewal
/// waiting on the writer is not a failure: it keeps waiting (and retries errors) until the
/// lease could no longer be renewed (its expiry minus [`store::LEASE_MARGIN`]). A lost
/// lease, a cancellation request, lost authority or server shutdown cancels `cancel` and
/// records the [`Stop`] reason; a lost lease also stops the task.
pub struct Heartbeat {
    stop: CancellationToken,
    task: tokio::task::JoinHandle<()>,
    reason: std::sync::Arc<std::sync::OnceLock<Stop>>,
}
impl Heartbeat {
    /// Why the heartbeat cancelled the run, if it did.
    pub fn reason(&self) -> Option<Stop> {
        self.reason.get().copied()
    }
    pub async fn stop(self) -> Option<Stop> {
        self.stop.cancel();
        let _ = self.task.await;
        self.reason.get().copied()
    }
}
fn renewable_for() -> Duration {
    (LEASE_TTL - store::LEASE_MARGIN).to_std().unwrap_or_default()
}
pub fn heartbeat(fence: Fence, cancel: CancellationToken, shutdown: CancellationToken) -> Heartbeat {
    let stop = CancellationToken::new();
    let stopped = stop.clone();
    let reason = std::sync::Arc::new(std::sync::OnceLock::new());
    let recorded = reason.clone();
    let task = tokio::spawn(async move {
        let halt = |why: Stop| {
            let _ = recorded.set(why);
            cancel.cancel();
        };
        // The claim (or last renewal) set the expiry about now + LEASE_TTL.
        let mut renew_by = tokio::time::Instant::now() + renewable_for();
        let mut timer = tokio::time::interval(HEARTBEAT_INTERVAL);
        loop {
            tokio::select! {
                _ = stopped.cancelled() => break,
                _ = timer.tick() => {
                    let renewal = tokio::select! {
                        _ = stopped.cancelled() => break,
                        renewal = tokio::time::timeout_at(renew_by, renew(&fence)) => renewal,
                    };
                    match renewal {
                        Ok(Ok(true)) => renew_by = tokio::time::Instant::now() + renewable_for(),
                        Ok(Err(error)) if tokio::time::Instant::now() < renew_by => {
                            tracing::warn!(error=%error, run_id=%fence.run_id, "lease renewal failed; retrying");
                        }
                        lost => {
                            tracing::warn!(run_id=%fence.run_id, outcome=?lost.map(|r| r.map_err(|e| e.to_string())), "scheduler lease lost; stopping the run");
                            halt(Stop::LeaseLost);
                            break;
                        }
                    }
                    let cancellation = async {
                        let mut tx = fence.db.read().await?;
                        let requested: bool = sqlx::query_scalar("SELECT cancel_requested FROM runs WHERE id=$1")
                            .bind(db::id(fence.run_id))
                            .fetch_one(&mut *tx)
                            .await?;
                        let authorized = store::run_authorized(&mut tx, fence.run_id).await?;
                        tx.commit().await?;
                        Ok::<_, anyhow::Error>(if requested { Some(Stop::Requested) } else if authorized { None } else { Some(Stop::AuthorityRevoked) })
                    };
                    // A slow or failed read is retried on the next tick; it never stops the run.
                    if let Ok(Ok(Some(why))) = tokio::time::timeout(Duration::from_secs(3), cancellation).await {
                        halt(why);
                    }
                    if shutdown.is_cancelled() {
                        halt(Stop::Shutdown);
                    }
                }
            }
        }
    });
    Heartbeat { stop, task, reason }
}

/// Records a run whose lease was lost as `failed` ("lease lost") and frees the lease,
/// unless another claim has taken the lease since (then that holder owns the run).
/// `true` when recorded.
pub async fn fail_lost_lease(state: &AppState, session_id: Uuid, fence: &Fence) -> Result<bool> {
    let mut tx = state.db.write().await?;
    let token: i64 = sqlx::query_scalar("SELECT token FROM scheduler_lease WHERE singleton=1").fetch_one(&mut *tx).await?;
    let run = sqlx::query("SELECT fence,status FROM runs WHERE id=$1").bind(db::id(fence.run_id)).fetch_one(&mut *tx).await?;
    if token != fence.token || run.try_get::<i64, _>("fence")? != fence.token || run.try_get::<String, _>("status")? != "running" {
        tx.rollback().await?;
        return Ok(false);
    }
    let error = format!(
        "{LEASE_LOST}: the run could not renew its scheduler lease within {} seconds (the database was unavailable for writes) and was stopped. Send a new message to continue.",
        renewable_for().as_secs()
    );
    sqlx::query("UPDATE runs SET status='failed',error=$2 WHERE id=$1")
        .bind(db::id(fence.run_id))
        .bind(&error)
        .execute(&mut *tx)
        .await?;
    store::sync_run_status(&mut tx, fence.run_id).await?;
    store::repair_terminal_tools(&mut tx, session_id).await?;
    store::append_event(&mut tx, fence.run_id, "run_end", json!({"status":"failed","error":error,"reason":"lease_lost"})).await?;
    sqlx::query("UPDATE scheduler_lease SET expires_at=NULL,holder=NULL,run_id=NULL WHERE singleton=1 AND token=$1")
        .bind(fence.token)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(true)
}
/// The error prefix of a run stopped because its lease was lost.
pub const LEASE_LOST: &str = "lease lost";
/// The error prefix of a run stopped because the instance token budget ran out.
pub const BUDGET_EXHAUSTED: &str = "budget_exhausted";

/// Frees the lease without finishing the run (server shutdown): the run stays `running`
/// and is recovered by the next claim with a new token.
pub async fn release(fence: &Fence) -> Result<()> {
    let mut tx = fence.db.write().await?;
    sqlx::query("UPDATE scheduler_lease SET expires_at=NULL,holder=NULL WHERE singleton=1 AND holder=$1 AND token=$2")
        .bind(db::id(fence.holder))
        .bind(fence.token)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

/// Await the agent loop, bounded by server shutdown and the run's wall-clock limit
/// (`STARKBOT_MAX_RUN_SECS`). Returns the outcome and whether the limit expired.
///
/// One deployment-wide scheduler lease admits one run at a time, and its holder renews it
/// for as long as the run lasts. Unbounded, a single bot could hold it for a day (a
/// build/test poll may last 24h, plus slow model turns) and starve every other bot's
/// queued runs. A bounded hold caps the stall, and the fair queue (least recently served
/// bot first) then hands the lease to the waiting bots.
pub async fn supervise(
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
pub async fn finish(
    state: &AppState,
    session_id: Uuid,
    fence: &Fence,
    outcome: Result<starkbot_agent::RunOutcome>,
    over_budget: bool,
) -> Result<()> {
    let mut tx = fence.transaction().await?;
    let requested: bool = sqlx::query_scalar("SELECT cancel_requested FROM runs WHERE id=$1")
        .bind(db::id(fence.run_id))
        .fetch_one(&mut *tx)
        .await?;
    let (mut status, text, mut error) = match outcome {
        Ok(result) => (if requested { RunStatus::Cancelled } else { result.status }, result.final_text, result.error),
        Err(error) => (if requested { RunStatus::Cancelled } else { RunStatus::AwaitingInput }, String::new(), Some(error.to_string())),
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
            .bind(db::id(fence.run_id))
            .fetch_one(&mut *tx)
            .await?;
        if pending {
            status = RunStatus::Queued;
        }
    }
    let mut reason = None;
    if !requested && !over_budget && !matches!(status, RunStatus::Succeeded | RunStatus::Failed) {
        if status == RunStatus::Cancelled && !store::run_authorized(&mut tx, fence.run_id).await? {
            // The heartbeat stopped it: record why instead of a bare cancellation.
            error = Some("Initiating authority or integration revoked during the run".into());
            reason = Some("authority_revoked");
        } else if store::execution_allowed(&mut tx).await.is_err_and(|e| e.to_string().contains("budget is exhausted")) {
            // Parked or requeued, it could not continue until the budget is raised and
            // would hold its session; it ends instead.
            status = RunStatus::Failed;
            error = Some(format!("{BUDGET_EXHAUSTED}: the instance monthly token budget is exhausted and the run was stopped. An admin can raise the budget; then send a new message to continue."));
            reason = Some(BUDGET_EXHAUSTED);
            reject_steering_over_budget(&mut tx, session_id, fence.run_id).await?;
        }
    }
    let text = store::truncate(&store::redact_text(&text, &state.config), 196_608);
    let error = error.map(|e| store::truncate(&store::redact_text(&e, &state.config), 4096));
    sqlx::query("UPDATE runs SET status=$2,final_text=$3,error=$4 WHERE id=$1")
        .bind(db::id(fence.run_id))
        .bind(status.as_str())
        .bind(&text)
        .bind(&error)
        .execute(&mut *tx)
        .await?;
    store::sync_run_status(&mut tx, fence.run_id).await?;
    if status.terminal() {
        store::repair_terminal_tools(&mut tx, session_id).await?;
    }
    let mut end = json!({"status":status,"final_text":text,"error":error});
    if let Some(reason) = reason {
        end["reason"] = json!(reason);
    }
    store::append_event(&mut tx, fence.run_id, "run_end", end).await?;
    sqlx::query("UPDATE scheduler_lease SET expires_at=NULL,holder=NULL,run_id=NULL WHERE singleton=1 AND holder=$1 AND token=$2")
        .bind(db::id(fence.holder))
        .bind(fence.token)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

/// Promotes the oldest pending input (least recently served bot first) whose session is
/// idle, archived-free, has a live provider connection and no unresolved remote effects,
/// into a queued run, provided its author still holds control authority. Once the
/// instance's token budget is exhausted, pending inputs are rejected instead (reason
/// `budget_exhausted`), as for revoked authors.
async fn promote_input(tx: &mut SqliteConnection) -> Result<()> {
    if let Err(error) = store::execution_allowed(tx).await {
        if error.to_string().contains("budget is exhausted") {
            reject_pending_over_budget(tx).await?;
        }
        return Ok(());
    }
    // Sessions with unresolved remote effects are filtered here, not after a window:
    // otherwise enough blocked inputs at the head of the queue would starve every other
    // session's input.
    let chosen = sqlx::query(
        "SELECT p.id FROM pending_inputs p JOIN sessions s ON s.id=p.session_id
          LEFT JOIN agent_queue_fairness f ON f.bot_id=s.bot_id
          WHERE p.status='pending' AND NOT s.archived AND s.model IS NOT NULL
          AND EXISTS(SELECT 1 FROM integrations k WHERE k.kind=s.provider AND k.revoked_at IS NULL)
          AND NOT EXISTS(SELECT 1 FROM runs r WHERE r.session_id=p.session_id AND r.status IN ('queued','running','awaiting_input'))
          AND NOT EXISTS(SELECT 1 FROM unresolved_invocations u WHERE u.session_id=p.session_id)
          ORDER BY f.served_at NULLS FIRST,p.created_at,p.id LIMIT 1",
    )
    .fetch_optional(&mut *tx)
    .await?;
    let Some(input_id) = chosen.map(|row| row.uuid("id")).transpose()? else {
        return Ok(());
    };
    let input = sqlx::query("SELECT * FROM pending_inputs WHERE id=$1 AND status='pending'")
        .bind(db::id(input_id))
        .fetch_one(&mut *tx)
        .await?;
    let session_id = input.uuid("session_id")?;
    let credential_id = input.uuid("credential_id")?;
    let credential_kind: String = input.try_get("credential_kind")?;
    let valid = store::actor_authorized(
        tx,
        Some(input.uuid("user_id")?),
        Some(input.try_get("user_version")?),
        Some(credential_id),
        Some(&credential_kind),
    )
    .await?;
    let row = sqlx::query("SELECT * FROM sessions WHERE id=$1")
        .bind(db::id(session_id))
        .fetch_one(&mut *tx)
        .await?;
    let session = store::session(&row)?;
    if !valid {
        sqlx::query("UPDATE pending_inputs SET status='rejected' WHERE id=$1")
            .bind(db::id(input_id))
            .execute(&mut *tx)
            .await?;
        crate::outbox::emit(tx, "bot", session.bot_id, "session.input_rejected",
            json!({"session_id":session_id,"input_id":input_id,"reason":"contributor authority revoked"})).await?;
        crate::outbox::emit(tx, "session", session_id, "session.input_rejected",
            json!({"input_id":input_id,"reason":"contributor authority revoked"})).await?;
        return Ok(());
    }
    let principal = Principal::resolve(tx, credential_id, &credential_kind)
        .await?
        .ok_or_else(|| anyhow::anyhow!("contributor authority changed during promotion"))?;
    let run_id = store::insert_run(tx, &session, &principal, input.opt_uuid("command_id")?).await?;
    store::repair_terminal_tools(tx, session_id).await?;
    let text: String = input.try_get("message")?;
    let mut user_message = starkbot_core::Message::text("user", text.clone());
    user_message.user_id = Some(principal.user_id);
    if let Some(name) = input.try_get::<Option<String>, _>("invoke_skill")? {
        user_message.provider_data = Some(json!({"invoke_skill":name}));
    }
    let message = serde_json::to_value(user_message)?;
    sqlx::query("UPDATE runs SET input_digest=$2 WHERE id=$1")
        .bind(db::id(run_id))
        .bind(store::digest(&json!({"session_id":session_id,"message":text}))?)
        .execute(&mut *tx)
        .await?;
    sqlx::query("INSERT INTO messages(session_id,run_id,user_id,message,created_at) VALUES($1,$2,$3,$4,$5)")
        .bind(db::id(session_id))
        .bind(db::id(run_id))
        .bind(db::id(principal.user_id))
        .bind(&message)
        .bind(db::ts(db::now()))
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE pending_inputs SET status='consumed',run_id=$2 WHERE id=$1")
        .bind(db::id(input_id))
        .bind(db::id(run_id))
        .execute(&mut *tx)
        .await?;
    store::append_event(tx, run_id, "message", json!({"message":message,"user_id":principal.user_id})).await?;
    store::append_event(tx, run_id, "run_queued", json!({"input_id":input_id,"user_id":principal.user_id})).await?;
    Ok(())
}

/// Rejects up to 100 pending inputs (oldest first) because the token budget is exhausted.
async fn reject_pending_over_budget(tx: &mut SqliteConnection) -> Result<()> {
    let rejected = sqlx::query(
        "UPDATE pending_inputs SET status='rejected' WHERE id IN (SELECT id FROM pending_inputs WHERE status='pending' ORDER BY created_at,id LIMIT 100)
          RETURNING id,session_id,(SELECT bot_id FROM sessions s WHERE s.id=pending_inputs.session_id) AS bot_id",
    )
    .fetch_all(&mut *tx)
    .await?;
    for row in rejected {
        let (input_id, session_id, bot_id) = (row.uuid("id")?, row.uuid("session_id")?, row.uuid("bot_id")?);
        crate::outbox::emit(tx, "bot", bot_id, "session.input_rejected",
            json!({"session_id":session_id,"input_id":input_id,"reason":BUDGET_EXHAUSTED})).await?;
        crate::outbox::emit(tx, "session", session_id, "session.input_rejected",
            json!({"input_id":input_id,"reason":BUDGET_EXHAUSTED})).await?;
    }
    Ok(())
}

/// Marks the run's unconsumed steering consumed when the exhausted budget ends the run
/// that would have continued with it, and reports each message as rejected (the run's
/// `steering_rejected` event and `session.input_rejected` on the bot and session streams).
async fn reject_steering_over_budget(tx: &mut SqliteConnection, session_id: Uuid, run_id: Uuid) -> Result<()> {
    let rejected: Vec<i64> = sqlx::query_scalar("UPDATE steering SET consumed=1 WHERE run_id=$1 AND NOT consumed RETURNING id")
        .bind(db::id(run_id))
        .fetch_all(&mut *tx)
        .await?;
    if rejected.is_empty() {
        return Ok(());
    }
    let bot_id: String = sqlx::query_scalar("SELECT bot_id FROM sessions WHERE id=$1").bind(db::id(session_id)).fetch_one(&mut *tx).await?;
    let bot_id = Uuid::parse_str(&bot_id)?;
    store::append_event(tx, run_id, "steering_rejected", json!({"steering_ids":rejected,"reason":BUDGET_EXHAUSTED})).await?;
    crate::outbox::emit(tx, "bot", bot_id, "session.input_rejected",
        json!({"session_id":session_id,"run_id":run_id,"steering_ids":rejected,"reason":BUDGET_EXHAUSTED})).await?;
    crate::outbox::emit(tx, "session", session_id, "session.input_rejected",
        json!({"run_id":run_id,"steering_ids":rejected,"reason":BUDGET_EXHAUSTED})).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use starkbot_agent::RunOutcome;
    use starkbot_core::RunStatus;
    use std::time::Duration;
    use tokio::time::Instant;
    use tokio_util::sync::CancellationToken;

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
