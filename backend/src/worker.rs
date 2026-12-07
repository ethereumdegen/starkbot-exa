//! The run worker: claims the scheduler lease for the next run ([`scheduler::claim`]),
//! drives the agent with the run's pinned connections, and records the outcome
//! ([`scheduler::finish`]). While a run executes, [`scheduler::heartbeat`] renews the
//! lease in its own small write transactions; the runtime never holds a write
//! transaction across a model or Buildr request, so renewal is never starved. A run whose
//! lease was lost is recorded `failed` ([`scheduler::fail_lost_lease`]). On server
//! shutdown the lease is released ([`scheduler::release`]) and the run stays recoverable;
//! [`drain`] waits for that, then closes the database.
use crate::{
    AppState,
    db,
    prompts::PROMPTS,
    runtime::configured_runtime,
    scheduler::{self, finish, supervise},
    store::{self, Fence},
};
use anyhow::Result;
use serde_json::json;
use starkbot_agent::AgentConfig;
use starkbot_core::{Permission, SessionMode};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Starts the worker loop: one run at a time, woken by `AppState::wake` or every 500 ms.
pub fn start(state: AppState) {
    tokio::spawn(async move {
        loop {
            if state.shutdown.is_cancelled() {
                break;
            }
            match scheduler::claim(&state).await {
                Ok(Some((session, fence))) => {
                    if let Err(error) = drive(state.clone(), session, fence).await {
                        tracing::warn!(error=%store::redact_text(&error.to_string(),&state.config),"run worker stopped");
                    }
                    // Claim again at once: more runs may be queued.
                    continue;
                }
                Ok(None) => {}
                Err(error) => tracing::warn!(error=%error,"scheduler cannot claim run"),
            }
            tokio::select! {
                _ = state.shutdown.cancelled() => break,
                _ = state.wake.notified() => {},
                _ = tokio::time::sleep(Duration::from_millis(500)) => {},
            }
        }
        state.scheduler_done.cancel();
    });
}
/// How long shutdown waits for the run worker to stop (it releases the lease of a run it
/// was driving); within Render's 30-second stop window.
pub const DRAIN_WAIT: Duration = Duration::from_secs(25);

/// Server shutdown after HTTP has drained: cancels `state.shutdown` (if not yet), waits up
/// to `wait` for the run worker to stop, then closes both pools so the WAL is
/// checkpointed and removed. `false` when the worker did not stop in time.
pub async fn drain(state: &AppState, wait: Duration) -> bool {
    state.shutdown.cancel();
    let stopped = tokio::time::timeout(wait, state.scheduler_done.cancelled()).await.is_ok();
    if !stopped {
        tracing::warn!(seconds = wait.as_secs(), "run worker did not stop in time; its lease expires on its own");
    }
    if tokio::time::timeout(Duration::from_secs(5), state.db.close()).await.is_err() {
        tracing::warn!("database connections still in use after 5s; exiting without a final checkpoint");
    }
    stopped
}
/// How long a run that exceeded its wall-clock limit gets to observe cancellation (tools
/// stop observing remote jobs promptly and report honestly) before the worker abandons it.
const RUN_STOP_GRACE: Duration = Duration::from_secs(30);

