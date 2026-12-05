//! Settling file mutations left unresolved by runs that have ended. A `write`/`edit`
//! whose outcome Buildr never confirmed stays an `indeterminate` (or `started`)
//! invocation when its run is cancelled, fails or ends; it then counts as an unresolved
//! remote effect forever, so its session never becomes idle and keeps its checkout
//! leases. The file helper runs synchronously under the per-file lock, so once the run
//! has ended the file's state is final: reading it back with the helper's read-only
//! `mutation_state` settles the call. Nothing is ever re-dispatched. Callers collect
//! candidates and record settlements in short transactions and read the files back
//! between them, holding none.
use crate::{
    db::{self, RowExt},
    store,
};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use sqlx::{Row, SqliteConnection};
use starkbot_buildr::ToolExecutor;
use starkbot_core::{Checkout, Message, ToolCall, ToolContext, ToolResult};
use uuid::Uuid;

/// Which unresolved file mutations to settle.
pub enum Scope {
    /// Those of other sessions holding a checkout lease in `workspace` (lease checks).
    Holders { workspace: Uuid, except: Uuid },
    /// Those of one run (explicit reconciliation).
    Run(Uuid),
}

/// A `write`/`edit` of an ended run whose outcome was never recorded, and the checkout
/// its file is in (`None` when it can no longer be told which).
pub struct Stale {
    pub run_id: Uuid,
    pub session_id: Uuid,
    pub call: ToolCall,
    pub workspace_id: Uuid,
    pub checkout: Option<Checkout>,
}

/// Unresolved `write`/`edit` invocations of cancelled, failed or succeeded runs in
/// `scope` that were dispatched (a `dispatching` or `reconciling` checkpoint naming
/// their workspace). The checkout is the one the checkpoint names; older checkpoints
/// name none, so it is resolved as the call was: from the checkouts recorded before it.
pub async fn stale(tx: &mut SqliteConnection, scope: &Scope) -> Result<Vec<Stale>> {
    let (run, workspace, except) = match scope {
        Scope::Holders { workspace, except } => (None, Some(*workspace), Some(*except)),
        Scope::Run(run) => (Some(*run), None, None),
    };
    let rows = sqlx::query(
        "SELECT i.run_id,r.session_id,i.call,i.checkpoint,i.created_at FROM tool_invocations i JOIN runs r ON r.id=i.run_id
          WHERE r.status IN ('succeeded','failed','cancelled') AND i.state IN ('indeterminate','started')
          AND json_extract(i.call,'$.name') IN ('write','edit') AND json_extract(i.checkpoint,'$.job_id') IS NULL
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
    for row in rows {
        let checkpoint: Value = row.try_get("checkpoint")?;
        let call: ToolCall = serde_json::from_value(row.try_get("call")?)?;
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
                    run_id: row.uuid("run_id")?,
                    workspace_id: Some(workspace_id),
                    checkouts: recorded,
                    bot_workspace: None,
                };
                let requested = call.arguments.get("repo").and_then(Value::as_str);
                starkbot_buildr::resolve_checkout(requested, &context).ok().cloned()
            }
        };
        found.push(Stale { run_id: row.uuid("run_id")?, session_id: row.uuid("session_id")?, call, workspace_id, checkout });
    }
    Ok(found)
}

/// Why a settlement had no read-back: a hibernated workspace (checkpointed and stopped)
/// runs no helper, so an ended run's unconfirmed mutation is no longer in flight.
const HIBERNATED: &str = "workspace hibernated after the run ended";

/// The file state of `stale` (read-only; no transaction may be held): read back, or,
/// when its workspace is hibernated, `unknown` with no read-back and `reason`, so a
/// settlement never wakes the workspace (that costs compute and needs approval).
pub async fn observe(executor: &ToolExecutor, stale: &Stale) -> Result<Value> {
    let workspace = executor.workspace_status(stale.workspace_id).await?;
    if workspace["status"] == "hibernated" {
        return Ok(json!({"path":stale.call.arguments["path"],"sha256":null,"bytes":null,"state":"unknown","reason":HIBERNATED}));
    }
    let checkout = stale.checkout.as_ref().context("the checkout this call wrote to can no longer be determined")?;
    executor.file_state(stale.workspace_id, checkout, &stale.call).await
}

/// Record the settlement of `stale` from its `observed` state, only if it is
/// still unresolved and its run still ended: the invocation completes with the matching
/// disposition, the session's context carries the settled result instead of the unknown
/// one, and `file_mutation_settled` (with `by`) is recorded on its run. Returns the event.
/// Runs inside the caller's write transaction, which re-checks every condition.
pub async fn record(tx: &mut SqliteConnection, stale: &Stale, observed: &Value, by: Value) -> Result<Option<Value>> {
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
    let context: Option<Value> = sqlx::query_scalar("SELECT context FROM sessions WHERE id=$1")
        .bind(db::id(stale.session_id))
        .fetch_one(&mut *tx)
        .await?;
    if let Some(context) = context {
        let mut messages: Vec<Message> = serde_json::from_value(context)?;
        let text = serde_json::to_string(&result)?;
        let mut replaced = false;
        for message in messages.iter_mut().filter(|m| m.tool_call_id.as_deref() == Some(stale.call.id.as_str())) {
            message.text = text.clone();
            message.is_error = result.is_error;
            replaced = true;
        }
        if replaced {
            sqlx::query("UPDATE sessions SET context=$2,updated_at=$3 WHERE id=$1")
                .bind(db::id(stale.session_id))
                .bind(serde_json::to_value(messages)?)
                .bind(db::ts(db::now()))
                .execute(&mut *tx)
                .await?;
        }
    }
    let event = json!({"tool_call_id":stale.call.id,"tool":name,"workspace_id":stale.workspace_id,"dir":dir,"path":observed["path"],
        "state":state,"sha256":observed["sha256"],"reason":observed["reason"],"disposition":disposition,"by":by});
    store::append_event(tx, stale.run_id, "file_mutation_settled", event.clone()).await?;
    Ok(Some(event))
}
