//! The executing run's durable side: every agent event, message, tool invocation,
//! checkpoint and approval goes through the run's [`Fence`] (a `BEGIN IMMEDIATE`
//! transaction that re-checks the scheduler lease, token and run status), so a run that
//! lost its lease writes nothing. Transactions stay short: no write transaction is held
//! across a model or Buildr request, so the lease heartbeat is never starved.
//!
//! Tool calls are journaled in `tool_invocations` (`prepared` → `started` → `completed`
//! or `indeterminate`): a dispatched call is never repeated, a checkpoint records the
//! remote job or publication it started, and an interrupted mutation without one pauses
//! the run for reconciliation. Exact-action approvals bind the call and its durable
//! binding (actor, connections, workspace, target, injected secrets) by digest.
//!
//! Secrets Store values a shell call injects ([`crate::secret_use`]) join the run's
//! redaction set ([`RunRuntime::config`]) before dispatch, so they are scrubbed from
//! tool results, events, messages and the stored context like connection keys.
use crate::{
    AppState,
    db::{self, RowExt},
    store::{self, Fence},
    validate,
};
use anyhow::{Result, bail};
use async_trait::async_trait;
use serde_json::{Value, json};
use sqlx::{Row, SqliteConnection};
use starkbot_agent::{Runtime, ToolAction};
use starkbot_buildr::{IndeterminateError, RemoteError, RemoteEvents, SecretEnv, ToolExecutor};
use starkbot_core::{Checkout, Message, Permission, Session, SessionMode, ToolCall, ToolContext, ToolResult};
use std::{
    collections::BTreeMap,
    sync::{Arc, RwLock},
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

/// How long an exact-action approval request stays open.
const APPROVAL_TTL: chrono::Duration = chrono::Duration::minutes(30);
/// Plan reviews take longer than exact-action approvals.
const PLAN_REVIEW_TTL: chrono::Duration = chrono::Duration::days(7);

/// Validated `propose_plan` arguments: `(title, body)`.
pub fn plan_arguments(call: &ToolCall) -> Result<(String, String), String> {
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Plan {
        title: String,
        body: String,
    }
    let plan: Plan = serde_json::from_value(call.arguments.clone()).map_err(|e| format!("invalid propose_plan arguments: {e}"))?;
    let title = plan.title.trim();
    if title.is_empty() || title.chars().count() > 120 || title.contains(['\n', '\r']) {
        return Err("propose_plan title must be one line of 1..=120 characters".into());
    }
    if plan.body.trim().is_empty() || plan.body.len() > 65_536 {
        return Err("propose_plan body must contain 1..=65536 bytes of Markdown".into());
    }
    Ok((title.to_owned(), plan.body))
}
/// Error result text for a denied or expired approval; the reviewer's note reaches the agent.
pub fn denial_message(tool: &str, denied: bool, note: Option<&str>) -> String {
    match (tool == "propose_plan", denied, note) {
        (true, true, Some(note)) => format!("Plan rejected by user: {note}. Revise and call propose_plan again."),
        (true, true, None) => "Plan rejected by user. Revise and call propose_plan again.".into(),
        (true, false, _) => "Plan review expired before approval. Ask the user to review the plan again or call propose_plan again.".into(),
        (false, true, Some(note)) => format!(
            "Owner denied this exact action; action was not executed. Owner note: {note}. Do not repeat this action without new owner input."
        ),
        (false, true, None) => {
            "Owner denied this exact action; action was not executed. Do not repeat this action without new owner input.".into()
        }
        (false, false, _) => {
            "Exact-action approval expired; action was not executed. Do not repeat this action without new owner input.".into()
        }
    }
}
/// Whether auto mode may stand in for an exact-action approval: the session requested the
/// permission, it is not `publish_repository`, and the call injects no secrets (plan
/// review and checkout adoption are never allowed).
fn auto_covers(requested: &starkbot_core::Policy, permission: &Permission, secrets: &[String]) -> bool {
    requested.allows(permission) && *permission != Permission::RepositoryPublish && secrets.is_empty()
}
fn permission_name(permission: &Permission) -> String {
    format!("{permission:?}").to_lowercase()
}
/// Whether the approver pinned on an approval row still holds control authority.
async fn approver_authorized(tx: &mut SqliteConnection, row: &sqlx::sqlite::SqliteRow) -> Result<bool> {
    store::actor_authorized(
        tx,
        row.opt_uuid("resolved_by")?,
        row.try_get("approver_user_version")?,
        row.opt_uuid("approver_credential_id")?,
        row.try_get::<Option<String>, _>("approver_credential_kind")?.as_deref(),
    )
    .await
}
/// Whether the session has a publication transition that has not succeeded.
async fn publication_unresolved(tx: &mut SqliteConnection, session_id: Uuid) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM session_publications WHERE session_id=$1 AND json_extract(state,'$.stage')<>'succeeded')",
    )
    .bind(db::id(session_id))
    .fetch_one(&mut *tx)
    .await?)
}
async fn journal_call(
    tx: &mut SqliteConnection,
    fence: &Fence,
    call: &ToolCall,
    digest: &str,
    permission: &str,
    or_ignore: bool,
) -> Result<()> {
    let sql = if or_ignore {
        "INSERT INTO tool_invocations(run_id,call_id,call,digest,permission,state,fence,created_at) VALUES($1,$2,$3,$4,$5,'prepared',$6,$7) ON CONFLICT DO NOTHING"
    } else {
        "INSERT INTO tool_invocations(run_id,call_id,call,digest,permission,state,fence,created_at) VALUES($1,$2,$3,$4,$5,'prepared',$6,$7)"
    };
    sqlx::query(sql)
        .bind(db::id(fence.run_id))
        .bind(&call.id)
        .bind(serde_json::to_value(call)?)
        .bind(digest)
        .bind(permission)
        .bind(fence.token)
        .bind(db::ts(db::now()))
        .execute(&mut *tx)
        .await?;
    Ok(())
}
async fn request_approval(
    tx: &mut SqliteConnection,
    run_id: Uuid,
    call: &ToolCall,
    digest: String,
    binding: Value,
    ttl: chrono::Duration,
) -> Result<Uuid> {
    let id = Uuid::new_v4();
    let now = db::now();
    sqlx::query("INSERT INTO approvals(id,run_id,call_id,tool_call,digest,binding,status,expires_at,created_at) VALUES($1,$2,$3,$4,$5,$6,'pending',$7,$8)")
        .bind(db::id(id))
        .bind(db::id(run_id))
        .bind(&call.id)
        .bind(serde_json::to_value(call)?)
        .bind(digest)
        .bind(binding)
        .bind(db::ts(now + ttl))
        .bind(db::ts(now))
        .execute(&mut *tx)
        .await?;
    Ok(id)
}
/// Synthetic tool name of an orphaned-checkout adoption approval (`<call-id>:adopt`).
pub const ADOPTION_TOOL: &str = "adopt_checkout";
/// Orphaned-checkout gate outcome for one lease-taking call.
enum Adoption {
    Proceed,
    /// The lease was adopted for this call; the notice joins its tool result.
    Adopted(Value),
    Stop(ToolAction),
}
/// Tells the agent it now owns pre-existing uncommitted changes.
fn with_adoption(mut result: ToolResult, notice: &Option<Value>) -> ToolResult {
    if let Some(notice) = notice {
        match result.content.as_object_mut() {
            Some(object) => {
                object.insert("adopted_checkout".into(), notice.clone());
            }
            None => result.content = json!({"result":result.content,"adopted_checkout":notice}),
        }
    }
    result
}
pub struct RunRuntime {
    pub state: AppState,
    pub session: Session,
    pub fence: Fence,
    /// The run's redaction set: `state.config` plus the Secrets Store values this run has
    /// injected so far. Every write of model-visible or stored data redacts with it.
    config: RwLock<Arc<crate::config::Config>>,
    text: tokio::sync::Mutex<TextBatch>,
}
struct TextBatch {
    buffer: String,
    last_flush: Instant,
}
impl RunRuntime {
    pub fn new(state: AppState, session: Session, fence: Fence) -> Self {
        Self {
            config: RwLock::new(state.config.clone()),
            state,
            session,
            fence,
            text: tokio::sync::Mutex::new(TextBatch { buffer: String::new(), last_flush: Instant::now() - Duration::from_millis(100) }),
        }
    }
    /// The run's configuration to redact with: `state.config` whose `secrets` also hold
    /// every Secrets Store value this run injected.
    pub fn config(&self) -> Arc<crate::config::Config> {
        self.config.read().expect("redaction config lock").clone()
    }
    /// Adds `(name, value)` pairs this run injected to its redaction set; a later tool
    /// call naming one of them is refused.
    fn redact_also(&self, values: &BTreeMap<String, String>) {
        let mut current = self.config.write().expect("redaction config lock");
        *current = crate::secret_use::with_values(&current, values.iter().map(|(name, value)| (name.clone(), value.clone(), true)).collect());
    }
    pub async fn flush_text(&self) -> Result<()> {
        let text = {
            let mut batch = self.text.lock().await;
            batch.last_flush = Instant::now();
            std::mem::take(&mut batch.buffer)
        };
        if !text.is_empty() {
            self.persist_event("text_delta", json!({"text":text})).await?;
        }
        Ok(())
    }
    async fn persist_event(&self, kind: &str, data: Value) -> Result<()> {
        let data = if matches!(kind, "message" | "task_message") && data.get("message").is_some_and(Value::is_object) {
            let message: Message = serde_json::from_value(data["message"].clone())?;
            let mut data = data;
            data["message"] = serde_json::to_value(store::sanitize_message(&message, &self.config()))?;
            data
        } else {
            store::sanitize(&data, &self.config())
        };
        let mut tx = self.fence.transaction().await?;
        if kind == "usage" {
            let count = |key: &str| data[key].as_u64().unwrap_or(0) as i64;
            sqlx::query(
                "UPDATE runs SET usage=json_object(
                   'input_tokens',COALESCE(CAST(json_extract(usage,'$.input_tokens') AS INTEGER),0)+$2,
                   'output_tokens',COALESCE(CAST(json_extract(usage,'$.output_tokens') AS INTEGER),0)+$3,
                   'cache_read_tokens',COALESCE(CAST(json_extract(usage,'$.cache_read_tokens') AS INTEGER),0)+$4,
                   'cache_write_tokens',COALESCE(CAST(json_extract(usage,'$.cache_write_tokens') AS INTEGER),0)+$5) WHERE id=$1",
            )
            .bind(db::id(self.fence.run_id))
            .bind(count("input_tokens"))
            .bind(count("output_tokens"))
            .bind(count("cache_read_tokens"))
            .bind(count("cache_write_tokens"))
            .execute(&mut *tx)
            .await?;
        }
        store::append_event(&mut tx, self.fence.run_id, kind, data).await?;
        tx.commit().await?;
        Ok(())
    }
    pub async fn binding(&self) -> Result<ToolContext> {
        let mut tx = self.fence.transaction().await?;
        let context = store::tool_context(&mut tx, self.session.id, self.fence.run_id).await?;
        tx.commit().await?;
        Ok(context)
    }
    /// Settle `write`/`edit` calls left unresolved by ended runs of other sessions holding
    /// checkout leases in this workspace, by reading their files back (never
    /// re-dispatching), so such a holder becomes idle instead of blocking forever. Runs
    /// before a call that meets leases (shell, lease-taking calls, listings, attach) when
    /// a holder is unreconciled; remote reads hold no transaction. Whatever cannot be
    /// settled stays unreconciled. Returns whether anything was settled.
    async fn settle_lease_holders(&self, call: &ToolCall, context: &ToolContext) -> Result<bool> {
        let Some(executor) = self.state.executor.as_ref() else { return Ok(false) };
        let unreconciled = context.checkouts.iter().any(|c| c.lease.as_ref().is_some_and(|lease| lease.holder == "unreconciled"));
        let attach = call.name == "workspace_create" && context.workspace_id.is_none();
        let meets_leases = matches!(call.name.as_str(), "bash" | "build" | "test" | "serve" | "repo_list")
            || ToolExecutor::lease_target(call, context).is_some();
        let Some(workspace) = context.workspace_id.or(context.bot_workspace).filter(|_| attach || (unreconciled && meets_leases)) else {
            return Ok(false);
        };
        let stale = {
            let mut tx = self.fence.transaction().await?;
            let stale = crate::settle::stale(&mut tx, &crate::settle::Scope::Holders { workspace, except: self.session.id }).await?;
            tx.commit().await?;
            stale
        };
        let mut settled = false;
        for item in &stale {
            let observed = match crate::settle::observe(executor, item).await {
                Ok(observed) => observed,
                Err(error) => {
                    tracing::warn!(run_id = %item.run_id, call_id = %item.call.id, "could not settle an unresolved file mutation: {error}");
                    continue;
                }
            };
            let mut tx = self.fence.transaction().await?;
            let by = json!({"by":"lease_check","session_id":self.session.id,"run_id":self.fence.run_id,"tool_call_id":call.id});
            settled |= crate::settle::record(&mut tx, item, &observed, by).await?.is_some();
            tx.commit().await?;
        }
        Ok(settled)
    }
    /// Orphaned-checkout adoption: a lease-taking call whose target checkout has a dirty
    /// tree whose lease is free (changes nobody owns, e.g. restored by a stale workspace
    /// checkpoint) or held by an idle session (no active run, no unresolved effects)
    /// waits for the user's exact approval to adopt them. Never granted by policy.
    /// Approval is re-verified in the fenced write transaction (same holder, still idle,
    /// fingerprint unchanged) before the lease is compare-and-set to this session. A
    /// lease of an active session is never adopted (the executor refuses, naming it).
    async fn adoption_gate(&self, call: &ToolCall, context: &ToolContext, permission: &Permission, digest: &str) -> Result<Adoption> {
        let (Some(executor), Some(workspace)) = (self.state.executor.as_ref(), context.workspace_id) else {
            return Ok(Adoption::Proceed);
        };
        let Some(checkout) = ToolExecutor::lease_target(call, context) else { return Ok(Adoption::Proceed) };
        let Some(label) = checkout.repo.clone() else { return Ok(Adoption::Proceed) };
        let held_by_me = checkout.lease_session_id == Some(self.session.id);
        let previous = checkout.lease_session_id.filter(|_| !held_by_me);
        let run = self.fence.run_id;
        let adopt_id = format!("{}:adopt", call.id);
        let approval = {
            let mut tx = self.fence.transaction().await?;
            let state: Option<String> = sqlx::query_scalar("SELECT state FROM tool_invocations WHERE run_id=$1 AND call_id=$2")
                .bind(db::id(run))
                .bind(&call.id)
                .fetch_optional(&mut *tx)
                .await?;
            if state.is_some_and(|state| state != "prepared") {
                return Ok(Adoption::Proceed);
            }
            if held_by_me {
                // Adopted for this very call before a later pause (e.g. its own approval):
                // the tool result still carries the adoption notice.
                let notice: Option<Value> = sqlx::query_scalar(
                    "SELECT json_extract(result,'$.content') FROM tool_invocations WHERE run_id=$1 AND call_id=$2 AND state='completed' AND json_extract(result,'$.content.adopted')=1",
                )
                .bind(db::id(run))
                .bind(&adopt_id)
                .fetch_optional(&mut *tx)
                .await?;
                return Ok(notice.map_or(Adoption::Proceed, Adoption::Adopted));
            }
            if publication_unresolved(&mut tx, self.session.id).await?
                || store::has_unresolved(&mut tx, self.session.id, Some(run), Some(&call.id)).await?
            {
                return Ok(Adoption::Proceed);
            }
            if let Some(holder) = previous
                && !store::session_idle(&mut tx, holder).await?
            {
                return Ok(Adoption::Proceed);
            }
            sqlx::query("SELECT * FROM approvals WHERE run_id=$1 AND call_id=$2")
                .bind(db::id(run))
                .bind(&adopt_id)
                .fetch_optional(&mut *tx)
                .await?
        };
        let from = previous.map(|holder| format!(" from session {holder}")).unwrap_or_default();
        let declined = |reason: &str| {
            ToolResult::error(format!(
                "{reason} The uncommitted changes{from} in checkout {label} (dir {}) stay as they are and this call was not executed. Do not work around it; tell the user the checkout needs their decision (approve adopting the changes, or have them committed or discarded).",
                checkout.dir
            ))
        };
        let Some(row) = approval else {
            // Read-only inventory, outside any transaction; failures fall through so the
            // tool reports them.
            let Ok(changes) = executor.checkout_changes(workspace, checkout).await else { return Ok(Adoption::Proceed) };
            if changes["clean"] == true {
                return Ok(Adoption::Proceed);
            }
            let files: Vec<Value> = changes["files"]
                .as_array()
                .into_iter()
                .flatten()
                .take(200)
                .map(|entry| json!({"status":store::truncate(entry["status"].as_str().unwrap_or(""), 4),"path":store::truncate(entry["path"].as_str().unwrap_or(""), 500)}))
                .collect();
            let adoption = ToolCall {
                id: adopt_id,
                name: ADOPTION_TOOL.into(),
                arguments: json!({
                    "repo":label,"dir":checkout.dir,"workspace_id":workspace,
                    "branch":changes["branch"].as_str().map(|branch| store::truncate(branch, 255)),
                    "files":files,"files_total":changes["files_total"].as_u64().unwrap_or(files.len() as u64),
                    "fingerprint":changes["fingerprint"],"for_call":{"id":call.id,"name":call.name},"previous":previous,
                }),
            };
            let mut tx = self.fence.transaction().await?;
            if !store::run_authorized(&mut tx, run).await? {
                bail!("initiating authority or integration was revoked before tool dispatch");
            }
            // The original call is journaled too, so its eventual outcome is recorded.
            journal_call(&mut tx, &self.fence, call, digest, &permission_name(permission), true).await?;
            let adoption_permission = permission_name(&Permission::CheckoutAdoption);
            let adoption_digest = store::digest(&serde_json::to_value(&adoption)?)?;
            journal_call(&mut tx, &self.fence, &adoption, &adoption_digest, &adoption_permission, false).await?;
            let binding = store::approval_binding(&mut tx, run, context, &adoption).await?;
            let approval_digest = store::digest(&json!({"call":adoption,"binding":binding}))?;
            let id = request_approval(&mut tx, run, &adoption, approval_digest, binding, APPROVAL_TTL).await?;
            store::append_event(
                &mut tx,
                run,
                "approval_requested",
                store::sanitize(&json!({"approval_id":id,"tool_call":adoption,"permission":adoption_permission}), &self.config()),
            )
            .await?;
            tx.commit().await?;
            return Ok(Adoption::Stop(ToolAction::AwaitingInput(match previous {
                Some(holder) => format!(
                    "Awaiting the user's approval to take over {} uncommitted change(s) in checkout {label} from idle session {holder}; the call continues after approval.",
                    adoption.arguments["files_total"]
                ),
                None => format!(
                    "Awaiting the user's approval to adopt {} uncommitted change(s) in checkout {label} that no session owns; the call continues after approval.",
                    adoption.arguments["files_total"]
                ),
            })));
        };
        let approval_id = row.uuid("id")?;
        let status: String = row.try_get("status")?;
        let expired = row.time("expires_at")? <= db::now();
        let adoption: ToolCall = serde_json::from_value(row.try_get("tool_call")?)?;
        match status.as_str() {
            "pending" if !expired => {
                return Ok(Adoption::Stop(ToolAction::AwaitingInput(format!(
                    "Awaiting the user's approval to adopt the uncommitted changes in checkout {label}."
                ))));
            }
            "denied" => {
                let note = row.try_get::<Option<String>, _>("note")?.map(|note| format!(" Owner note: {note}.")).unwrap_or_default();
                return self
                    .refuse_adoption(call, &adoption.id, approval_id, "adoption declined", declined(&format!("The user declined adopting these changes.{note}")))
                    .await;
            }
            "approved" => {}
            "consumed" => {
                return self
                    .refuse_adoption(
                        call,
                        &adoption.id,
                        approval_id,
                        "adoption already used",
                        declined("This adoption approval was already used and the lease has since been released; repeat the call to ask again."),
                    )
                    .await;
            }
            _ => {
                return self
                    .refuse_adoption(
                        call,
                        &adoption.id,
                        approval_id,
                        "adoption approval expired",
                        declined("The adoption approval expired before it was granted; repeat the call to ask again."),
                    )
                    .await;
            }
        }
        let authorized = {
            let mut tx = self.fence.transaction().await?;
            let approver = approver_authorized(&mut tx, &row).await?;
            let binding = store::approval_binding(&mut tx, run, context, &adoption).await?;
            let digest_matches = row.try_get::<String, _>("digest")? == store::digest(&json!({"call":adoption,"binding":binding}))?;
            tx.commit().await?;
            approver && !expired && digest_matches
        };
        if !authorized {
            return self
                .refuse_adoption(
                    call,
                    &adoption.id,
                    approval_id,
                    "adoption approval no longer valid",
                    declined("The adoption approval expired or its approver or binding changed; repeat the call to ask again."),
                )
                .await;
        }
        let changed = || {
            declined(&format!(
                "The checkout changed since you approved (its uncommitted changes differ from the approved fingerprint, or another session took its lease); nothing was adopted. Review again: repeat the call to request a new approval for checkout {label}."
            ))
        };
        // Re-inspect the tree outside any transaction, then re-verify everything in one
        // fenced write transaction before the compare-and-set.
        let Ok(changes) = executor.checkout_changes(workspace, checkout).await else {
            return self.refuse_adoption(call, &adoption.id, approval_id, "checkout could not be re-inspected", changed()).await;
        };
        let mut tx = self.fence.transaction().await?;
        let still_approved: Option<String> = sqlx::query_scalar("SELECT status FROM approvals WHERE id=$1")
            .bind(db::id(approval_id))
            .fetch_optional(&mut *tx)
            .await?;
        let bound = sqlx::query("SELECT workspace_id FROM sessions WHERE id=$1")
            .bind(db::id(self.session.id))
            .fetch_one(&mut *tx)
            .await?
            .opt_uuid("workspace_id")?;
        // The holder the user approved taking over (none for an orphaned tree).
        let approved_previous: Option<Uuid> = serde_json::from_value(adoption.arguments["previous"].clone()).unwrap_or(None);
        let lease: Option<Option<Uuid>> = sqlx::query("SELECT lease_session_id FROM workspace_checkouts WHERE workspace_id=$1 AND dir=$2 AND repo=$3")
            .bind(db::id(workspace))
            .bind(&checkout.dir)
            .bind(&label)
            .fetch_optional(&mut *tx)
            .await?
            .map(|row| row.opt_uuid("lease_session_id"))
            .transpose()?;
        let holder_idle = match approved_previous {
            Some(holder) => store::session_idle(&mut tx, holder).await?,
            None => true,
        };
        let unchanged = still_approved.as_deref() == Some("approved")
            && bound == Some(workspace)
            && lease == Some(approved_previous)
            && holder_idle
            && changes["clean"] == false
            && changes["fingerprint"] == adoption.arguments["fingerprint"]
            && !store::workspace_busy(&mut tx, workspace, run).await?;
        if !unchanged {
            drop(tx);
            return self.refuse_adoption(call, &adoption.id, approval_id, "checkout changed since approval", changed()).await;
        }
        sqlx::query("UPDATE workspace_checkouts SET lease_session_id=$3 WHERE workspace_id=$1 AND dir=$2 AND lease_session_id IS $4")
            .bind(db::id(workspace))
            .bind(&checkout.dir)
            .bind(db::id(self.session.id))
            .bind(db::opt_id(approved_previous))
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE approvals SET status='consumed' WHERE id=$1").bind(db::id(approval_id)).execute(&mut *tx).await?;
        let files = adoption.arguments["files"].clone();
        // Adoption changes no branch or HEAD: say where the tree stands so the model knows its base.
        let head = changes["head"]["sha"].as_str().unwrap_or("unknown").to_owned();
        let on = match changes["branch"].as_str() {
            Some(branch) => format!("branch {} at {head}", store::truncate(branch, 255)),
            None => format!("a detached HEAD at {head}"),
        };
        let base = &changes["base"];
        let relation = match (base["base"].as_str(), base["known"] == true) {
            (Some(name), true) => format!("{} commit(s) ahead of and {} behind {name} (as of its last fetch)", base["ahead"], base["behind"]),
            (Some(name), false) => format!("its relation to {name} is unknown (not fetched)"),
            _ => "its default branch is unknown".to_owned(),
        };
        let notice = json!({
            "adopted":true,"repo":label,"dir":checkout.dir,"files":files,"files_total":adoption.arguments["files_total"],
            "branch":changes["branch"],"head":head,"base":base,
            "notice":format!("With the user's approval this session now holds checkout {label} (dir {}) together with pre-existing uncommitted changes it did not make{} (listed in files). Its branch and HEAD were not changed: it is on {on}, {relation}; a commit builds on that, so check it is the base you want. Review the changes (git diff, read) before committing: commit them deliberately if they belong to the task, or discard them with bash `git checkout -- <paths>` (deleting untracked files) if they do not.", checkout.dir, approved_previous.map(|holder| format!(", left by session {holder}")).unwrap_or_default()),
        });
        sqlx::query("UPDATE tool_invocations SET state='completed',result=$3 WHERE run_id=$1 AND call_id=$2")
            .bind(db::id(run))
            .bind(&adoption.id)
            .bind(serde_json::to_value(ToolResult::success(notice.clone()))?)
            .execute(&mut *tx)
            .await?;
        store::append_event(
            &mut tx,
            run,
            "checkout_adopted",
            json!({
                "tool_call_id":call.id,"approval_id":approval_id,"workspace_id":workspace,"repo":label,"dir":checkout.dir,
                "files":files,"files_total":adoption.arguments["files_total"],"fingerprint":adoption.arguments["fingerprint"],"previous":approved_previous,
            }),
        )
        .await?;
        tx.commit().await?;
        Ok(Adoption::Adopted(notice))
    }
    /// Ends an adoption request without adopting: the approval can no longer be used,
    /// and the original call completes with `result`; the lease stays as it is.
    async fn refuse_adoption(&self, call: &ToolCall, adoption_id: &str, approval_id: Uuid, reason: &str, result: ToolResult) -> Result<Adoption> {
        let mut tx = self.fence.transaction().await?;
        sqlx::query("UPDATE approvals SET status='expired' WHERE id=$1 AND status IN ('pending','approved')")
            .bind(db::id(approval_id))
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE tool_invocations SET state='completed',result=$3 WHERE run_id=$1 AND call_id=$2")
            .bind(db::id(self.fence.run_id))
            .bind(adoption_id)
            .bind(serde_json::to_value(ToolResult::error(reason))?)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(Adoption::Stop(self.complete(call, result).await?))
    }
    async fn complete(&self, call: &ToolCall, mut result: ToolResult) -> Result<ToolAction> {
        if self.state.shutdown.is_cancelled() {
            bail!("server shutdown leaves this tool pending for durable recovery");
        }
        result.content = store::sanitize(&result.content, &self.config());
        let value = serde_json::to_value(&result)?;
        let mut tx = self.fence.transaction().await?;
        let unresolved = store::unresolved_result(&result);
        sqlx::query("UPDATE tool_invocations SET state=$4,result=$3 WHERE run_id=$1 AND call_id=$2")
            .bind(db::id(self.fence.run_id))
            .bind(&call.id)
            .bind(&value)
            .bind(if unresolved { "indeterminate" } else { "completed" })
            .execute(&mut *tx)
            .await?;
        if let Some(job_id) = &result.remote_job_id {
            // Shallow merge into the run's remote job record (later keys win).
            let current: Option<Value> = sqlx::query_scalar("SELECT remote_job FROM runs WHERE id=$1")
                .bind(db::id(self.fence.run_id))
                .fetch_one(&mut *tx)
                .await?;
            let mut remote = current.filter(Value::is_object).unwrap_or_else(|| json!({}));
            for (key, item) in [
                ("job_id", json!(job_id)),
                ("tool_call_id", json!(call.id)),
                ("phase", json!(if unresolved { "unknown" } else { "completed" })),
                ("result", value.clone()),
            ] {
                remote[key] = item;
            }
            sqlx::query("UPDATE runs SET remote_job=$2 WHERE id=$1")
                .bind(db::id(self.fence.run_id))
                .bind(remote)
                .execute(&mut *tx)
                .await?;
        }
        let kind = if call.id.contains(":child:") { "task_tool_result" } else { "tool_result" };
        store::append_event(&mut tx, self.fence.run_id, kind, json!({"tool_call_id":call.id,"result":value})).await?;
        tx.commit().await?;
        Ok(ToolAction::Completed(result))
    }
    async fn pause(&self, call: &ToolCall, message: &str, indeterminate: bool) -> Result<ToolAction> {
        let mut tx = self.fence.transaction().await?;
        if indeterminate {
            sqlx::query("UPDATE tool_invocations SET state='indeterminate' WHERE run_id=$1 AND call_id=$2")
                .bind(db::id(self.fence.run_id))
                .bind(&call.id)
                .execute(&mut *tx)
                .await?;
        }
        store::append_event(
            &mut tx,
            self.fence.run_id,
            "error",
            json!({"tool_call_id":call.id,"code":if indeterminate {"indeterminate_mutation"} else {"dependency_blocked"},"message":message}),
        )
        .await?;
        tx.commit().await?;
        Ok(ToolAction::AwaitingInput(message.into()))
    }
    /// Appends `value` (a message) to the session's model context.
    async fn append_context(&self, tx: &mut SqliteConnection, value: &Value) -> Result<()> {
        sqlx::query("UPDATE sessions SET context=json_insert(COALESCE(context,'[]'),'$[#]',json($2)),updated_at=$3 WHERE id=$1")
            .bind(db::id(self.session.id))
            .bind(value)
            .bind(db::ts(db::now()))
            .execute(&mut *tx)
            .await?;
        Ok(())
    }
}
#[async_trait]
impl Runtime for RunRuntime {
    async fn authorize_effect(&self) -> Result<()> {
        self.fence.effect_check().await
    }
    async fn workspace_id(&self) -> Result<Option<Uuid>> {
        // The effective binding: a shared workspace this run may not reuse is unbound.
        Ok(self.binding().await?.workspace_id)
    }
    async fn checkout_target(&self, call: &ToolCall) -> Result<Option<(Uuid, String)>> {
        if !starkbot_buildr::repo_scoped(call) {
            return Ok(None);
        }
        let context = self.binding().await?;
        Ok(context.workspace_id.zip(starkbot_buildr::targeted_checkout(call, &context).map(|checkout| checkout.dir.clone())))
    }
    async fn emit(&self, kind: &str, data: Value) -> Result<()> {
        if kind == "text_delta" {
            let Some(text) = data["text"].as_str() else {
                bail!("text_delta must contain text");
            };
            let ready = {
                let mut batch = self.text.lock().await;
                batch.buffer.push_str(text);
                // Retain the last token so a key split across provider deltas is redacted as one value.
                if batch.buffer.len() < 512 && batch.last_flush.elapsed() < Duration::from_millis(100) {
                    return Ok(());
                }
                if let Some(cut) = batch.buffer.rfind(char::is_whitespace) {
                    let cut = cut + batch.buffer[cut..].chars().next().map(char::len_utf8).unwrap_or(0);
                    let rest = batch.buffer.split_off(cut);
                    let ready = std::mem::replace(&mut batch.buffer, rest);
                    batch.last_flush = Instant::now();
                    Some(ready)
                } else if batch.buffer.len() > 8192 {
                    batch.buffer.clear();
                    Some("[long streamed token bounded]".into())
                } else {
                    None
                }
            };
            if let Some(text) = ready
                && !text.is_empty()
            {
                self.persist_event(kind, json!({"text":text})).await?;
            }
            return Ok(());
        }
        self.flush_text().await?;
        self.persist_event(kind, data).await
    }
    async fn load_messages(&self) -> Result<Vec<Message>> {
        let mut tx = self.fence.transaction().await?;
        let context: Option<Value> = sqlx::query_scalar("SELECT context FROM sessions WHERE id=$1")
            .bind(db::id(self.session.id))
            .fetch_one(&mut *tx)
            .await?;
        let messages = match context {
            Some(context) => serde_json::from_value(context)?,
            None => {
                let values: Vec<Value> = sqlx::query_scalar(
                    "SELECT message FROM (SELECT id,message FROM messages WHERE session_id=$1 ORDER BY id DESC LIMIT 200) m ORDER BY id",
                )
                .bind(db::id(self.session.id))
                .fetch_all(&mut *tx)
                .await?;
                values.into_iter().map(serde_json::from_value).collect::<Result<_, _>>()?
            }
        };
        tx.commit().await?;
        Ok(messages)
    }
    async fn save_message(&self, message: &Message) -> Result<()> {
        if self.state.shutdown.is_cancelled() {
            bail!("server shutdown leaves the interrupted provider turn recoverable");
        }
        let mut message = message.clone();
        message.text = store::truncate(&store::redact_text(&message.text, &self.config()), 196_608);
        let todo: Option<Vec<starkbot_core::TodoPhase>> = message
            .provider_data
            .as_ref()
            .and_then(|data| data.get("todo"))
            .map(|todo| serde_json::from_value(todo.clone()))
            .transpose()?;
        let value = serde_json::to_value(message)?;
        if serde_json::to_vec(&value)?.len() > 524_288 {
            bail!("message exceeds storage bound");
        }
        let mut tx = self.fence.transaction().await?;
        let inserted = sqlx::query("INSERT INTO messages(session_id,run_id,message,created_at) VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING RETURNING id")
            .bind(db::id(self.session.id))
            .bind(db::id(self.fence.run_id))
            .bind(&value)
            .bind(db::ts(db::now()))
            .fetch_optional(&mut *tx)
            .await?;
        if inserted.is_some() {
            self.append_context(&mut tx, &value).await?;
        }
        tx.commit().await?;
        if let (Some(_), Some(phases)) = (inserted, todo) {
            store::set_todo(&self.state, self.session.id, phases);
        }
        Ok(())
    }
    async fn replace_context(&self, messages: Vec<Message>) -> Result<()> {
        let value = serde_json::to_value(messages)?;
        if serde_json::to_vec(&value)?.len() > 1_048_576 {
            bail!("context exceeds storage bound");
        }
        let mut tx = self.fence.transaction().await?;
        sqlx::query("UPDATE sessions SET context=$2,updated_at=$3 WHERE id=$1")
            .bind(db::id(self.session.id))
            .bind(value)
            .bind(db::ts(db::now()))
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }
    async fn cancelled(&self) -> Result<bool> {
        let mut tx = self.fence.transaction().await?;
        let cancelled = !store::run_authorized(&mut tx, self.fence.run_id).await?
            || sqlx::query_scalar::<_, bool>("SELECT cancel_requested FROM runs WHERE id=$1")
                .bind(db::id(self.fence.run_id))
                .fetch_one(&mut *tx)
                .await?;
        tx.commit().await?;
        Ok(cancelled)
    }
    async fn steering(&self) -> Result<Vec<Message>> {
        let mut tx = self.fence.transaction().await?;
        let rows = sqlx::query("SELECT * FROM steering WHERE run_id=$1 AND NOT consumed ORDER BY id LIMIT 32")
            .bind(db::id(self.fence.run_id))
            .fetch_all(&mut *tx)
            .await?;
        let mut messages = Vec::with_capacity(rows.len());
        for row in rows {
            let id: i64 = row.try_get("id")?;
            let user_id = row.opt_uuid("user_id")?;
            let authorized = store::actor_authorized(
                &mut tx,
                user_id,
                row.try_get("user_version")?,
                row.opt_uuid("credential_id")?,
                row.try_get::<Option<String>, _>("credential_kind")?.as_deref(),
            )
            .await?;
            if !authorized {
                sqlx::query("UPDATE steering SET consumed=1 WHERE id=$1").bind(id).execute(&mut *tx).await?;
                store::append_event(&mut tx, self.fence.run_id, "steering_rejected", json!({"user_id":user_id,"reason":"contributor authority revoked"}))
                    .await?;
                continue;
            }
            let text: String = row.try_get("message")?;
            let mut message = Message::text("user", &text);
            message.user_id = user_id;
            let mut provider_data = json!({"steering":true,"user_id":user_id});
            if let Some(name) = row.try_get::<Option<String>, _>("invoke_skill")? {
                provider_data["invoke_skill"] = json!(name);
            }
            message.provider_data = Some(provider_data);
            let value = serde_json::to_value(&message)?;
            sqlx::query("UPDATE steering SET consumed=1,accepted=1 WHERE id=$1").bind(id).execute(&mut *tx).await?;
            messages.push(message);
            sqlx::query("INSERT INTO messages(session_id,run_id,user_id,message,created_at) VALUES($1,$2,$3,$4,$5)")
                .bind(db::id(self.session.id))
                .bind(db::id(self.fence.run_id))
                .bind(db::opt_id(user_id))
                .bind(&value)
                .bind(db::ts(db::now()))
                .execute(&mut *tx)
                .await?;
            self.append_context(&mut tx, &value).await?;
            store::append_event(&mut tx, self.fence.run_id, "message", json!({"message":value})).await?;
        }
        tx.commit().await?;
        Ok(messages)
    }
    async fn tool(&self, call: &ToolCall, cancel: &CancellationToken) -> Result<ToolAction> {
        if call.id.is_empty() || call.id.len() > 256 || serde_json::to_vec(&call.arguments)?.len() > 65_536 {
            return Ok(ToolAction::Completed(ToolResult::error("tool call exceeds input bound")));
        }
        let arguments = serde_json::to_string(&call.arguments)?;
        if store::holds_credential(&arguments, &self.config()) {
            return Ok(ToolAction::Completed(ToolResult::error(
                "Protected credential data in tool arguments was refused before approval or dispatch",
            )));
        }
        let backend_tool = matches!(call.name.as_str(), "skill" | "propose_plan" | "secrets_list");
        let mut context = self.binding().await?;
        if !backend_tool {
            // Best effort: what is not settled stays unreconciled and the call proceeds.
            match self.settle_lease_holders(call, &context).await {
                Ok(true) => context = self.binding().await?,
                Ok(false) => {}
                Err(error) => tracing::warn!(run_id = %self.fence.run_id, "settling lease holders' unresolved writes failed: {error}"),
            }
        }
        let permission = match call.name.as_str() {
            "skill" | "secrets_list" => Permission::Read,
            "propose_plan" if call.id.contains(":child:") => {
                return Ok(ToolAction::Completed(ToolResult::error("Child tasks cannot propose plans")));
            }
            "propose_plan" => match plan_arguments(call) {
                Ok(_) => Permission::PlanApproval,
                Err(e) => return Ok(ToolAction::Completed(ToolResult::error(e))),
            },
            // Resolved from the binding, never from arguments: attaching to the bot's
            // existing workspace needs no provisioning approval; creating one does.
            _ => match ToolExecutor::permission_in(call, &context) {
                Ok(p) => p,
                Err(e) => return Ok(ToolAction::Completed(ToolResult::error(e.to_string()))),
            },
        };
        // Validated with the arguments above: Secrets Store names a shell call injects.
        let secrets = starkbot_buildr::requested_secrets(call);
        if self.session.mode == SessionMode::Plan && !secrets.is_empty() {
            return Ok(ToolAction::Completed(ToolResult::error(
                "Plan mode cannot use secrets: commands with secrets run only after the user approves a plan and then the exact command. Continue exploring and submit the plan with propose_plan.",
            )));
        }
        if self.session.mode == SessionMode::Plan && !crate::worker::plan_allows(&call.name, &permission) {
            return Ok(ToolAction::Completed(ToolResult::error(
                "Plan mode is read-only: this action is unavailable until the user approves a plan. Continue exploring and submit the plan with propose_plan.",
            )));
        }
        let digest = store::digest(&serde_json::to_value(call)?)?;
        let adopted = if backend_tool {
            None
        } else {
            match self.adoption_gate(call, &context, &permission, &digest).await? {
                Adoption::Proceed => None,
                Adoption::Stop(action) => return Ok(action),
                Adoption::Adopted(notice) => {
                    context = self.binding().await?;
                    Some(notice)
                }
            }
        };
        // The dispatch checkpoint: journal, authority, budget, policy and approval are
        // decided in one fenced write transaction, committed before any remote request.
        let mut tx = self.fence.transaction().await?;
        if publication_unresolved(&mut tx, self.session.id).await?
            && !backend_tool
            && !matches!(
                call.name.as_str(),
                "publish_repository" | "github_installations" | "github_repos" | "buildr_workspaces" | "repo_list" | "workspace_status" | "workspace_wake" | "buildr_limits"
                    | "pull_requests" | "pull_request_read" | "issues" | "issue_read" | "ci_status"
            )
        {
            tx.commit().await?;
            return self.complete(call, ToolResult::error(
                "A publication of the app checkout is unresolved. Ordinary source tools are fenced. Resolve the reported dependency and call publish_repository with its exact saved arguments to observe/resume; do not initialize Git or clone manually.")).await;
        }
        if store::has_unresolved(&mut tx, self.session.id, Some(self.fence.run_id), Some(&call.id)).await? {
            tx.commit().await?;
            return Ok(ToolAction::AwaitingInput(
                "An earlier remote process/mutation has not been reconciled. No new tools will execute until the user settles it on its run in Starkbot: Reconcile (known jobs, file writes, pull requests) or Resolve (mark each unresolved operation as happened or not).".into(),
            ));
        }
        let existing = sqlx::query("SELECT digest,state,checkpoint,result FROM tool_invocations WHERE run_id=$1 AND call_id=$2")
            .bind(db::id(self.fence.run_id))
            .bind(&call.id)
            .fetch_optional(&mut *tx)
            .await?;
        let mut recovering = false;
        if let Some(row) = existing {
            if row.try_get::<String, _>("digest")? != digest {
                bail!("tool call id reused with different arguments");
            }
            let state: String = row.try_get("state")?;
            if state == "completed" {
                let result: Value = row.try_get("result")?;
                tx.commit().await?;
                return Ok(ToolAction::Completed(serde_json::from_value(result)?));
            }
            if state == "indeterminate" {
                tx.commit().await?;
                return Ok(ToolAction::AwaitingInput(
                    "Remote mutation has an indeterminate outcome; it will never be automatically repeated. The user settles it on this run in Starkbot: Reconcile, or Resolve (mark it as happened or not), or cancels the run.".into(),
                ));
            }
            if state == "started" {
                let checkpoint: Option<Value> = row.try_get("checkpoint")?;
                // Publication cannot prepare or admit before its independent durable
                // transition checkpoint. With no checkpoint it is safe to revalidate;
                // with one it reconciles that same operation. A write/edit interrupted
                // while reconciling resumes its read-back.
                recovering = call.name == "publish_repository"
                    || checkpoint.as_ref().is_some_and(|v| {
                        v.get("job_id").and_then(Value::as_str).is_some()
                            || matches!(v.get("phase").and_then(Value::as_str), Some("completed" | "created" | "publication"))
                            || (v.get("phase").and_then(Value::as_str) == Some("reconciling") && matches!(call.name.as_str(), "write" | "edit"))
                    });
                if permission != Permission::Read && !backend_tool && !recovering {
                    sqlx::query("UPDATE tool_invocations SET state='indeterminate' WHERE run_id=$1 AND call_id=$2")
                        .bind(db::id(self.fence.run_id))
                        .bind(&call.id)
                        .execute(&mut *tx)
                        .await?;
                    tx.commit().await?;
                    return self
                        .pause(call, "A prior mutating request may have executed before interruption, but no recoverable job ID was saved. Inspect remotely; cancel this run rather than repeating it.", true)
                        .await;
                }
            }
        } else {
            journal_call(&mut tx, &self.fence, call, &digest, &permission_name(&permission), false).await?;
        }
        if !recovering && !store::run_authorized(&mut tx, self.fence.run_id).await? {
            bail!("initiating authority or integration was revoked before tool dispatch");
        }
        if self.state.executor.is_none() && !backend_tool {
            tx.commit().await?;
            return self
                .pause(call, "Remote coding tools require an active Buildr connection. Connect Buildr in instance settings, then start a new run; this run has no remote funding and no host command was executed.", false)
                .await;
        }
        if !recovering {
            store::execution_allowed(&mut tx).await?;
        }
        if !secrets.is_empty() && !recovering {
            let granted = crate::secret_use::granted(&mut tx, self.session.bot_id).await?;
            if let Err(refusal) = crate::secret_use::resolve(&granted, &secrets) {
                tx.commit().await?;
                return self.complete(call, ToolResult::error(refusal)).await;
            }
        }
        let instance_policy = crate::integrations::policy_in_tx(&mut tx).await.map_err(|e| anyhow::anyhow!("{}", e.2))?;
        let policy = store::intersect_policy(&self.session.policy, &instance_policy);
        // The approval a call with secrets dispatches under: `(approval id, approver)`.
        let mut approved: Option<(Uuid, Option<Uuid>)> = None;
        // Injecting secrets always needs a human's exact approval naming them: neither
        // policy nor auto mode grants it (as with publication and checkout adoption).
        if (!policy.allows(&permission) || permission == Permission::RepositoryPublish || !secrets.is_empty()) && !recovering {
            let binding = store::approval_binding(&mut tx, self.fence.run_id, &context, call).await?;
            let approval_digest = store::digest(&json!({"call":call,"binding":binding}))?;
            let approval = sqlx::query("SELECT * FROM approvals WHERE run_id=$1 AND call_id=$2")
                .bind(db::id(self.fence.run_id))
                .bind(&call.id)
                .fetch_optional(&mut *tx)
                .await?;
            if let Some(row) = approval {
                let status: String = row.try_get("status")?;
                let expires = row.time("expires_at")?;
                let approver = approver_authorized(&mut tx, &row).await?;
                let valid = row.try_get::<String, _>("digest")? == approval_digest && expires > db::now() && (status != "approved" || approver);
                if status == "denied" || status == "expired" || !valid {
                    if status != "denied" {
                        sqlx::query("UPDATE approvals SET status='expired' WHERE id=$1").bind(db::id(row.uuid("id")?)).execute(&mut *tx).await?;
                    }
                    tx.commit().await?;
                    let note = row.try_get::<Option<String>, _>("note")?.filter(|_| status == "denied");
                    return self.complete(call, ToolResult::error(denial_message(&call.name, status == "denied", note.as_deref()))).await;
                }
                if status != "approved" {
                    tx.commit().await?;
                    return Ok(ToolAction::AwaitingInput(
                        if permission == Permission::PlanApproval { "Awaiting plan review" } else { "Awaiting exact-action approval" }.into(),
                    ));
                }
                sqlx::query("UPDATE approvals SET status='consumed' WHERE id=$1").bind(db::id(row.uuid("id")?)).execute(&mut *tx).await?;
                approved = Some((row.uuid("id")?, row.opt_uuid("resolved_by")?));
            } else {
                if permission == Permission::PlanApproval && self.session.mode != SessionMode::Plan {
                    tx.commit().await?;
                    return self
                        .complete(call, ToolResult::error("Plan mode is off; propose_plan is only available in plan mode. Continue with the approved plan."))
                        .await;
                }
                let auto = if auto_covers(&self.session.policy, &permission, &secrets) {
                    store::auto_approver(&mut tx, self.session.id).await?
                } else {
                    None
                };
                if let Some(approver) = auto {
                    store::append_event(
                        &mut tx,
                        self.fence.run_id,
                        "tool_auto_approved",
                        json!({"tool_call_id":call.id,"permission":permission_name(&permission),"approved_by":approver}),
                    )
                    .await?;
                } else {
                    let ttl = if permission == Permission::PlanApproval { PLAN_REVIEW_TTL } else { APPROVAL_TTL };
                    let id = request_approval(&mut tx, self.fence.run_id, call, approval_digest, binding, ttl).await?;
                    store::append_event(
                        &mut tx,
                        self.fence.run_id,
                        "approval_requested",
                        store::sanitize(&json!({"approval_id":id,"tool_call":call,"permission":permission_name(&permission),"secrets":secrets}), &self.config()),
                    )
                    .await?;
                    tx.commit().await?;
                    return Ok(ToolAction::AwaitingInput(if permission == Permission::PlanApproval {
                        "Awaiting plan review: the user approves the plan or requests changes.".into()
                    } else if !secrets.is_empty() {
                        format!("Awaiting exact-action approval to run this command with secrets {}; shell permission includes arbitrary code and repository network access.", secrets.join(", "))
                    } else {
                        "Awaiting exact-action approval; shell permission includes arbitrary code and repository network access.".into()
                    }));
                }
            }
        }
        if self.state.shutdown.is_cancelled() {
            bail!("server shutdown leaves pending calls recoverable");
        }
        let requested: bool = sqlx::query_scalar("SELECT cancel_requested FROM runs WHERE id=$1")
            .bind(db::id(self.fence.run_id))
            .fetch_one(&mut *tx)
            .await?;
        if (cancel.is_cancelled() || requested) && !recovering {
            tx.commit().await?;
            let mut result = ToolResult::error("cancelled before remote dispatch");
            result.disposition = Some("cancelled_before_dispatch".into());
            return self.complete(call, result).await;
        }
        // Decrypted inside the dispatch checkpoint, which also audits each injection; the
        // values join the redaction set before anything this call returns is written.
        let env = if secrets.is_empty() || recovering {
            SecretEnv::default()
        } else {
            let granted = crate::secret_use::granted(&mut tx, self.session.bot_id).await?;
            let refused = |message: String| ToolResult::error(format!("{message} Nothing was executed."));
            let entries = match crate::secret_use::resolve(&granted, &secrets) {
                Ok(entries) => entries,
                Err(refusal) => {
                    tx.commit().await?;
                    return self.complete(call, ToolResult::error(refusal)).await;
                }
            };
            let Some(approval) = approved else {
                bail!("a call with secrets dispatches only under its exact approval");
            };
            // Re-checked at dispatch: the approver must still own every named vault.
            if let Some(entry) = entries.iter().find(|entry| approval.1 != Some(entry.owner_user_id)) {
                tx.commit().await?;
                return self
                    .complete(call, ToolResult::error(format!("Only the owner of secret {} can approve its use. Nothing was executed.", entry.name)))
                    .await;
            }
            let mut values = BTreeMap::new();
            for entry in &entries {
                match crate::secret_use::decrypt(&self.state, entry) {
                    Ok(value) => values.insert(entry.name.clone(), value),
                    Err(error) => {
                        tx.commit().await?;
                        return self.complete(call, refused(format!("{error}."))).await;
                    }
                };
            }
            // Validated first (8..=16 KiB, no NUL): a value too short to redact safely is
            // never injected, so it never joins the run's refusal set.
            let env = match SecretEnv::new(values.clone()) {
                Ok(env) => env,
                Err(error) => {
                    tx.commit().await?;
                    return self.complete(call, refused(format!("{error}."))).await;
                }
            };
            self.redact_also(&values);
            crate::secret_use::audit(&mut tx, &entries, self.session.bot_id, self.fence.run_id, &call.id, approval).await?;
            env
        };
        sqlx::query("UPDATE tool_invocations SET state='started',fence=$3 WHERE run_id=$1 AND call_id=$2")
            .bind(db::id(self.fence.run_id))
            .bind(&call.id)
            .bind(self.fence.token)
            .execute(&mut *tx)
            .await?;
        let kind = if call.id.contains(":child:") { "task_tool_start" } else { "tool_start" };
        store::append_event(
            &mut tx,
            self.fence.run_id,
            kind,
            store::sanitize(&json!({"call":call,"tool_call_id":call.id,"recovering":recovering}), &self.config()),
        )
        .await?;
        tx.commit().await?;
        if recovering {
            self.fence.check().await?;
        } else {
            self.fence.effect_check().await?;
        }
        match call.name.as_str() {
            "skill" => {
                let result = crate::skills::execute(self, call, cancel).await?;
                return self.complete(call, result).await;
            }
            "secrets_list" => {
                let mut tx = self.fence.transaction().await?;
                let granted = crate::secret_use::granted(&mut tx, self.session.bot_id).await?;
                tx.commit().await?;
                return self.complete(call, ToolResult::success(crate::secret_use::list(&granted))).await;
            }
            "propose_plan" => {
                let (title, _) = plan_arguments(call).map_err(anyhow::Error::msg)?;
                return self
                    .complete(call, ToolResult::success(json!({"approved":true,"title":title,"instructions":"Plan approved. Plan mode is off; mutating tools are available. Re-init the todo list from the plan and execute it."})))
                    .await;
            }
            _ => {}
        }
        let executor = self.state.executor.as_ref().ok_or_else(|| anyhow::anyhow!("Buildr is not configured"))?;
        let sink = ToolSink { runtime: self, call_id: call.id.clone(), cancel: cancel.clone(), synced: std::sync::Mutex::new(None) };
        // The remote request runs with no transaction held; the heartbeat keeps renewing.
        match executor.execute(call, &context, &env, cancel, &sink).await {
            Ok(result) => self.complete(call, with_adoption(result, &adopted)).await,
            Err(error) => {
                let saved = sink.checkpoint_state().await?;
                let created = saved.as_ref().is_some_and(|v| v["phase"] == "created");
                if call.name == "publish_repository" && saved.as_ref().is_some_and(|v| v["phase"] == "publication") {
                    let mut result = ToolResult::error(format!(
                        "Publication is durably paused: {}. Resolve the reported grant/access/source issue, then repeat publish_repository with exactly the same arguments; preparation and upstream creation will be reconciled, not blindly repeated.",
                        store::redact_text(&error.to_string(), &self.config())
                    ));
                    result.disposition = Some("blocked_dependency".into());
                    return self.complete(call, result).await;
                }
                let polling = saved.as_ref().is_some_and(|v| v["phase"] == "polling" && v["job_id"].is_string());
                let message = store::redact_text(&error.to_string(), &self.config());
                if created || polling {
                    return self.pause(call, &message, false).await;
                }
                if error.downcast_ref::<IndeterminateError>().is_some() {
                    return self.pause(call, &message, true).await;
                }
                let mut result = ToolResult::error(message);
                if error.downcast_ref::<RemoteError>().is_some_and(|e| {
                    matches!(e.status, 401 | 402 | 403 | 409 | 429 | 503)
                        || e.code
                            .as_deref()
                            .is_some_and(|c| matches!(c, "not_linked" | "token_expired" | "upgrade_required" | "compute_exhausted" | "billing_suspended"))
                }) {
                    result.disposition = Some("blocked_dependency".into());
                }
                self.complete(call, with_adoption(result, &adopted)).await
            }
        }
    }
}
struct ToolSink<'a> {
    runtime: &'a RunRuntime,
    call_id: String,
    cancel: CancellationToken,
    /// This call's `checkout_synced` note, joined to its tool result.
    synced: std::sync::Mutex<Option<Value>>,
}
impl ToolSink<'_> {
    /// The journaled call, only while it is `started` (dispatched by this run).
    async fn started_call(&self, tx: &mut SqliteConnection) -> Result<Value> {
        Ok(sqlx::query_scalar("SELECT call FROM tool_invocations WHERE run_id=$1 AND call_id=$2 AND state='started'")
            .bind(db::id(self.runtime.fence.run_id))
            .bind(&self.call_id)
            .fetch_one(&mut *tx)
            .await?)
    }
    async fn session_workspace(&self, tx: &mut SqliteConnection) -> Result<Option<Uuid>> {
        Ok(sqlx::query("SELECT workspace_id FROM sessions WHERE id=$1")
            .bind(db::id(self.runtime.session.id))
            .fetch_one(&mut *tx)
            .await?
            .opt_uuid("workspace_id")?)
    }
}
/// Whether an existing publication journal may take the `incoming` transition (the
/// former conditional upsert): same session, dir and pinned Buildr connection, and either
/// the same operation with the same arguments, or a new destination after an
/// authoritative preflight failure that proved no repository was created, keeping the
/// prepared commit (expected head, snapshot and commit message).
fn publication_transition_allowed(
    existing: &sqlx::sqlite::SqliteRow,
    session_id: Uuid,
    operation: Uuid,
    integration: Uuid,
    version: i64,
    incoming: &Value,
) -> Result<bool> {
    let state: Value = existing.try_get("state")?;
    let current_operation = existing.uuid("operation_id")?;
    if existing.uuid("session_id")? != session_id
        || state.get("dir") != incoming.get("dir")
        || existing.uuid("integration_id")? != integration
        || existing.try_get::<i64, _>("integration_version")? != version
    {
        return Ok(false);
    }
    if current_operation == operation && state.get("arguments") == incoming.get("arguments") {
        return Ok(true);
    }
    let publication = &state["publication"];
    Ok(publication["status"] == "failed"
        && publication["phase"] == "preflight"
        && publication.get("repository_id") == Some(&Value::Null)
        && incoming["stage"] == "prepared"
        && incoming.get("previous_operation_id") == Some(&json!(current_operation))
        && incoming.get("expected_head") == state.get("expected_head")
        && incoming["arguments"].get("expected_snapshot") == state["arguments"].get("expected_snapshot")
        && incoming["arguments"].get("commit_message") == state["arguments"].get("commit_message"))
}
#[async_trait]
impl RemoteEvents for ToolSink<'_> {
    async fn emit(&self, kind: &str, data: Value) -> Result<()> {
        Runtime::emit(self.runtime, kind, data).await
    }
    async fn bind_workspace(&self, id: Uuid) -> Result<()> {
        let runtime = self.runtime;
        runtime.fence.check().await?;
        runtime.state.buildr.as_ref().ok_or_else(|| anyhow::anyhow!("Buildr is not configured"))?.verify_workspace(id).await?;
        let mut tx = runtime.fence.transaction().await?;
        // The new workspace becomes the bot's, owned by this run's pinned Buildr
        // connection. A reusable one is never silently replaced.
        let existing = sqlx::query(
            "SELECT b.workspace_id,COALESCE(b.integration_id=r.integration_id AND b.integration_version=r.integration_version
               AND EXISTS(SELECT 1 FROM integrations k WHERE k.id=b.integration_id AND k.version=b.integration_version AND k.revoked_at IS NULL),0) AS reusable
              FROM bot_workspaces b JOIN runs r ON r.id=$2 WHERE b.bot_id=$1",
        )
        .bind(db::id(runtime.session.bot_id))
        .bind(db::id(runtime.fence.run_id))
        .fetch_optional(&mut *tx)
        .await?;
        match existing {
            Some(row) if row.uuid("workspace_id")? == id => {}
            Some(row) if row.try_get::<bool, _>("reusable")? => {
                bail!("this bot already has workspace {} for the run's Buildr connection; workspace_create attaches to it", row.uuid("workspace_id")?)
            }
            Some(row) => {
                store::record_bot_workspace(&mut tx, runtime.session.bot_id, id, runtime.session.id, runtime.fence.run_id).await?;
                store::append_event(
                    &mut tx,
                    runtime.fence.run_id,
                    "bot_workspace_replaced",
                    json!({"workspace_id":id,"previous_workspace_id":row.uuid("workspace_id")?,"reason":"created_by_other_buildr_connection"}),
                )
                .await?;
            }
            None => store::record_bot_workspace(&mut tx, runtime.session.bot_id, id, runtime.session.id, runtime.fence.run_id).await?,
        }
        // Buildr provisions a workspace created without a repository with its own empty
        // `app` directory: an ordinary checkout without a remote until it is published.
        sqlx::query(
            "INSERT INTO workspace_checkouts(workspace_id,repo,dir,created_by_session,run_id,call_id,created_at) VALUES($1,NULL,'app',$2,$3,$4,$5) ON CONFLICT DO NOTHING",
        )
        .bind(db::id(id))
        .bind(db::id(runtime.session.id))
        .bind(db::id(runtime.fence.run_id))
        .bind(&self.call_id)
        .bind(db::ts(db::now()))
        .execute(&mut *tx)
        .await?;
        // A session may leave a workspace that is no longer the bot's.
        if !store::attach_session_workspace(&mut tx, runtime.session.id, id).await? {
            bail!("session is already bound to a different workspace");
        }
        store::append_event(&mut tx, runtime.fence.run_id, "workspace_bound", json!({"workspace_id":id,"binding":"reserved"})).await?;
        tx.commit().await?;
        Ok(())
    }
    async fn checkpoint(&self, state: Value) -> Result<()> {
        let runtime = self.runtime;
        let mut tx = runtime.fence.transaction().await?;
        if state["phase"] == "dispatching" || state["effect"] == true {
            // The dispatch checkpoint: everything an effect needs is re-checked in the
            // same write transaction that records it, right before the remote request.
            if !store::run_authorized(&mut tx, runtime.fence.run_id).await? {
                bail!("initiating authority or connection revoked before remote effect");
            }
            store::execution_allowed(&mut tx).await?;
            let call: ToolCall = serde_json::from_value(
                sqlx::query_scalar::<_, Value>("SELECT call FROM tool_invocations WHERE run_id=$1 AND call_id=$2")
                    .bind(db::id(runtime.fence.run_id))
                    .bind(&self.call_id)
                    .fetch_one(&mut *tx)
                    .await?,
            )?;
            // The executor names the bot workspace it attaches to (re-verified as this
            // run's reusable one when it binds), which needs no approval. A create names
            // none and stays held to its provisioning approval, whose binding (no bot
            // workspace) fails if one appeared since.
            let permission = if call.name == "workspace_create" && state["workspace_id"].is_string() {
                Permission::Read
            } else {
                ToolExecutor::permission(&call)?
            };
            let allowed = crate::integrations::policy_in_tx(&mut tx).await.map_err(|e| anyhow::anyhow!("{}", e.2))?;
            let secrets = starkbot_buildr::requested_secrets(&call);
            if !store::intersect_policy(&runtime.session.policy, &allowed).allows(&permission) || permission == Permission::RepositoryPublish || !secrets.is_empty() {
                let approval = sqlx::query("SELECT * FROM approvals WHERE run_id=$1 AND call_id=$2")
                    .bind(db::id(runtime.fence.run_id))
                    .bind(&self.call_id)
                    .fetch_optional(&mut *tx)
                    .await?;
                if let Some(approval) = approval {
                    if !approver_authorized(&mut tx, &approval).await? {
                        bail!("exact-action approver authority was revoked before dispatch");
                    }
                    let context = store::tool_context(&mut tx, runtime.session.id, runtime.fence.run_id).await?;
                    let binding = store::approval_binding(&mut tx, runtime.fence.run_id, &context, &call).await?;
                    let digest = store::digest(&json!({"call":call,"binding":binding}))?;
                    if approval.try_get::<String, _>("status")? != "consumed"
                        || approval.time("expires_at")? <= db::now()
                        || approval.try_get::<String, _>("digest")? != digest
                    {
                        bail!("exact-action approval expired or binding changed before dispatch");
                    }
                } else if !(auto_covers(&runtime.session.policy, &permission, &secrets) && store::auto_approver(&mut tx, runtime.session.id).await?.is_some()) {
                    bail!("instance policy changed or auto mode was turned off; exact-action approval is now required");
                }
            }
            let requested: bool = sqlx::query_scalar("SELECT cancel_requested FROM runs WHERE id=$1")
                .bind(db::id(runtime.fence.run_id))
                .fetch_one(&mut *tx)
                .await?;
            if requested || self.cancel.is_cancelled() {
                bail!("cancelled before new remote effect");
            }
        }
        let now = db::ts(db::now());
        if state["phase"] == "publication" && state["stage"] == "abandoned" {
            // Only a positively observed pre-init stale-source refusal may clear
            // the transition. Unknown preparation outcomes never take this path.
            let operation: Uuid = serde_json::from_value(state["operation_id"].clone())?;
            let changed = sqlx::query(
                "DELETE FROM session_publications WHERE session_id=$1 AND operation_id=$2 AND json_extract(state,'$.stage')='preparing' AND json_extract(state,'$.expected_head') IS NULL",
            )
            .bind(db::id(runtime.session.id))
            .bind(db::id(operation))
            .execute(&mut *tx)
            .await?
            .rows_affected();
            if changed != 1 {
                bail!("cannot abandon a prepared publication");
            }
        } else if state["phase"] == "publication" {
            let operation: Uuid = serde_json::from_value(state["operation_id"].clone())?;
            let workspace: Uuid = serde_json::from_value(state["workspace_id"].clone())?;
            let run = sqlx::query("SELECT integration_id,integration_version FROM runs WHERE id=$1")
                .bind(db::id(runtime.fence.run_id))
                .fetch_one(&mut *tx)
                .await?;
            let integration = run.opt_uuid("integration_id")?.ok_or_else(|| anyhow::anyhow!("publication requires the run's Buildr funding"))?;
            let version: i64 = run.try_get::<Option<i64>, _>("integration_version")?.ok_or_else(|| anyhow::anyhow!("publication requires the run's Buildr funding"))?;
            let existing = sqlx::query("SELECT * FROM session_publications WHERE workspace_id=$1")
                .bind(db::id(workspace))
                .fetch_optional(&mut *tx)
                .await?;
            let changed = match existing {
                None => sqlx::query(
                    "INSERT INTO session_publications(workspace_id,session_id,operation_id,integration_id,integration_version,state,created_at,updated_at) VALUES($1,$2,$3,$4,$5,$6,$7,$7)",
                )
                .bind(db::id(workspace))
                .bind(db::id(runtime.session.id))
                .bind(db::id(operation))
                .bind(db::id(integration))
                .bind(version)
                .bind(&state)
                .bind(&now)
                .execute(&mut *tx)
                .await?
                .rows_affected(),
                Some(row) if publication_transition_allowed(&row, runtime.session.id, operation, integration, version, &state)? => {
                    sqlx::query("UPDATE session_publications SET operation_id=$2,state=$3,updated_at=$4 WHERE workspace_id=$1")
                        .bind(db::id(workspace))
                        .bind(db::id(operation))
                        .bind(&state)
                        .bind(&now)
                        .execute(&mut *tx)
                        .await?
                        .rows_affected()
                }
                Some(_) => 0,
            };
            if changed != 1 {
                bail!("publication binding or pinned Buildr funding changed; reconcile the original operation");
            }
        }
        // Recovery state stays replayable (nothing truncated) but never holds a secret value.
        let stored = store::mask_secrets(&state, &runtime.config());
        sqlx::query("UPDATE tool_invocations SET checkpoint=$3 WHERE run_id=$1 AND call_id=$2")
            .bind(db::id(runtime.fence.run_id))
            .bind(&self.call_id)
            .bind(&stored)
            .execute(&mut *tx)
            .await?;
        if state["phase"] == "created" {
            store::append_event(
                &mut tx,
                runtime.fence.run_id,
                "workspace_created",
                json!({"tool_call_id":self.call_id,"workspace_id":state["workspace_id"],"binding":"pending_verification"}),
            )
            .await?;
        }
        if state["job_id"].is_string() || state["result"]["remote_job_id"].is_string() {
            let mut remote = store::sanitize(&state, &runtime.config());
            if let Some(job_id) = state["result"]["remote_job_id"].as_str() {
                remote["job_id"] = json!(job_id);
            }
            sqlx::query("UPDATE runs SET remote_job=$2 WHERE id=$1").bind(db::id(runtime.fence.run_id)).bind(remote).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(())
    }
    async fn publication_state(&self, workspace_id: Uuid) -> Result<Option<Value>> {
        let runtime = self.runtime;
        let mut tx = runtime.fence.transaction().await?;
        let row = sqlx::query(
            "SELECT p.session_id,p.state,p.integration_id,p.integration_version,r.integration_id AS run_integration,r.integration_version AS run_version
              FROM session_publications p JOIN runs r ON r.id=$2 WHERE p.workspace_id=$1",
        )
        .bind(db::id(workspace_id))
        .bind(db::id(runtime.fence.run_id))
        .fetch_optional(&mut *tx)
        .await?;
        tx.commit().await?;
        let Some(row) = row else { return Ok(None) };
        let owner = row.uuid("session_id")?;
        if owner != runtime.session.id {
            bail!("session {owner} owns the publication of this workspace's app checkout; it resumes or completes it, not this session");
        }
        if Some(row.uuid("integration_id")?) != row.opt_uuid("run_integration")?
            || Some(row.try_get::<i64, _>("integration_version")?) != row.try_get::<Option<i64>, _>("run_version")?
        {
            bail!("resume publication using its original pinned Buildr connection; do not switch funding");
        }
        Ok(Some(row.try_get("state")?))
    }
    async fn publish_checkout(&self, workspace_id: Uuid, dir: &str, publication: &Value) -> Result<()> {
        let runtime = self.runtime;
        let context = runtime.binding().await?;
        if context.workspace_id != Some(workspace_id) {
            bail!("publication workspace binding changed");
        }
        let branch = format!("starkbot/{}", runtime.session.id);
        let repo = publication["repo_full_name"].as_str().ok_or_else(|| anyhow::anyhow!("publication omitted repository"))?;
        if publication["status"] != "succeeded"
            || publication["workspace_id"] != json!(workspace_id)
            || publication["dir"] != dir
            || publication["branch"] != branch
            || !starkbot_buildr::valid_repo(repo)
            || !validate::checkout_repo(repo)
            || !validate::branch_name(&branch)
            || publication["repository_id"].as_i64().is_none_or(|id| id <= 0)
            || !publication["expected_head"].is_string()
            || publication["observed_remote_sha"] != publication["expected_head"]
            || publication["html_url"] != format!("https://github.com/{repo}")
        {
            bail!("publication has not proven authoritative repository identity and remote SHA");
        }
        // Verify the real published checkout (Buildr's record, actual origin and the
        // owned branch), not a client-created identity or URL. No transaction is held.
        let published = Checkout { repo: Some(repo.to_owned()), dir: dir.to_owned(), branch: None, default_branch: None, lease_session_id: None, lease: None };
        runtime
            .state
            .buildr
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Buildr missing"))?
            .checkout_binding(workspace_id, &published, Some(&branch))
            .await?;
        let mut tx = runtime.fence.transaction().await?;
        let state: Value = sqlx::query_scalar("SELECT state FROM session_publications WHERE workspace_id=$1 AND session_id=$2")
            .bind(db::id(workspace_id))
            .bind(db::id(runtime.session.id))
            .fetch_one(&mut *tx)
            .await?;
        if state["publication"] != *publication
            || state["expected_head"] != publication["expected_head"]
            || state["workspace_id"] != json!(workspace_id)
            || state["dir"] != dir
            || state["branch"] != branch
        {
            bail!("publication differs from the durable approved transition");
        }
        let now = db::ts(db::now());
        // The checkout's new remote, the publisher's branch in it (also the branch other
        // sessions start from) and the journal's success become visible atomically.
        let changed = sqlx::query(
            "UPDATE workspace_checkouts SET repo=$4,default_branch=$5 WHERE workspace_id=$1 AND dir=$2 AND lease_session_id=$3 AND (repo IS NULL OR repo=$4)",
        )
        .bind(db::id(workspace_id))
        .bind(dir)
        .bind(db::id(runtime.session.id))
        .bind(repo)
        .bind(&branch)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if changed != 1 {
            bail!("checkout {dir} or its working-tree lease changed during publication");
        }
        sqlx::query("INSERT INTO checkout_branches(session_id,workspace_id,dir,branch,created_at) VALUES($1,$2,$3,$4,$5) ON CONFLICT DO NOTHING")
            .bind(db::id(runtime.session.id))
            .bind(db::id(workspace_id))
            .bind(dir)
            .bind(&branch)
            .bind(&now)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE session_publications SET state=json_set(state,'$.stage','succeeded'),updated_at=$2 WHERE workspace_id=$1")
            .bind(db::id(workspace_id))
            .bind(&now)
            .execute(&mut *tx)
            .await?;
        store::append_event(
            &mut tx,
            runtime.fence.run_id,
            "checkout_published",
            json!({"workspace_id":workspace_id,"dir":dir,"repo":repo,"branch":branch,"publication_id":publication["id"],"repository_id":publication["repository_id"],"observed_remote_sha":publication["observed_remote_sha"]}),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }
    async fn record_checkout(&self, workspace_id: Uuid, checkout: &Checkout) -> Result<()> {
        let runtime = self.runtime;
        let mut tx = runtime.fence.transaction().await?;
        // Authority comes only from this run's own journaled repo_clone of that repository
        // into the session's still-bound workspace. The checkout belongs to the workspace,
        // visible to every session attached to it.
        if self.session_workspace(&mut tx).await? != Some(workspace_id) {
            bail!("session workspace binding changed during repo_clone");
        }
        let call = self.started_call(&mut tx).await?;
        if call["name"] != "repo_clone"
            || checkout.repo.is_none()
            || call["arguments"]["repo"] != json!(checkout.repo)
            || checkout.dir == "app"
            || checkout.branch.is_some()
            || checkout.lease_session_id.is_some()
        {
            bail!("checkout does not match the journaled repo_clone");
        }
        if !checkout.repo.as_deref().is_some_and(validate::checkout_repo)
            || !validate::checkout_dir(&checkout.dir)
            || checkout.default_branch.as_deref().is_some_and(|branch| !validate::branch_name(branch))
        {
            bail!("checkout repository, directory or default branch is invalid");
        }
        sqlx::query(
            "INSERT INTO workspace_checkouts(workspace_id,repo,dir,default_branch,created_by_session,run_id,call_id,created_at) VALUES($1,$2,$3,$4,$5,$6,$7,$8)",
        )
        .bind(db::id(workspace_id))
        .bind(&checkout.repo)
        .bind(&checkout.dir)
        .bind(&checkout.default_branch)
        .bind(db::id(runtime.session.id))
        .bind(db::id(runtime.fence.run_id))
        .bind(&self.call_id)
        .bind(db::ts(db::now()))
        .execute(&mut *tx)
        .await?;
        store::append_event(
            &mut tx,
            runtime.fence.run_id,
            "checkout_recorded",
            json!({"tool_call_id":self.call_id,"workspace_id":workspace_id,"repo":checkout.repo,"dir":checkout.dir}),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }
    async fn record_checkout_branch(&self, workspace_id: Uuid, checkout: &Checkout) -> Result<()> {
        let runtime = self.runtime;
        let mut tx = runtime.fence.transaction().await?;
        let call = self.started_call(&mut tx).await?;
        if call["name"] != "git" || call["arguments"]["op"] != "commit" {
            bail!("only a journaled commit creates a checkout's session branch");
        }
        // Only the lease holder, still attached to the workspace, branches the shared
        // tree. The CHECK constraint pins the branch to starkbot/<session-id>.
        let changed = sqlx::query(
            "INSERT INTO checkout_branches(session_id,workspace_id,dir,branch,created_at)
              SELECT s.id,w.workspace_id,w.dir,$5,$6 FROM workspace_checkouts w JOIN sessions s ON s.id=$1 AND s.workspace_id=w.workspace_id
              WHERE w.workspace_id=$2 AND w.dir=$3 AND w.repo=$4 AND w.lease_session_id=$1 ON CONFLICT DO NOTHING",
        )
        .bind(db::id(runtime.session.id))
        .bind(db::id(workspace_id))
        .bind(&checkout.dir)
        .bind(&checkout.repo)
        .bind(&checkout.branch)
        .bind(db::ts(db::now()))
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if changed != 1 {
            bail!("checkout binding changed before its session branch was recorded");
        }
        store::append_event(
            &mut tx,
            runtime.fence.run_id,
            "checkout_branch_created",
            json!({"tool_call_id":self.call_id,"workspace_id":workspace_id,"repo":checkout.repo,"dir":checkout.dir,"branch":checkout.branch}),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }
    async fn attach_workspace(&self, id: Uuid) -> Result<Vec<Checkout>> {
        let runtime = self.runtime;
        let mut tx = runtime.fence.transaction().await?;
        let call = self.started_call(&mut tx).await?;
        if call["name"] != "workspace_create" {
            bail!("only a journaled workspace_create attaches a session to its bot's workspace");
        }
        if store::reusable_bot_workspace(&mut tx, runtime.session.bot_id, runtime.fence.run_id).await? != Some(id) {
            bail!("the bot workspace changed or its Buildr connection is not this run's; request workspace_create again");
        }
        if store::workspace_busy(&mut tx, id, runtime.fence.run_id).await? {
            bail!("another session's run is active in the bot workspace; retry after it finishes");
        }
        // Admits bindings only to this bot's workspace.
        if !store::attach_session_workspace(&mut tx, runtime.session.id, id).await? {
            bail!("session is already bound to a different workspace");
        }
        store::append_event(&mut tx, runtime.fence.run_id, "workspace_bound", json!({"workspace_id":id,"binding":"attached"})).await?;
        let checkouts = store::workspace_checkouts(&mut tx, runtime.session.id, Some(id)).await?;
        tx.commit().await?;
        Ok(checkouts)
    }
    async fn retire_bot_workspace(&self, id: Uuid) -> Result<()> {
        let runtime = self.runtime;
        let mut tx = runtime.fence.transaction().await?;
        let call = self.started_call(&mut tx).await?;
        if call["name"] != "workspace_create" {
            bail!("only a journaled workspace_create retires a deleted bot workspace");
        }
        // Its checkout rows stay as history; nothing can bind the deleted workspace again
        // (it stays in bot_workspace_history).
        sqlx::query("DELETE FROM bot_workspaces WHERE bot_id=$1 AND workspace_id=$2")
            .bind(db::id(runtime.session.bot_id))
            .bind(db::id(id))
            .execute(&mut *tx)
            .await?;
        store::append_event(&mut tx, runtime.fence.run_id, "bot_workspace_retired", json!({"workspace_id":id,"reason":"deleted_in_buildr"})).await?;
        tx.commit().await?;
        Ok(())
    }
    async fn take_checkout_lease(&self, workspace_id: Uuid, checkout: &Checkout) -> Result<()> {
        let runtime = self.runtime;
        let mut tx = runtime.fence.transaction().await?;
        let call: ToolCall = serde_json::from_value(self.started_call(&mut tx).await?)?;
        if ToolExecutor::permission(&call)? == Permission::Read {
            bail!("read tools never take a checkout's working-tree lease");
        }
        if self.session_workspace(&mut tx).await? != Some(workspace_id) {
            bail!("session workspace binding changed before the checkout lease was taken");
        }
        if store::workspace_busy(&mut tx, workspace_id, runtime.fence.run_id).await? {
            bail!("another session's run is active in this workspace; retry after it finishes");
        }
        if let Some(holder) = checkout.lease_session_id.filter(|holder| *holder != runtime.session.id) {
            // A clean tree alone is not enough while the holder is active: its run may
            // still write, or its remote job may.
            if !store::session_idle(&mut tx, holder).await? {
                match store::unreconciled_run(&mut tx, holder).await? {
                    Some(run) => bail!(
                        "session {holder}, which holds the lease of checkout {}, is not working but awaits reconciliation of unresolved remote operations in run {run}; waiting will not help: tell the user to open that session in Starkbot and use Resolve on its run (marking each unresolved operation as happened or not), or to have the bot's owner or an admin use Release lease on that checkout on the bot's page in Starkbot (leases are Starkbot's, not Buildr's: never send the user to Buildr for this), then retry",
                        checkout.dir
                    ),
                    None => bail!(
                        "session {holder}, which holds the lease of checkout {}, is active (a run queued, running or awaiting input); retry after it finishes; if that session is stuck, the bot's owner or an admin can use Release lease on that checkout on the bot's page in Starkbot (leases are Starkbot's, not Buildr's: never send the user to Buildr for this)",
                        checkout.dir
                    ),
                }
            }
            // A checkout without git history (the unpublished app, including during its
            // publication) cannot be proven clean: its lease never transfers.
            if checkout.repo.is_none() {
                bail!(
                    "session {holder} holds the lease of checkout {}, which has no git history to verify clean; it frees when that session releases the workspace",
                    checkout.dir
                );
            }
        }
        // Compare-and-set: the lease moves only from the holder the executor observed.
        let changed = sqlx::query(
            "UPDATE workspace_checkouts SET lease_session_id=$4 WHERE workspace_id=$1 AND dir=$2 AND repo IS $3 AND lease_session_id IS $5",
        )
        .bind(db::id(workspace_id))
        .bind(&checkout.dir)
        .bind(&checkout.repo)
        .bind(db::id(runtime.session.id))
        .bind(db::opt_id(checkout.lease_session_id))
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if changed != 1 {
            bail!("the working-tree lease of checkout {} changed concurrently; retry", checkout.dir);
        }
        store::append_event(
            &mut tx,
            runtime.fence.run_id,
            "checkout_lease_acquired",
            json!({"tool_call_id":self.call_id,"workspace_id":workspace_id,"repo":checkout.repo,"dir":checkout.dir,"previous_session_id":checkout.lease_session_id}),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }
    async fn release_own_lease(&self, workspace_id: Uuid, checkout: &Checkout) -> Result<()> {
        let runtime = self.runtime;
        let mut tx = runtime.fence.transaction().await?;
        let released = sqlx::query("UPDATE workspace_checkouts SET lease_session_id=NULL WHERE workspace_id=$1 AND dir=$2 AND lease_session_id=$3")
            .bind(db::id(workspace_id))
            .bind(&checkout.dir)
            .bind(db::id(runtime.session.id))
            .execute(&mut *tx)
            .await?
            .rows_affected();
        if released == 1 {
            store::append_event(
                &mut tx,
                runtime.fence.run_id,
                "checkout_lease_released",
                json!({"tool_call_id":self.call_id,"workspace_id":workspace_id,"repo":checkout.repo,"dir":checkout.dir,"reason":"base_sync_failed"}),
            )
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }
    async fn checkout_synced(&self, workspace_id: Uuid, note: Value) -> Result<()> {
        let runtime = self.runtime;
        let mut tx = runtime.fence.transaction().await?;
        store::append_event(
            &mut tx,
            runtime.fence.run_id,
            "checkout_synced",
            json!({
                "tool_call_id":self.call_id,"workspace_id":workspace_id,"repo":note["repo"],"dir":note["dir"],
                "base":note["base"],"sha":note["sha"],"previous":note["previous"],
            }),
        )
        .await?;
        tx.commit().await?;
        *self.synced.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(note);
        Ok(())
    }
    fn synced_note(&self) -> Option<Value> {
        self.synced.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
    }
    async fn lease_holder_idle(&self, holder: Uuid) -> Result<bool> {
        let mut tx = self.runtime.fence.transaction().await?;
        let idle = store::session_idle(&mut tx, holder).await?;
        tx.commit().await?;
        Ok(idle)
    }
    async fn release_idle_lease(&self, workspace_id: Uuid, checkout: &Checkout) -> Result<bool> {
        let runtime = self.runtime;
        let Some(holder) = checkout.lease_session_id.filter(|holder| *holder != runtime.session.id) else { return Ok(false) };
        if checkout.repo.is_none() {
            return Ok(false);
        }
        let mut tx = runtime.fence.transaction().await?;
        let bound = self.session_workspace(&mut tx).await?;
        let current: Option<Option<Uuid>> = sqlx::query("SELECT lease_session_id FROM workspace_checkouts WHERE workspace_id=$1 AND dir=$2 AND repo=$3")
            .bind(db::id(workspace_id))
            .bind(&checkout.dir)
            .bind(&checkout.repo)
            .fetch_optional(&mut *tx)
            .await?
            .map(|row| row.opt_uuid("lease_session_id"))
            .transpose()?;
        // Idleness is re-checked inside the write transaction, just before the release.
        if bound != Some(workspace_id) || current != Some(Some(holder)) || !store::session_idle(&mut tx, holder).await? {
            return Ok(false);
        }
        sqlx::query("UPDATE workspace_checkouts SET lease_session_id=NULL WHERE workspace_id=$1 AND dir=$2 AND lease_session_id=$3")
            .bind(db::id(workspace_id))
            .bind(&checkout.dir)
            .bind(db::id(holder))
            .execute(&mut *tx)
            .await?;
        store::append_event(
            &mut tx,
            runtime.fence.run_id,
            "checkout_lease_reclaimed",
            json!({"tool_call_id":self.call_id,"workspace_id":workspace_id,"repo":checkout.repo,"dir":checkout.dir,"previous":holder}),
        )
        .await?;
        tx.commit().await?;
        Ok(true)
    }
    async fn checkpoint_state(&self) -> Result<Option<Value>> {
        let mut tx = self.runtime.fence.transaction().await?;
        let checkpoint = sqlx::query_scalar("SELECT checkpoint FROM tool_invocations WHERE run_id=$1 AND call_id=$2")
            .bind(db::id(self.runtime.fence.run_id))
            .bind(&self.call_id)
            .fetch_one(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(checkpoint)
    }
}

pub fn configured_runtime(state: AppState, session: Session, fence: Fence) -> Arc<RunRuntime> {
    Arc::new(RunRuntime::new(state, session, fence))
}
