//! Settling remote effects left unresolved, so their session stops counting them (it
//! never becomes idle and keeps its checkout leases while they are unresolved).
//!
//! A `write`/`edit` whose outcome Buildr never confirmed stays an `indeterminate` (or
//! `started`) invocation when its run is cancelled, fails or ends. The file helper runs
//! synchronously under the per-file lock, so once the run has ended the file's state is
//! final: reading it back with the helper's read-only `mutation_state` settles the call.
//! A file mutation is never re-dispatched.
//!
//! A `pull_request` whose outcome is unknown (its run paused awaiting reconciliation, or
//! ended) settles by re-issuing exactly its request once: Buildr returns the open pull
//! request for the same head and base instead of opening a duplicate, so that answer is
//! the call's outcome; a definite refusal is an ordinary error result. The re-issue is
//! a remote effect: never for a run whose cancellation was requested, only while the
//! instance may execute (budget), and, when settled automatically (lease checks), only
//! while the run's initiating authority is intact; explicit reconciliation stands on the
//! reconciling member's control authority.
//!
//! Callers collect candidates and record settlements in short transactions and observe
//! remotely between them, holding none.
use crate::{
    db::{self, RowExt},
    store,
};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use sqlx::{Row, SqliteConnection};
use starkbot_buildr::ToolExecutor;
use starkbot_core::{Checkout, ToolCall, ToolContext, ToolResult};
use uuid::Uuid;

/// Which unresolved remote effects to settle.
pub enum Scope {
    /// Those of other sessions holding a checkout lease in `workspace` (lease checks).
    Holders { workspace: Uuid, except: Uuid },
    /// Those of one run (explicit reconciliation).
    Run(Uuid),
}

/// A `write`/`edit` of an ended run, or a `pull_request` of a paused or ended run, whose
/// outcome was never recorded, and the checkout it acts in (`None` when it can no longer
/// be told which).
pub struct Stale {
    pub run_id: Uuid,
    pub session_id: Uuid,
    pub call: ToolCall,
    pub workspace_id: Uuid,
    pub checkout: Option<Checkout>,
}

/// What settles a [`Stale`] call.
pub enum Observed {
    /// A file mutation's read-back state.
    File(Value),
    /// The answer to a re-issued pull request.
    PullRequest(ToolResult),
}