/// Drives one claimed run to its outcome.
pub async fn drive(state: AppState, session: starkbot_core::Session, fence: Fence) -> Result<()> {
    // The limit counts from claim: it bounds how long this run holds the lease.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(u64::try_from(state.config.max_run_secs).unwrap_or(u64::MAX));
    let mut over_budget = false;
    let configured = crate::integrations::state_for_run(&state, &session, fence.run_id).await;
    let configuration_error = configured.as_ref().err().map(|e| e.2.clone());
    let state = configured.unwrap_or(state);
    let runtime = configured_runtime(state.clone(), session.clone(), fence.clone());
    let cancel = CancellationToken::new();
    let heartbeat = scheduler::heartbeat(fence.clone(), cancel.clone(), state.shutdown.clone());
    let outcome = if let Some(error) = configuration_error {
        Err(anyhow::anyhow!(error))
    } else if let (Some(provider_name), Some(model)) = (session.provider.as_deref(), session.model.as_deref()) {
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
        Err(anyhow::anyhow!("select a provider and model in this session before sending"))
    };
    let outcome = match runtime.flush_text().await {
        Ok(()) => outcome,
        Err(error) => Err(error),
    };
    // The heartbeat keeps the lease renewed through the final commit. The final text and
    // error are redacted with the run's set, including secrets it injected.
    let finalization = if state.shutdown.is_cancelled() {
        Ok(())
    } else if heartbeat.reason() == Some(scheduler::Stop::LeaseLost) {
        scheduler::fail_lost_lease(&state, session.id, &fence).await.map(drop)
    } else {
        let mut finishing = state.clone();
        finishing.config = runtime.config();
        match finish(&finishing, session.id, &fence, outcome, over_budget).await {
            // The lease expired between the last renewal and the final commit.
            Err(error) if error.to_string().contains("execution lease lost") => {
                scheduler::fail_lost_lease(&state, session.id, &fence).await.map(drop)
            }
            other => other,
        }
    };
    heartbeat.stop().await;
    // Shutdown leaves running work recoverable; uncertain in-flight mutations are inspected before replay.
    if state.shutdown.is_cancelled() {
        let _ = scheduler::release(&fence).await;
    }
    finalization
}
/// The run's tool list. An approved plan flips the session to default mode before its run
/// resumes; that run's pending propose_plan call must still reach the runtime to consume it.
pub(crate) async fn run_tools(fence: &Fence, remote_available: bool, mode: SessionMode) -> Result<Vec<starkbot_core::ToolDefinition>> {
    let mut tools = tools_for_run(remote_available, mode);
    if mode == SessionMode::Default {
        let mut tx = fence.transaction().await?;
        let resuming: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM approvals WHERE run_id=$1 AND status='approved' AND json_extract(tool_call,'$.name')='propose_plan')",
        )
        .bind(db::id(fence.run_id))
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        if resuming {
            tools.push(propose_plan_definition());
        }
    }
    Ok(tools)
}
/// Tools a run may call. Plan mode keeps read-only exploration, workspace lifecycle
/// (still policy/approval-gated), todo/task/skill, and adds `propose_plan`. With Buildr,
/// `secrets_list` names the Secrets Store entries shell tools may inject (not in plan
/// mode, which cannot use secrets).
pub(crate) fn tools_for_run(
    remote_available: bool,
    mode: SessionMode,
) -> Vec<starkbot_core::ToolDefinition> {
    let mut tools = if remote_available {
        let mut remote = starkbot_buildr::ToolExecutor::definitions();
        remote.push(crate::secret_use::definition());
        remote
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
const PLAN_TOOLS: [&str; 23] = [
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
    "pull_requests",
    "pull_request_read",
    "issues",
    "issue_read",
    "ci_status",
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
#[cfg(test)]
mod tests {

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
            "answer questions about pull requests, issues and CI directly with pull_requests, pull_request_read, issues, issue_read and ci_status",
            "never say you cannot list or read them",
            "post exactly one pull_request_review",
            "Never invent issues",
            "idle holders never block",
            "never take over unrelated work just to run commands or tests",
            "never modify other checkouts from shell",
            "doc comments, names and messages match what the code actually does",
            "before concluding a change is already on main",
            "call secrets_list",
            "request them by name in the secrets argument",
        ] {
            assert!(guidance.contains(expected), "missing: {expected}");
        }
    }

    /// Plan mode offers only read-only exploration, workspace lifecycle, todo/task/skill
    /// and `propose_plan`; default mode never offers `propose_plan`.
    #[test]
    fn plan_mode_offers_only_read_tools() {
        use starkbot_core::{Permission, SessionMode};
        let names = |mode| -> Vec<String> { super::tools_for_run(true, mode).into_iter().map(|tool| tool.name).collect() };
        let plan = names(SessionMode::Plan);
        for kept in ["read", "glob", "grep", "git", "workspace_status", "workspace_create", "workspace_wake", "repo_clone", "todo", "task", "skill", "propose_plan",
            "pull_requests", "pull_request_read", "issues", "issue_read", "ci_status"] {
            assert!(plan.iter().any(|name| name == kept), "plan mode keeps {kept}");
        }
        for dropped in ["write", "edit", "bash", "build", "test", "serve", "serve_stop", "preview", "expose", "fetch", "render", "publish_repository", "publication_snapshot", "workspace_hibernate", "pull_request", "pull_request_review", "secrets_list"] {
            assert!(!plan.iter().any(|name| name == dropped), "plan mode drops {dropped}");
        }
        let default = names(SessionMode::Default);
        assert!(default.iter().any(|name| name == "write") && default.iter().any(|name| name == "skill") && default.iter().any(|name| name == "secrets_list"));
        assert!(!default.iter().any(|name| name == "propose_plan"));
        let no_remote: Vec<String> = super::tools_for_run(false, SessionMode::Default).into_iter().map(|tool| tool.name).collect();
        assert!(!no_remote.iter().any(|name| name == "write" || name == "secrets_list") && no_remote.iter().any(|name| name == "skill"));
        assert!(super::plan_allows("propose_plan", &Permission::PlanApproval) && super::plan_allows("repo_clone", &Permission::Write));
        assert!(super::plan_allows("read", &Permission::Read) && !super::plan_allows("write", &Permission::Write) && !super::plan_allows("git", &Permission::Write));
        for github in ["pull_requests", "pull_request_read", "issues", "issue_read", "ci_status"] {
            assert!(super::plan_allows(github, &Permission::Read), "plan mode allows {github}");
        }
    }
}