/// Unresolved invocations in `scope` that were dispatched (a `dispatching` or
/// `reconciling` checkpoint naming their workspace): `write`/`edit` of cancelled,
/// failed or succeeded runs, and `pull_request` of failed or succeeded runs (plus, for
/// explicit reconciliation, of a run paused awaiting input) whose cancellation was not
/// requested and that may be re-issued now (see the module docs). The checkout is the
/// one the checkpoint names; older checkpoints name none, so it is resolved as the call
/// was: from the checkouts recorded before it.
pub async fn stale(tx: &mut SqliteConnection, scope: &Scope) -> Result<Vec<Stale>> {
    let (run, workspace, except) = match scope {
        Scope::Holders { workspace, except } => (None, Some(*workspace), Some(*except)),
        Scope::Run(run) => (Some(*run), None, None),
    };
    let rows = sqlx::query(
        "SELECT i.run_id,r.session_id,i.call,i.checkpoint,i.created_at FROM tool_invocations i JOIN runs r ON r.id=i.run_id
          WHERE i.state IN ('indeterminate','started')
          AND ((json_extract(i.call,'$.name') IN ('write','edit') AND r.status IN ('succeeded','failed','cancelled'))
           OR (json_extract(i.call,'$.name')='pull_request' AND NOT r.cancel_requested AND (r.status IN ('succeeded','failed') OR ($1 IS NOT NULL AND r.status='awaiting_input'))))
          AND json_extract(i.checkpoint,'$.job_id') IS NULL
          AND COALESCE(json_extract(i.checkpoint,'$.phase'),'') IN ('dispatching','reconciling')
          AND json_extract(i.checkpoint,'$.workspace_id') IS NOT NULL
          AND (i.run_id=$1 OR (r.session_id IN (SELECT lease_session_id FROM workspace_checkouts WHERE workspace_id=$2 AND lease_session_id<>$3)
           AND json_extract(i.checkpoint,'$.workspace_id')=$2))
          ORDER BY i.created_at LIMIT 32",
    )
    .bind(db::opt_id(run))
    .bind(db::opt_id(workspace))
    .bind(db::opt_id(except))
    .fetch_all(&mut *tx)
    .await?;
    let mut found = Vec::with_capacity(rows.len());
    // Whether the instance may execute (checked once, only when a re-issue is a candidate).
    let mut executes: Option<bool> = None;
    for row in rows {
        let checkpoint: Value = row.try_get("checkpoint")?;
        let call: ToolCall = serde_json::from_value(row.try_get("call")?)?;
        let run_id = row.uuid("run_id")?;
        if call.name == "pull_request" {
            if executes.is_none() {
                executes = Some(store::execution_allowed(tx).await.is_ok());
            }
            let authorized = match scope {
                Scope::Run(_) => true,
                Scope::Holders { .. } => store::run_authorized(tx, run_id).await?,
            };
            if executes != Some(true) || !authorized {
                continue;
            }
        }
        let workspace_id: Uuid = serde_json::from_value(checkpoint["workspace_id"].clone())?;
        let created_at: String = row.try_get("created_at")?;
        let recorded: Vec<Checkout> = sqlx::query(
            "SELECT repo,dir,default_branch FROM workspace_checkouts WHERE workspace_id=$1 AND (created_at<=$2 OR dir=$3) ORDER BY created_at,dir",
        )
        .bind(db::id(workspace_id))
        .bind(&created_at)
        .bind(checkpoint["dir"].as_str())
        .fetch_all(&mut *tx)
        .await?
        .iter()
        .map(|row| {
            Ok(Checkout {
                repo: row.try_get("repo")?,
                dir: row.try_get("dir")?,
                branch: None,
                default_branch: row.try_get("default_branch")?,
                lease_session_id: None,
                lease: None,
            })
        })
        .collect::<Result<_>>()?;
        let checkout = match checkpoint["dir"].as_str() {
            Some(dir) => recorded.iter().find(|c| c.dir == dir).cloned(),
            None => {
                let context = ToolContext {
                    session_id: row.uuid("session_id")?,
                    run_id,
                    workspace_id: Some(workspace_id),
                    checkouts: recorded,
                    bot_workspace: None,
                };
                let requested = call.arguments.get("repo").and_then(Value::as_str);
                starkbot_buildr::resolve_checkout(requested, &context).ok().cloned()
            }
        };
        found.push(Stale { run_id, session_id: row.uuid("session_id")?, call, workspace_id, checkout });
    }
    Ok(found)
}

/// Why a settlement had no read-back: a hibernated workspace (checkpointed and stopped)
/// runs no helper, so an ended run's unconfirmed mutation is no longer in flight.
const HIBERNATED: &str = "workspace hibernated after the run ended";

/// What settles `stale` (no transaction may be held). A file mutation's state is read
/// back, or, when its workspace is hibernated, `unknown` with no read-back and `reason`,
/// so a settlement never wakes the workspace (that costs compute and needs approval). A
/// pull request is re-issued once; an uncertain answer is an error (it stays unresolved).
pub async fn observe(executor: &ToolExecutor, stale: &Stale) -> Result<Observed> {
    if stale.call.name == "pull_request" {
        let checkout = stale.checkout.as_ref().context("the checkout this pull_request named can no longer be determined")?;
        return Ok(Observed::PullRequest(executor.reissue_pull_request(stale.workspace_id, checkout, stale.session_id, &stale.call).await?));
    }
    let workspace = executor.workspace_status(stale.workspace_id).await?;
    if workspace["status"] == "hibernated" {
        return Ok(Observed::File(json!({"path":stale.call.arguments["path"],"sha256":null,"bytes":null,"state":"unknown","reason":HIBERNATED})));
    }
    let checkout = stale.checkout.as_ref().context("the checkout this call wrote to can no longer be determined")?;
    Ok(Observed::File(executor.file_state(stale.workspace_id, checkout, &stale.call).await?))
}

/// Record the settlement of `stale` from what was `observed`, only if it is still
/// unresolved and its run is still paused or ended: the invocation completes with the
/// result, the session's context carries it instead of the unknown one, and
/// `file_mutation_settled` or `pull_request_settled` (with `by`) is recorded on its run.
/// Returns the event. Runs inside the caller's write transaction, which re-checks every
/// condition.
pub async fn record(tx: &mut SqliteConnection, stale: &Stale, observed: &Observed, by: Value) -> Result<Option<Value>> {
    match observed {
        Observed::File(file) => record_file(tx, stale, file, by).await,
        Observed::PullRequest(result) => {
            let dir = stale.checkout.as_ref().map(|c| c.dir.clone());
            if !store::settle_invocation(tx, stale.run_id, &stale.call.id, result, json!({"by":by,"reissued":true})).await? {
                return Ok(None);
            }
            let event = json!({"tool_call_id":stale.call.id,"tool":"pull_request","workspace_id":stale.workspace_id,"dir":dir,
                "is_error":result.is_error,"html_url":result.content["html_url"],"created":result.content["created"],"error":result.content["error"],"by":by});
            store::append_event(tx, stale.run_id, "pull_request_settled", event.clone()).await?;
            Ok(Some(event))
        }
    }
}

async fn record_file(tx: &mut SqliteConnection, stale: &Stale, observed: &Value, by: Value) -> Result<Option<Value>> {
    let name = stale.call.name.as_str();
    let sha = observed["sha256"].as_str().unwrap_or("missing");
    let ended = format!("The run ended before Buildr confirmed this {name}; its file was read back afterwards");
    let state = observed["state"].as_str().unwrap_or("unknown");
    let (message, disposition) = match state {
        "applied" => (format!("{ended} and holds the {name}'s result, so it applied."), "remote_finished"),
        "unapplied" => (format!("{ended} and still holds the original it expected (sha256 {sha}), so it was not applied."), "remote_not_started"),
        _ if observed["reason"] == HIBERNATED => (format!("The run ended before Buildr confirmed this {name}, and its workspace hibernated after the run ended, so nothing is in flight; the file was not read back (that would wake the workspace), so whether it applied cannot be told: read the file before relying on it."), "remote_unknown_settled"),
        _ => (format!("{ended} and holds neither its result nor the original it expected (sha256 {sha}). Nothing is in flight, but whether it ever applied cannot be told: read the file before relying on it."), "remote_unknown_settled"),
    };
    let applied = state == "applied";
    let mut content = json!({"path":observed["path"],"sha256":observed["sha256"],"state":state,"settled":true});
    if let Some(reason) = observed["reason"].as_str() {
        content["reason"] = json!(reason);
    }
    content[if applied { "message" } else { "error" }] = json!(message);
    let result = ToolResult { content, is_error: !applied, remote_job_id: None, disposition: Some(disposition.into()) };
    let value = serde_json::to_value(&result)?;
    let dir = stale.checkout.as_ref().map(|c| c.dir.clone());
    let checkpoint = json!({"tool_call_id":stale.call.id,"workspace_id":stale.workspace_id,"dir":dir,"phase":"completed","result":value,"settled":true});
    let changed = sqlx::query(
        "UPDATE tool_invocations SET state='completed',result=$3,checkpoint=$4 WHERE run_id=$1 AND call_id=$2
          AND state IN ('indeterminate','started') AND COALESCE(json_extract(checkpoint,'$.phase'),'') IN ('dispatching','reconciling')
          AND EXISTS(SELECT 1 FROM runs r WHERE r.id=tool_invocations.run_id AND r.status IN ('succeeded','failed','cancelled'))",
    )
    .bind(db::id(stale.run_id))
    .bind(&stale.call.id)
    .bind(&value)
    .bind(&checkpoint)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    if changed != 1 {
        return Ok(None);
    }
    store::replace_context_result(tx, stale.session_id, &stale.call.id, &result).await?;
    let event = json!({"tool_call_id":stale.call.id,"tool":name,"workspace_id":stale.workspace_id,"dir":dir,"path":observed["path"],
        "state":state,"sha256":observed["sha256"],"reason":observed["reason"],"disposition":disposition,"by":by});
    store::append_event(tx, stale.run_id, "file_mutation_settled", event.clone()).await?;
    Ok(Some(event))
}
