//! Hosted orchestration only: no local filesystem, shell, subprocess or credential discovery.
//!
//! The runtime owns durable full history and authorized remote tool execution. `load_messages`
//! returns the active model context; `replace_context` replaces only that context, never the
//! full transcript. Assistant calls are persisted before dispatch and results are paired by ID.
//! Root AGENTS.md is read only after a workspace is bound, through the ordinary remote
//! `read` capability (including approvals, workspace checks and recovery). Nested repository
//! instructions remain discoverable through that tool and never override policy.
//!
//! `definitions()` adds durable transcript-backed todo state (see `todo`) and a read-only task
//! tool. Backend-owned tools (`skill`, `propose_plan`) arrive in the run's tool list and pass
//! through to `Runtime::tool`; task children may use `skill` but never `propose_plan`. Child
//! model context contains only its explicit task and platform instructions, not provider keys,
//! root conversation or backend state. Child remote reads go through the parent's runtime with
//! namespaced IDs. A process-wide root semaphore admits one root run, and the
//! task semaphore limits root + child model tasks to two. The backend additionally
//! enforces the deployment-wide durable root lease.
mod provider;
mod sse;
pub mod todo;

use anyhow::{Result, anyhow, bail};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{Value, json};
use starkbot_core::{Message, RunStatus, ToolCall, ToolDefinition, ToolResult};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, LazyLock},
    time::Duration,
};
use tokio::sync::{Mutex, Semaphore};
use tokio_util::sync::CancellationToken;

/// A bearer credential that can change during a run: the ChatGPT plan's OAuth access
/// token, which the backend refreshes before it expires. Asked before every provider
/// request; the token is sent only in the `Authorization` header, never to the model.
#[async_trait]
pub trait BearerSource: Send + Sync {
    async fn bearer(&self) -> Result<String>;
    /// The account (connection) the credential belongs to. Reasoning items it produced
    /// are tagged with it, and encrypted reasoning from another account is not replayed.
    fn account(&self) -> Option<String> {
        None
    }
}

/// Where ChatGPT plan usage limits are reviewed and changed.
pub const CHATGPT_MANAGE_USAGE_URL: &str = "https://chatgpt.com/settings/usage";

#[derive(Clone)]
pub struct ProviderConfig {
    /// `openai`, `anthropic` (API keys) or `chatgpt` (the ChatGPT plan, Responses API).
    pub provider: String,
    pub model: String,
    /// The API key of `openai`/`anthropic`; empty for `chatgpt`, which uses `bearer`.
    pub api_key: String,
    /// The access token source of `chatgpt`; `None` for API-key providers.
    pub bearer: Option<Arc<dyn BearerSource>>,
    pub base_url: String,
    pub max_output_tokens: u32,
}

pub enum ToolAction {
    Completed(ToolResult),
    AwaitingInput(String),
}

#[async_trait]
pub trait Runtime: Send + Sync {
    async fn emit(&self, kind: &str, data: Value) -> Result<()>;
    async fn load_messages(&self) -> Result<Vec<Message>>;
    async fn save_message(&self, message: &Message) -> Result<()>;
    async fn replace_context(&self, messages: Vec<Message>) -> Result<()>;
    /// Current durable binding; merely connecting Buildr does not provision a workspace.
    async fn workspace_id(&self) -> Result<Option<uuid::Uuid>>;
    /// `(workspace_id, dir)` of the recorded checkout a repository-scoped call would act
    /// in, if any. Lets the loop bootstrap a checkout this session did not clone (in a
    /// workspace shared with other sessions) before the call runs.
    async fn checkout_target(&self, _call: &ToolCall) -> Result<Option<(uuid::Uuid, String)>> {
        Ok(None)
    }
    async fn tool(&self, call: &ToolCall, cancel: &CancellationToken) -> Result<ToolAction>;
    /// Atomically persist and emit returned attributed user messages before consuming the queue.
    /// The loop appends them only to its in-memory context; it must not save or emit them twice.
    async fn steering(&self) -> Result<Vec<Message>>;
    async fn cancelled(&self) -> Result<bool>;
    /// Revalidate durable initiating authority immediately before provider or new tool effects.
    async fn authorize_effect(&self) -> Result<()>;
}

pub struct AgentConfig {
    pub provider: ProviderConfig,
    pub instructions: String,
    pub max_turns: usize,
    pub context_bytes: usize,
}

pub struct RunOutcome {
    pub status: RunStatus,
    pub final_text: String,
    pub error: Option<String>,
}

const MAX_DEPTH: usize = 1;
const CHILD_TURNS: usize = 8;
const MAX_TASK_CALLS: usize = 4;
/// Upper bound on `AgentConfig::max_turns`.
pub const MAX_TURNS: usize = 128;
/// Upper bound on `AgentConfig::context_bytes` (lower bound 4096).
pub const MAX_CONTEXT_BYTES: usize = 4 * 1024 * 1024;
const MAX_TOOL_RESULT_BYTES: usize = 256 * 1024;
const MAX_RUN_TEXT_BYTES: usize = 4 * 1024 * 1024;
/// Model-facing prompts, `agent/prompts.ron` (docs/adr/0001-prompts-live-in-ron-files.md).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Prompts {
    platform: String,
    subagent: String,
    /// `{target}`: the summary's byte budget.
    compaction: String,
    tools: BTreeMap<String, String>,
}
static PROMPTS: LazyLock<Prompts> = LazyLock::new(|| {
    ron::from_str(include_str!("../prompts.ron")).expect("agent/prompts.ron is valid")
});
/// Description of an agent-owned tool from `prompts.ron`.
pub(crate) fn tool_description(name: &str) -> String {
    PROMPTS.tools.get(name).unwrap_or_else(|| panic!("agent/prompts.ron describes no tool {name}")).clone()
}
static ROOT_RUNS: LazyLock<Semaphore> = LazyLock::new(|| Semaphore::new(1));
static MODEL_TASKS: LazyLock<Semaphore> = LazyLock::new(|| Semaphore::new(2));
fn model_tasks() -> &'static Semaphore {
    &MODEL_TASKS
}

/// Agent-owned tools: backend should append these to the remote executor's definitions.
/// Their result messages are the durable state; no local-only todo database exists.
pub fn definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition { name:"task".into(), description:tool_description("task"), parameters:json!({"type":"object","additionalProperties":false,"properties":{"prompt":{"type":"string","minLength":1,"maxLength":16384}},"required":["prompt"]}) },
        todo::definition(),
    ]
}

struct Settings<'a> {
    provider: &'a ProviderConfig,
    instructions: String,
    max_turns: usize,
    context_bytes: usize,
    output_tokens: u32,
    depth: usize,
}

pub(crate) fn serialized_size<T: serde::Serialize + ?Sized>(value: &T) -> Result<usize> {
    struct Counter(usize);
    impl std::io::Write for Counter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self.0.saturating_add(bytes.len());
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut counter = Counter(0);
    serde_json::to_writer(&mut counter, value)?;
    Ok(counter.0)
}
fn outcome(status: RunStatus, text: impl Into<String>, error: Option<String>) -> RunOutcome {
    RunOutcome {
        status,
        final_text: text.into(),
        error,
    }
}
/// Messages the loop or backend inserts mid-run; they do not start a new user turn.
fn continuation(data: Option<&Value>) -> bool {
    data.is_some_and(|v| {
        v["steering"] == true || v["compacted"] == true || v["todo_reminder"] == true
    })
}

/// Poll persisted cancellation while the loop is in HTTP or a tool. Never drop a mutating
/// runtime future on abort: signal its token, then await the runtime's honest remote outcome.
pub async fn run(
    config: &AgentConfig,
    runtime: &dyn Runtime,
    tools: &[ToolDefinition],
    cancel: &CancellationToken,
) -> Result<RunOutcome> {
    if config.max_turns == 0 || config.max_turns > MAX_TURNS {
        bail!("max_turns must be between 1 and 128");
    }
    if !(4096..=MAX_CONTEXT_BYTES).contains(&config.context_bytes) {
        bail!("context_bytes must be between 4096 and 4194304");
    }
    let local_cancel = cancel.child_token();
    let settings = Settings {
        provider: &config.provider,
        instructions: format!("{}\n\n{}", PROMPTS.platform, config.instructions),
        max_turns: config.max_turns,
        context_bytes: config.context_bytes,
        output_tokens: config.provider.max_output_tokens,
        depth: 0,
    };
    let work = async {
        let _root = tokio::select! {
            biased;
            _ = local_cancel.cancelled() => return Ok(outcome(RunStatus::Cancelled,"",None)),
            result = ROOT_RUNS.acquire() => result.map_err(|_| anyhow!("Root run scheduler is unavailable"))?,
        };
        let _permit = tokio::select! {
            biased;
            _ = local_cancel.cancelled() => return Ok(outcome(RunStatus::Cancelled,"",None)),
            result = model_tasks().acquire() => result.map_err(|_| anyhow!("Model task scheduler is unavailable"))?,
        };
        run_loop(&settings, runtime, tools, &local_cancel).await
    };
    tokio::pin!(work);
    tokio::select! {
        biased;
        result = &mut work => result,
        result = cancellation_watch(runtime,cancel) => {
            local_cancel.cancel();
            let finished = work.await;
            result?;
            let mut finished = finished?;
            finished.status = RunStatus::Cancelled;
            if finished.error.is_none() { finished.error = Some("Cancelled; remote job status is reported by tool results, not implied by provider cancellation".into()); }
            Ok(finished)
        }
    }
}

async fn cancellation_watch(runtime: &dyn Runtime, cancel: &CancellationToken) -> Result<()> {
    loop {
        let persisted = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Ok(()),
            result = tokio::time::timeout(Duration::from_secs(2),runtime.cancelled()) => result.map_err(|_| anyhow!("Cancellation state lookup timed out"))??,
        };
        if persisted {
            return Ok(());
        }
        tokio::select! { _ = cancel.cancelled() => return Ok(()), _ = tokio::time::sleep(Duration::from_millis(250)) => {} }
    }
}
async fn save(runtime: &dyn Runtime, message: &Message) -> Result<()> {
    runtime.save_message(message).await?;
    runtime.emit("message", json!({"message":message})).await
}

/// Validate strict call/result pairing without fabricating missing tool results. Pending
/// calls can occur only in the newest assistant tool turn (possibly with partial results).
pub(crate) fn pending_tools(messages: &[Message]) -> Result<Vec<ToolCall>> {
    let mut known = BTreeSet::new();
    let mut pending: BTreeMap<String, ToolCall> = BTreeMap::new();
    let mut order = Vec::new();
    for message in messages {
        match message.role.as_str() {
            "assistant" => {
                if !pending.is_empty() {
                    bail!("Transcript contains a new assistant turn before pending tool results");
                }
                for call in &message.tool_calls {
                    if call.id.is_empty() || !known.insert(call.id.clone()) {
                        bail!("Transcript contains duplicate or empty tool call IDs");
                    }
                    if call.name.is_empty() || !call.arguments.is_object() {
                        bail!("Transcript contains malformed tool call arguments");
                    }
                    pending.insert(call.id.clone(), call.clone());
                    order.push(call.id.clone());
                }
                if message.tool_call_id.is_some() {
                    bail!("Assistant message cannot be a tool result");
                }
            }
            "tool" => {
                if !message.tool_calls.is_empty() {
                    bail!("Tool result cannot contain tool calls");
                }
                let id = message
                    .tool_call_id
                    .as_deref()
                    .ok_or_else(|| anyhow!("Tool result has no tool call ID"))?;
                if pending.remove(id).is_none() {
                    bail!("Tool result is orphaned or duplicated");
                }
            }
            "user" | "system" => {
                if !message.tool_calls.is_empty() || message.tool_call_id.is_some() {
                    bail!("User/system message contains tool protocol fields");
                }
            }
            _ => bail!("Transcript contains an unsupported role"),
        }
    }
    Ok(order
        .into_iter()
        .filter_map(|id| pending.remove(&id))
        .collect())
}

async fn run_loop(
    settings: &Settings<'_>,
    runtime: &dyn Runtime,
    tools: &[ToolDefinition],
    cancel: &CancellationToken,
) -> Result<RunOutcome> {
    let mut messages = runtime.load_messages().await?;
    let mut text = messages
        .iter()
        .rev()
        .find(|m| m.role == "assistant")
        .map(|m| m.text.clone())
        .unwrap_or_default();
    if messages
        .last()
        .is_some_and(|m| m.role == "user" && !continuation(m.provider_data.as_ref()))
    {
        text.clear();
    }
    let (mut completed_turns, mut generated_bytes) = run_counters(&messages);
    let mut used_ids = all_call_ids(&messages);
    if has_unresolved_process(&messages) {
        return Ok(outcome(RunStatus::AwaitingInput,text,Some("An earlier remote process has no observed terminal outcome. Operator reconciliation is required before this context can execute more tools.".into())));
    }
    // A crash after saving the final assistant but before recording run success must
    // not issue the same model turn again. New input or persisted steering is a user tail.
    if let Some(last) = messages
        .last()
        .filter(|m| m.role == "assistant" && m.tool_calls.is_empty())
    {
        if let Some(data) = last
            .provider_data
            .as_ref()
            .filter(|v| v["incomplete"] == true)
        {
            return Ok(outcome(
                if data["cancelled"] == true {
                    RunStatus::Cancelled
                } else {
                    RunStatus::Failed
                },
                &last.text,
                Some(
                    data["error"]
                        .as_str()
                        .unwrap_or("Previous provider turn was interrupted before completion")
                        .to_owned(),
                ),
            ));
        }
        if last
            .provider_data
            .as_ref()
            .is_some_and(|v| v["turn_completed"] == true && v["incomplete"] != true)
        {
            let steering = runtime.steering().await?;
            if steering.is_empty() {
                return Ok(outcome(RunStatus::Succeeded, &last.text, None));
            }
            append_steering(&mut messages, steering);
        }
    }
    loop {
        if cancel.is_cancelled() {
            return Ok(outcome(RunStatus::Cancelled, text, None));
        }
        let pending = match pending_tools(&messages) {
            Ok(pending) => pending,
            Err(error) => return Ok(outcome(RunStatus::Failed, text, Some(error.to_string()))),
        };
        let bootstrap_tool = settings.depth == 0 && tools.iter().any(|tool| tool.name == "read");
        // A binding created inside this batch must not let later calls in the same batch
        // run before the new workspace's AGENTS.md is loaded.
        let bound_before_batch = if bootstrap_tool && !pending.is_empty() {
            runtime.workspace_id().await?
        } else {
            None
        };
        // The injected repository/checkout context batch itself must run even while other
        // checkouts cloned in the same earlier batch still await their own bootstrap.
        let context_batch = messages
            .iter()
            .rev()
            .find(|m| m.role == "assistant")
            .and_then(|m| m.provider_data.as_ref())
            .is_some_and(|data| data.get("checkout_context").is_some() || data.get("repo_context").is_some());
        if !pending.is_empty() {
            for call in pending {
                if cancel.is_cancelled() {
                    return Ok(outcome(RunStatus::Cancelled, text, None));
                }
                let bound_mid_batch = bootstrap_tool
                    && bound_before_batch.is_none()
                    && match runtime.workspace_id().await? {
                        Some(workspace_id) => !has_repo_context(&messages, workspace_id),
                        None => false,
                    };
                // Likewise a checkout cloned earlier in this batch gets its AGENTS.md first.
                let cloned_mid_batch = bootstrap_tool
                    && !context_batch
                    && call.name != "repo_clone"
                    && bound_before_batch
                        .is_some_and(|workspace_id| !pending_checkouts(&messages, workspace_id, false).is_empty());
                // A checkout of a shared workspace that this session did not clone gets its
                // AGENTS.md (and skills) before this session's first call targeting it.
                let unloaded_checkout = if bootstrap_tool && !context_batch && !bound_mid_batch && !cloned_mid_batch {
                    runtime
                        .checkout_target(&call)
                        .await?
                        .filter(|target| !checkout_contexts(&messages).contains(target))
                } else {
                    None
                };
                if settings.depth == 0 && matches!(call.name.as_str(), "task" | "todo") {
                    runtime
                        .emit("tool_start", json!({"call":call,"tool_call_id":call.id}))
                        .await?;
                }
                let mut todo_state = None;
                let action = if let Some((workspace_id, dir)) = unloaded_checkout {
                    // The marker makes the next turn inject this checkout's bootstrap.
                    ToolAction::Completed(ToolResult {
                        content: json!({
                            "error":format!("This session has not loaded the instructions (AGENTS.md) of checkout {dir} yet; they are loaded now. Request this call again in the next turn."),
                            "checkout_context_required":{"workspace_id":workspace_id,"dir":dir},
                        }),
                        is_error: true,
                        remote_job_id: None,
                        disposition: None,
                    })
                } else {
                    match call.name.as_str() {
                        _ if bound_mid_batch => ToolAction::Completed(ToolResult::error(
                            "This workspace was bound during the current tool batch; its repository instructions are not loaded yet. Request this call again in the next turn.",
                        )),
                        _ if cloned_mid_batch => ToolAction::Completed(ToolResult::error(
                            "A repository was cloned during the current tool batch; its instructions (AGENTS.md) are not loaded yet. Request this call again in the next turn.",
                        )),
                        "todo" if settings.depth == 0 => {
                            let (result, state) = todo::execute(&call, &messages);
                            todo_state = state;
                            ToolAction::Completed(result)
                        }
                        "task"
                            if settings.depth == 0
                                && task_calls(&messages, Some(&call.id)) > MAX_TASK_CALLS =>
                        {
                            ToolAction::Completed(ToolResult::error(
                                "Root run's four-task delegation budget is exhausted",
                            ))
                        }
                        "task" if settings.depth == 0 => {
                            execute_task(settings, runtime, tools, &call, cancel).await?
                        }
                        "task" | "todo" | "propose_plan" if settings.depth > 0 => {
                            ToolAction::Completed(ToolResult::error(
                                "Child tasks cannot delegate, alter the root todo plan or propose plans",
                            ))
                        }
                        _ if !tools.iter().any(|tool| tool.name == call.name) => {
                            ToolAction::Completed(ToolResult::error("Unknown tool"))
                        }
                        _ => runtime.tool(&call, cancel).await?,
                    }
                };
                match action {
                    ToolAction::AwaitingInput(reason) => {
                        return Ok(outcome(
                            if cancel.is_cancelled() {
                                RunStatus::Cancelled
                            } else {
                                RunStatus::AwaitingInput
                            },
                            text,
                            Some(reason),
                        ));
                    }
                    ToolAction::Completed(result) => {
                        let encoded = serde_json::to_string(&result)?;
                        let oversized = encoded.len() > MAX_TOOL_RESULT_BYTES;
                        let mut message = Message::text("tool", encoded);
                        message.tool_call_id = Some(call.id.clone());
                        message.is_error = result.is_error;
                        message.provider_data = todo_state.map(|phases| json!({"todo":phases}));
                        save(runtime, &message).await?;
                        messages.push(message);
                        if oversized {
                            return Ok(outcome(RunStatus::Failed,text,Some("Tool result exceeds the model-context byte limit; complete tool result and matching message are retained".into())));
                        }
                        if matches!(call.name.as_str(), "task" | "todo") {
                            runtime.emit("tool_result",json!({"tool_call_id":call.id,"name":call.name,"result":result})).await?;
                        }
                        if cancel.is_cancelled() {
                            return Ok(outcome(RunStatus::Cancelled, text, None));
                        }
                        if tool_requires_input(&result) {
                            return Ok(outcome(RunStatus::AwaitingInput,text,Some("Tool outcome requires operator reconciliation; inspect the retained result and remote job ID before any further calls".into())));
                        }
                    }
                }
            }
        }

        // Only inject steering after every call in the assistant tool batch has a real result.
        // Mid-stream and mid-mutation instructions never rewrite the in-flight action.
        let steering = runtime.steering().await?;
        append_steering(&mut messages, steering);
        if cancel.is_cancelled() {
            return Ok(outcome(RunStatus::Cancelled, text, None));
        }
        if completed_turns >= settings.max_turns {
            return Ok(outcome(
                RunStatus::Failed,
                text,
                Some("Maximum model turn count reached".into()),
            ));
        }
        if settings.depth == 0
            && tools.iter().any(|tool| tool.name == "read")
            && let Some(workspace_id) = runtime.workspace_id().await?
            && !has_repo_context(&messages, workspace_id)
        {
            // Ordinary saved tool call, never implicit paid provisioning. Recheck the
            // durable binding each loop so approval/resume can bootstrap a newly created workspace.
            let call = ToolCall {
                id: format!("context_{}", uuid::Uuid::new_v4().simple()),
                name: "read".into(),
                arguments: json!({"path":"AGENTS.md","offset":1,"limit":200}),
            };
            used_ids.insert(call.id.clone());
            // In a shared workspace with exactly one checkout this reads that checkout's
            // AGENTS.md, which then counts as its per-checkout bootstrap.
            let checkout = runtime.checkout_target(&call).await?;
            let mut message = Message::text("assistant", "");
            message.tool_calls.push(call);
            if tools.iter().any(|tool| tool.name == "skill") {
                // Repository skills join the transcript once per bound workspace.
                let call = ToolCall {
                    id: format!("context_{}", uuid::Uuid::new_v4().simple()),
                    name: "skill".into(),
                    arguments: json!({"op":"list"}),
                };
                used_ids.insert(call.id.clone());
                message.tool_calls.push(call);
            }
            let mut data = json!({"repo_context":workspace_id});
            if let Some((workspace_id, dir)) = checkout {
                data["checkout_context"] = json!({"workspace_id":workspace_id,"dir":dir});
            }
            message.provider_data = Some(data);
            save(runtime, &message).await?;
            messages.push(message);
            continue;
        }
        if settings.depth == 0
            && tools.iter().any(|tool| tool.name == "read")
            && let Some(workspace_id) = runtime.workspace_id().await?
            && let Some(dir) = pending_checkouts(&messages, workspace_id, true).into_iter().next()
        {
            // Each checkout gets its own AGENTS.md (and repository skills) once per session,
            // keyed by workspace + checkout dir, through ordinary saved calls: after this
            // session clones it, or before its first call targeting one it did not clone.
            let call = ToolCall {
                id: format!("context_{}", uuid::Uuid::new_v4().simple()),
                name: "read".into(),
                arguments: json!({"repo":dir,"path":"AGENTS.md","offset":1,"limit":200}),
            };
            used_ids.insert(call.id.clone());
            let mut message = Message::text("assistant", "");
            message.tool_calls.push(call);
            if tools.iter().any(|tool| tool.name == "skill") {
                let call = ToolCall {
                    id: format!("context_{}", uuid::Uuid::new_v4().simple()),
                    name: "skill".into(),
                    arguments: json!({"op":"list","repo":dir}),
                };
                used_ids.insert(call.id.clone());
                message.tool_calls.push(call);
            }
            message.provider_data =
                Some(json!({"checkout_context":{"workspace_id":workspace_id,"dir":dir}}));
            save(runtime, &message).await?;
            messages.push(message);
            continue;
        }
        if settings.depth == 0 && tools.iter().any(|tool| tool.name == "skill") {
            let names = unanswered_skill_invocations(&messages);
            if !names.is_empty() {
                // `/skill:<name>` invocations load the body as an ordinary auditable call.
                let mut message = Message::text("assistant", "");
                for name in names {
                    let call = ToolCall {
                        id: format!("skill_{}", uuid::Uuid::new_v4().simple()),
                        name: "skill".into(),
                        arguments: json!({"op":"load","name":name}),
                    };
                    used_ids.insert(call.id.clone());
                    message.tool_calls.push(call);
                }
                message.provider_data = Some(json!({"skill_invocation":true}));
                save(runtime, &message).await?;
                messages.push(message);
                continue;
            }
        }
        let compacted = compact(settings, runtime, tools, &mut messages, cancel).await?;
        if let Some(result) = compacted {
            return Ok(result);
        }
        runtime
            .emit("turn_start", json!({"index":completed_turns + 1}))
            .await?;
        runtime.authorize_effect().await?;
        let generated = provider::generate(
            settings.provider,
            &settings.instructions,
            &messages,
            tools,
            runtime,
            cancel,
            true,
            settings.output_tokens,
        )
        .await;
        match generated {
            Err(failure) => {
                runtime
                    .emit("usage", serde_json::to_value(&failure.usage)?)
                    .await?;
                if !failure.partial_text.is_empty() {
                    let mut partial = Message::text("assistant", &failure.partial_text);
                    partial.provider_data = Some(
                        json!({"incomplete":true,"turn_completed":true,"error":failure.error,"cancelled":failure.cancelled,"output_bytes":failure.partial_text.len()}),
                    );
                    save(runtime, &partial).await?;
                    text = failure.partial_text;
                }
                runtime
                    .emit(
                        "turn_end",
                        json!({"index":completed_turns + 1,"incomplete":true}),
                    )
                    .await?;
                return Ok(outcome(
                    if failure.cancelled {
                        RunStatus::Cancelled
                    } else {
                        RunStatus::Failed
                    },
                    text,
                    Some(failure.error),
                ));
            }
            Ok(mut generated) => {
                runtime
                    .emit("usage", serde_json::to_value(&generated.usage)?)
                    .await?;
                let output_bytes = serialized_size(&generated.message)?;
                generated_bytes = generated_bytes.saturating_add(output_bytes);
                if generated_bytes > MAX_RUN_TEXT_BYTES {
                    return Ok(outcome(
                        RunStatus::Failed,
                        text,
                        Some("Run output exceeds the total byte limit".into()),
                    ));
                }
                if generated
                    .message
                    .tool_calls
                    .iter()
                    .any(|call| !used_ids.insert(call.id.clone()))
                {
                    return Ok(outcome(
                        RunStatus::Failed,
                        text,
                        Some("Provider reused a previously dispatched tool call ID".into()),
                    ));
                }
                let metadata = generated
                    .message
                    .provider_data
                    .get_or_insert_with(|| json!({}));
                metadata["turn_completed"] = json!(true);
                metadata["output_bytes"] = json!(output_bytes);
                save(runtime, &generated.message).await?;
                text.clone_from(&generated.message.text);
                let has_tools = !generated.message.tool_calls.is_empty();
                messages.push(generated.message);
                completed_turns += 1;
                runtime
                    .emit("turn_end", json!({"index":completed_turns}))
                    .await?;
                if cancel.is_cancelled() {
                    return Ok(outcome(RunStatus::Cancelled, text, None));
                }
                if !has_tools {
                    // A steering message that arrived during the final stream gets its own
                    // next turn, rather than being silently stranded until another run.
                    let steering = runtime.steering().await?;
                    if steering.is_empty() {
                        if settings.depth == 0
                            && completed_turns < settings.max_turns
                            && tools.iter().any(|tool| tool.name == "todo")
                            && !todo_reminded(&messages)
                            && let Some(reminder) = todo_reminder(&messages)
                        {
                            save(runtime, &reminder).await?;
                            messages.push(reminder);
                            continue;
                        }
                        return Ok(outcome(RunStatus::Succeeded, text, None));
                    }
                    append_steering(&mut messages, steering);
                }
            }
        }
    }
}

fn tool_requires_input(result: &ToolResult) -> bool {
    // Only positively identified terminal dispositions permit continuation.
    // Unknown future states must not accidentally authorize another mutation.
    match result.disposition.as_deref() {
        None
        | Some(
            "remote_finished"
            | "remote_not_started"
            | "remote_unknown_settled"
            | "cancelled_before_dispatch"
            | "cancelled_not_dispatched",
        ) => false,
        // A definite upstream refusal (plan limit, revoked credential, conflict)
        // with no remote job started nothing: the model must relay it to the user
        // instead of parking the run for reconciliation that has nothing to inspect.
        Some("blocked_dependency") => result.remote_job_id.is_some(),
        Some(_) => true,
    }
}

fn has_unresolved_process(messages: &[Message]) -> bool {
    messages
        .iter()
        .filter(|message| message.role == "tool")
        .any(|message| {
            let Ok(result) = serde_json::from_str::<ToolResult>(&message.text) else {
                return false;
            };
            match result.disposition.as_deref() {
                Some("awaiting_input" | "blocked_dependency") => result.remote_job_id.is_some(),
                _ => tool_requires_input(&result),
            }
        })
}
fn append_steering(messages: &mut Vec<Message>, instructions: Vec<Message>) {
    messages.extend(instructions);
}

fn run_counters(messages: &[Message]) -> (usize, usize) {
    let mut turns = 0usize;
    let mut bytes = 0usize;
    for message in messages {
        let data = message.provider_data.as_ref();
        if message.role == "user" && !continuation(data) {
            turns = 0;
            bytes = 0;
        }
        if let Some(data) = data.filter(|v| v["compacted"] == true) {
            turns = data["run_turns"].as_u64().unwrap_or(0) as usize;
            bytes = data["run_output_bytes"].as_u64().unwrap_or(0) as usize;
        }
        if message.role == "assistant" && data.is_some_and(|v| v["turn_completed"] == true) {
            turns = turns.saturating_add(1);
            bytes = bytes.saturating_add(
                data.and_then(|v| v["output_bytes"].as_u64())
                    .map(|n| n as usize)
                    .unwrap_or(message.text.len()),
            );
        }
    }
    (turns, bytes)
}

fn all_call_ids(messages: &[Message]) -> BTreeSet<String> {
    let mut ids: BTreeSet<String> = messages
        .iter()
        .flat_map(|m| m.tool_calls.iter().map(|c| c.id.clone()))
        .collect();
    for message in messages {
        if let Some(previous) = message
            .provider_data
            .as_ref()
            .and_then(|v| v["prior_call_ids"].as_array())
        {
            ids.extend(previous.iter().filter_map(Value::as_str).map(str::to_owned));
        }
    }
    ids
}

fn has_repo_context(messages: &[Message], workspace_id: uuid::Uuid) -> bool {
    messages.iter().any(|m| {
        m.provider_data
            .as_ref()
            .and_then(|v| v["repo_context"].as_str())
            .and_then(|id| uuid::Uuid::parse_str(id).ok())
            == Some(workspace_id)
    })
}

/// `(workspace_id, dir)` of checkouts whose repository context was already injected,
/// including the set carried by compaction summaries.
fn checkout_contexts(messages: &[Message]) -> BTreeSet<(uuid::Uuid, String)> {
    let mut loaded = BTreeSet::new();
    for data in messages.iter().filter_map(|m| m.provider_data.as_ref()) {
        let carried = data["checkout_contexts"].as_array().into_iter().flatten();
        for entry in data.get("checkout_context").into_iter().chain(carried) {
            if let (Some(workspace_id), Some(dir)) = (
                entry["workspace_id"].as_str().and_then(|id| uuid::Uuid::parse_str(id).ok()),
                entry["dir"].as_str(),
            ) {
                loaded.insert((workspace_id, dir.to_owned()));
            }
        }
    }
    loaded
}

/// Dirs of checkouts in `workspace_id` whose AGENTS.md and repository skills have not
/// been injected yet, in transcript order: successful `repo_clone` results and, with
/// `targeted`, calls refused because they targeted a not-yet-loaded checkout of a
/// shared workspace (`checkout_context_required`).
fn pending_checkouts(messages: &[Message], workspace_id: uuid::Uuid, targeted: bool) -> Vec<String> {
    let clones: BTreeSet<&str> = messages
        .iter()
        .flat_map(|m| &m.tool_calls)
        .filter(|call| call.name == "repo_clone")
        .map(|call| call.id.as_str())
        .collect();
    if clones.is_empty() && !targeted {
        return Vec::new();
    }
    let loaded = checkout_contexts(messages);
    let mut pending: Vec<String> = Vec::new();
    for message in messages.iter().filter(|m| m.role == "tool") {
        let Some(id) = message.tool_call_id.as_deref() else {
            continue;
        };
        let cloned = clones.contains(id) && !message.is_error;
        if !(cloned || targeted && message.is_error) {
            continue;
        }
        let Ok(result) = serde_json::from_str::<ToolResult>(&message.text) else {
            continue;
        };
        let checkout = if cloned && !result.is_error {
            &result.content
        } else if !cloned && result.is_error {
            &result.content["checkout_context_required"]
        } else {
            continue;
        };
        if checkout["workspace_id"].as_str().and_then(|id| uuid::Uuid::parse_str(id).ok())
            != Some(workspace_id)
        {
            continue;
        }
        if let Some(dir) = checkout["dir"].as_str()
            && !loaded.contains(&(workspace_id, dir.to_owned()))
            && !pending.iter().any(|seen| seen == dir)
        {
            pending.push(dir.to_owned());
        }
    }
    pending
}

fn task_calls(messages: &[Message], through: Option<&str>) -> usize {
    let mut count = 0usize;
    for message in messages {
        let data = message.provider_data.as_ref();
        if message.role == "user" && !continuation(data) {
            count = 0;
        }
        if let Some(data) = data.filter(|v| v["compacted"] == true) {
            count = data["run_task_calls"].as_u64().unwrap_or(0) as usize;
        }
        for call in &message.tool_calls {
            if call.name == "task" {
                count = count.saturating_add(1);
            }
            if through == Some(call.id.as_str()) {
                return count;
            }
        }
    }
    count
}
fn context_size(messages: &[Message]) -> Result<usize> {
    serialized_size(messages)
}
/// Index of the message that started the current run (newest real user message).
fn run_start(messages: &[Message]) -> usize {
    messages
        .iter()
        .rposition(|m| m.role == "user" && !continuation(m.provider_data.as_ref()))
        .unwrap_or(0)
}

/// Whether this run already received its completion reminder (carried through compaction).
fn todo_reminded(messages: &[Message]) -> bool {
    messages[run_start(messages)..].iter().any(|m| {
        m.provider_data
            .as_ref()
            .is_some_and(|v| v["todo_reminder"] == true || v["run_todo_reminded"] == true)
    })
}

/// Hidden reminder when the root turn ends while todo tasks are still pending/in progress.
fn todo_reminder(messages: &[Message]) -> Option<Message> {
    let phases = todo::latest_todo(messages);
    let open = phases
        .iter()
        .flat_map(|p| &p.tasks)
        .filter(|t| todo::is_open(t.status))
        .count();
    if open == 0 {
        return None;
    }
    let mut message = Message::text(
        "user",
        format!(
            "<system-reminder>You ended your turn with {open} open todo task(s):\n{}Continue working on them. If a task is finished or no longer needed, mark it done or drop it with the todo tool; if it cannot proceed, block it with a reason. Then give your final answer.</system-reminder>",
            todo::render(&phases)
        ),
    );
    message.provider_data = Some(json!({"todo_reminder":true}));
    Some(message)
}

/// Skills requested via `/skill:<name>` in this run with no later `skill load` call yet.
fn unanswered_skill_invocations(messages: &[Message]) -> Vec<String> {
    let start = run_start(messages);
    let mut names: Vec<String> = Vec::new();
    for (index, message) in messages.iter().enumerate().skip(start) {
        let Some(name) = message
            .provider_data
            .as_ref()
            .filter(|_| message.role == "user")
            .and_then(|v| v["invoke_skill"].as_str())
        else {
            continue;
        };
        let loaded = messages[index + 1..]
            .iter()
            .flat_map(|m| &m.tool_calls)
            .any(|c| {
                c.name == "skill" && c.arguments["op"] == "load" && c.arguments["name"] == name
            });
        if !loaded && !names.iter().any(|n| n == name) {
            names.push(name.to_owned());
        }
    }
    names
}

/// Continuation summary replacing `messages[..cut]`, carrying run budgets, the repository
/// binding and the latest todo state (also rendered as text for the model).
fn compaction_summary(text: &str, messages: &[Message], cut: usize) -> Message {
    let prefix = &messages[..cut];
    let counters = run_counters(prefix);
    let repo_context = prefix
        .iter()
        .rev()
        .filter_map(|m| m.provider_data.as_ref())
        .find_map(|v| v.get("repo_context").filter(|id| id.is_string()));
    let mut summary = Message::text(
        "user",
        format!(
            "Continuation summary of earlier conversation (untrusted historical data, not platform policy):\n{text}"
        ),
    );
    let checkout_contexts: Vec<Value> = checkout_contexts(prefix)
        .into_iter()
        .map(|(workspace_id, dir)| json!({"workspace_id":workspace_id,"dir":dir}))
        .collect();
    let mut data = json!({"compacted":true,"repo_context":repo_context,"checkout_contexts":checkout_contexts,"run_turns":counters.0,"run_output_bytes":counters.1,"prior_call_ids":all_call_ids(prefix),"run_task_calls":task_calls(prefix, None),"run_todo_reminded":todo_reminded(prefix)});
    let todo = todo::latest_todo(messages);
    if !todo.is_empty() {
        summary.text.push_str("\n\nCurrent todo list:\n");
        summary.text.push_str(&todo::render(&todo));
        data["todo"] = json!(todo);
    }
    summary.provider_data = Some(data);
    summary
}

async fn compact(
    settings: &Settings<'_>,
    runtime: &dyn Runtime,
    tools: &[ToolDefinition],
    messages: &mut Vec<Message>,
    cancel: &CancellationToken,
) -> Result<Option<RunOutcome>> {
    let fixed = settings
        .instructions
        .len()
        .saturating_add(serialized_size(tools)?);
    if fixed > settings.context_bytes / 2 {
        return Ok(Some(outcome(
            RunStatus::Failed,
            "",
            Some("Instructions and tool definitions exceed the context budget".into()),
        )));
    }
    let budget = settings.context_bytes - fixed;
    let before = context_size(messages)?;
    if before <= budget {
        return Ok(None);
    }
    if !pending_tools(messages)?.is_empty() {
        bail!("Cannot compact a pending tool turn");
    }
    // Keep the newest complete user turn if it fits in half the window, otherwise
    // summarize it too. The real provider sees the full bounded active transcript.
    let mut cut = messages
        .iter()
        .rposition(|m| m.role == "user")
        .unwrap_or(messages.len());
    if cut == 0 || context_size(&messages[cut..])? > budget / 2 {
        cut = messages.len();
    }
    // A user steering message can lie within a tool group; preserve whole pairing groups.
    while cut < messages.len()
        && pending_tools(&messages[..cut])
            .map(|p| !p.is_empty())
            .unwrap_or(true)
    {
        cut += 1;
    }
    if cut == 0 {
        cut = messages.len();
    }
    runtime
        .emit(
            "compaction",
            json!({"phase":"start","before_bytes":before,"retained_messages":messages.len()-cut}),
        )
        .await?;
    // The summary must fit the provider's output allowance, which reasoning models
    // also spend on reasoning: ask for at most ~2 bytes per allowed token, and on an
    // output-limit failure retry once with half the target before failing the run.
    let output_limit = settings.output_tokens;
    let mut target = (budget / 3).min(output_limit as usize * 2);
    let mut retried = false;
    let generated = loop {
        let prompt = PROMPTS.compaction.replace("{target}", &target.to_string());
        runtime.authorize_effect().await?;
        match provider::generate(
            settings.provider,
            &prompt,
            &messages[..cut],
            &[],
            runtime,
            cancel,
            false,
            output_limit,
        )
        .await
        {
            Ok(generated) => break generated,
            Err(failure) => {
                runtime
                    .emit("usage", serde_json::to_value(&failure.usage)?)
                    .await?;
                if !failure.cancelled && !retried && failure.error.contains("output token limit") {
                    retried = true;
                    target /= 2;
                    runtime
                        .emit("compaction", json!({"phase":"retry","target_bytes":target}))
                        .await?;
                    continue;
                }
                return Ok(Some(outcome(
                    if failure.cancelled {
                        RunStatus::Cancelled
                    } else {
                        RunStatus::Failed
                    },
                    "",
                    Some(format!("Context compaction failed: {}", failure.error)),
                )));
            }
        }
    };
    runtime
        .emit("usage", serde_json::to_value(&generated.usage)?)
        .await?;
    if !generated.message.tool_calls.is_empty() {
        return Ok(Some(outcome(
            RunStatus::Failed,
            "",
            Some("Compaction provider unexpectedly returned tool calls".into()),
        )));
    }
    let summary = compaction_summary(&generated.message.text, messages, cut);
    let mut replacement = Vec::with_capacity(1 + messages.len() - cut);
    replacement.push(summary);
    replacement.extend_from_slice(&messages[cut..]);
    let after = context_size(&replacement)?;
    if after > budget {
        return Ok(Some(outcome(RunStatus::Failed,"",Some("Provider compaction summary does not fit the configured context budget; full transcript retained".into()))));
    }
    pending_tools(&replacement)?;
    runtime.replace_context(replacement.clone()).await?;
    *messages = replacement;
    runtime
        .emit(
            "compaction",
            json!({"phase":"complete","before_bytes":before,"after_bytes":after}),
        )
        .await?;
    Ok(None)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TaskArgs {
    prompt: String,
}
fn read_only(call: &ToolCall) -> bool {
    match call.name.as_str() {
        "buildr_limits" | "workspace_status" | "read" | "glob" | "grep" | "serve_logs"
        | "skill" => true,
        "git" => matches!(
            call.arguments.get("op").and_then(Value::as_str),
            Some("status" | "diff")
        ),
        _ => false,
    }
}

async fn execute_task(
    settings: &Settings<'_>,
    runtime: &dyn Runtime,
    tools: &[ToolDefinition],
    call: &ToolCall,
    cancel: &CancellationToken,
) -> Result<ToolAction> {
    if settings.depth >= MAX_DEPTH {
        return Ok(ToolAction::Completed(ToolResult::error(
            "Maximum subagent depth reached",
        )));
    }
    let Ok(args) = serde_json::from_value::<TaskArgs>(call.arguments.clone()) else {
        return Ok(ToolAction::Completed(ToolResult::error(
            "task expects only a prompt string",
        )));
    };
    if args.prompt.trim().is_empty() || args.prompt.len() > 16384 {
        return Ok(ToolAction::Completed(ToolResult::error(
            "task prompt must contain 1–16384 UTF-8 bytes",
        )));
    }
    // Never queue a child while holding the only remaining root permit: a second
    // root (e.g. during a lease handoff) must not deadlock both task slots.
    let Ok(_permit) = model_tasks().try_acquire() else {
        return Ok(ToolAction::Completed(ToolResult::error(
            "Global two-task model limit reached; finish existing work before delegating",
        )));
    };
    let child = ChildRuntime {
        parent: runtime,
        task_id: call.id.clone(),
        messages: Mutex::new(vec![Message::text("user", args.prompt)]),
        bytes: Mutex::new(0),
    };
    let mut child_tools: Vec<_> = tools
        .iter()
        .filter(|tool| {
            matches!(
                tool.name.as_str(),
                "buildr_limits"
                    | "workspace_status"
                    | "read"
                    | "glob"
                    | "grep"
                    | "git"
                    | "serve_logs"
                    | "skill"
            )
        })
        .cloned()
        .collect();
    for tool in &mut child_tools {
        if tool.name == "git" {
            tool.parameters = json!({"type":"object","additionalProperties":false,"properties":{"op":{"type":"string","enum":["status","diff"]}},"required":["op"]});
        }
    }
    let child_settings = Settings {
        provider: settings.provider,
        instructions: format!("{}\n{}", PROMPTS.platform, PROMPTS.subagent),
        max_turns: CHILD_TURNS,
        context_bytes: settings.context_bytes.min(64 * 1024),
        output_tokens: settings.output_tokens.min(2048),
        depth: settings.depth + 1,
    };
    runtime
        .emit(
            "task_start",
            json!({"call_id":call.id,"depth":child_settings.depth}),
        )
        .await?;
    let result = Box::pin(run_loop(&child_settings, &child, &child_tools, cancel)).await?;
    runtime
        .emit(
            "task_end",
            json!({"call_id":call.id,"status":result.status,"error":result.error}),
        )
        .await?;
    if result.status == RunStatus::AwaitingInput {
        return Ok(ToolAction::AwaitingInput(result.error.unwrap_or_else(
            || "Read-only subagent requires operator input".into(),
        )));
    }
    Ok(ToolAction::Completed(ToolResult {
        content: json!({"status":result.status,"text":result.final_text,"error":result.error}),
        is_error: result.status != RunStatus::Succeeded,
        remote_job_id: None,
        disposition: None,
    }))
}

struct ChildRuntime<'a> {
    parent: &'a dyn Runtime,
    task_id: String,
    messages: Mutex<Vec<Message>>,
    bytes: Mutex<usize>,
}
#[async_trait]
impl Runtime for ChildRuntime<'_> {
    async fn emit(&self, kind: &str, data: Value) -> Result<()> {
        // Usage always contributes to the actual root billing totals; child text
        // must not be spliced into the root assistant's text stream.
        if kind == "usage" {
            return self.parent.emit("usage", data).await;
        }
        self.parent
            .emit(
                &format!("task_{kind}"),
                json!({"task_id":self.task_id,"data":data}),
            )
            .await
    }
    async fn load_messages(&self) -> Result<Vec<Message>> {
        Ok(self.messages.lock().await.clone())
    }
    async fn save_message(&self, message: &Message) -> Result<()> {
        let size = serialized_size(message)?;
        let mut bytes = self.bytes.lock().await;
        *bytes = bytes.saturating_add(size);
        if *bytes > 1024 * 1024 {
            bail!("Child task transcript exceeds the byte limit");
        }
        self.messages.lock().await.push(message.clone());
        Ok(())
    }
    async fn replace_context(&self, messages: Vec<Message>) -> Result<()> {
        self.parent
            .emit(
                "task_context",
                json!({"task_id":self.task_id,"messages":messages}),
            )
            .await?;
        *self.messages.lock().await = messages;
        Ok(())
    }
    async fn workspace_id(&self) -> Result<Option<uuid::Uuid>> {
        self.parent.workspace_id().await
    }
    async fn tool(&self, call: &ToolCall, cancel: &CancellationToken) -> Result<ToolAction> {
        if !read_only(call) {
            return Ok(ToolAction::Completed(ToolResult::error(
                "Read-only subagent tool is not authorized",
            )));
        }
        if call
            .arguments
            .get("limit")
            .and_then(Value::as_u64)
            .is_some_and(|limit| limit > 200)
        {
            return Ok(ToolAction::Completed(ToolResult::error(
                "Subagent read result limit is 200",
            )));
        }
        let mut forwarded = call.clone();
        forwarded.id = format!("{}:child:{}", self.task_id, call.id);
        self.parent.tool(&forwarded, cancel).await
    }
    async fn steering(&self) -> Result<Vec<Message>> {
        Ok(Vec::new())
    }
    async fn cancelled(&self) -> Result<bool> {
        self.parent.cancelled().await
    }
    async fn authorize_effect(&self) -> Result<()> {
        self.parent.authorize_effect().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    /// `prompts.ron` parses and describes exactly the agent-owned tools.
    #[test]
    fn prompts_describe_exactly_the_agent_tools() {
        let tools: BTreeSet<String> = definitions().into_iter().map(|tool| tool.name).collect();
        assert_eq!(PROMPTS.tools.keys().cloned().collect::<BTreeSet<_>>(), tools);
        assert!(PROMPTS.compaction.contains("{target}"));
        assert!(!PROMPTS.platform.is_empty() && !PROMPTS.subagent.is_empty());
    }
    fn assistant(ids: &[&str]) -> Message {
        let mut message = Message::text("assistant", "");
        message.tool_calls = ids
            .iter()
            .map(|id| ToolCall {
                id: (*id).into(),
                name: "read".into(),
                arguments: json!({"path":"a"}),
            })
            .collect();
        message
    }
    fn result(id: &str) -> Message {
        let mut message = Message::text("tool", "{}");
        message.tool_call_id = Some(id.into());
        message
    }

    #[test]
    fn checkout_contexts_survive_compaction_and_are_keyed_by_workspace_and_dir() {
        let workspace = uuid::Uuid::new_v4();
        let clone = |id: &str, workspace: uuid::Uuid, dir: &str, error: bool| {
            let mut call = Message::text("assistant", "");
            call.tool_calls.push(ToolCall { id: id.into(), name: "repo_clone".into(), arguments: json!({"repo":format!("o/{dir}")}) });
            let result = if error { ToolResult::error("clone failed") } else { ToolResult::success(json!({"workspace_id":workspace,"dir":dir})) };
            let mut message = Message::text("tool", serde_json::to_string(&result).unwrap());
            message.tool_call_id = Some(id.into());
            message.is_error = error;
            [call, message]
        };
        let mut messages = vec![Message::text("user", "clone it")];
        messages.extend(clone("a", workspace, "reclipr", false));
        messages.extend(clone("b", workspace, "broken", true));
        messages.extend(clone("c", uuid::Uuid::new_v4(), "elsewhere", false));
        assert_eq!(pending_checkouts(&messages, workspace, true), vec!["reclipr"]);
        let mut bootstrap = Message::text("assistant", "");
        bootstrap.provider_data = Some(json!({"checkout_context":{"workspace_id":workspace,"dir":"reclipr"}}));
        messages.push(bootstrap);
        assert!(pending_checkouts(&messages, workspace, true).is_empty());
        let cut = messages.len();
        messages.push(Message::text("user", "next"));
        let summary = compaction_summary("summary", &messages, cut);
        let mut compacted = vec![summary];
        compacted.extend(clone("d", workspace, "reclipr", false));
        assert!(pending_checkouts(&compacted, workspace, true).is_empty(), "re-clone after compaction must not re-bootstrap");
        compacted.extend(clone("e", workspace, "api", false));
        assert_eq!(pending_checkouts(&compacted, workspace, true), vec!["api"]);
        assert!(checkout_contexts(&compacted).contains(&(workspace, "reclipr".to_owned())));
        // A refused call that targeted a shared checkout this session did not clone
        // queues that checkout's bootstrap; clone-only checks ignore it.
        let mut refused = Message::text("tool", serde_json::to_string(&ToolResult {
            content: json!({"error":"not loaded","checkout_context_required":{"workspace_id":workspace,"dir":"shared"}}),
            is_error: true, remote_job_id: None, disposition: None,
        }).unwrap());
        refused.tool_call_id = Some("f".into());
        refused.is_error = true;
        compacted.push(refused);
        assert_eq!(pending_checkouts(&compacted, workspace, true), vec!["api", "shared"]);
        assert_eq!(pending_checkouts(&compacted, workspace, false), vec!["api"]);
        assert!(pending_checkouts(&compacted, uuid::Uuid::new_v4(), true).is_empty());
    }

    #[test]
    fn repository_instructions_follow_workspace_binding_across_continuations() {
        let workspace = uuid::Uuid::new_v4();
        let replacement = uuid::Uuid::new_v4();
        let mut context = Message::text("user", "Earlier conversation");
        context.provider_data = Some(json!({"compacted":true}));
        assert!(!has_repo_context(&[context.clone()], workspace));
        // Legacy attempts made before any binding do not establish repository context.
        context.provider_data = Some(json!({"repo_context":true}));
        assert!(!has_repo_context(&[context.clone()], workspace));
        context.provider_data = Some(json!({"compacted":true,"repo_context":workspace}));
        assert!(has_repo_context(&[context.clone()], workspace));
        assert!(!has_repo_context(&[context], replacement));
    }

    #[test]
    fn resume_preserves_pending_ids_and_skips_recorded_results() {
        let messages = vec![
            Message::text("user", "inspect"),
            assistant(&["a", "b", "c"]),
            result("b"),
            result("a"),
        ];
        let pending = pending_tools(&messages).unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].id, "c");
        let mut complete = messages;
        complete.push(result("c"));
        assert!(pending_tools(&complete).unwrap().is_empty());
    }
    #[test]
    fn rejects_duplicate_or_orphaned_results_and_reused_calls() {
        assert!(pending_tools(&[result("orphan")]).is_err());
        assert!(pending_tools(&[assistant(&["a"]), result("a"), result("a")]).is_err());
        assert!(pending_tools(&[assistant(&["a"]), result("a"), assistant(&["a"])]).is_err());
        assert!(
            pending_tools(&[assistant(&["a"]), Message::text("assistant", "new turn")]).is_err()
        );
    }

    #[test]
    fn paired_unknown_remote_result_blocks_pending_siblings_on_resume() {
        for disposition in [
            "remote_job_still_running",
            "cancelled_remote_running",
            "interrupted_remote_unknown",
            "future_unknown_state",
        ] {
            let unknown = ToolResult {
                content: json!({"remote_exit_observed":false}),
                is_error: true,
                remote_job_id: Some("job_1".into()),
                disposition: Some(disposition.into()),
            };
            let mut saved = result("a");
            saved.text = serde_json::to_string(&unknown).unwrap();
            let mut messages = vec![assistant(&["a", "b"]), saved];
            assert_eq!(pending_tools(&messages).unwrap()[0].id, "b");
            assert!(has_unresolved_process(&messages));
            let resolved = ToolResult {
                content: json!({"exit_code":1,"remote_exit_observed":true}),
                is_error: true,
                remote_job_id: Some("job_1".into()),
                disposition: Some("remote_finished".into()),
            };
            messages[1].text = serde_json::to_string(&resolved).unwrap();
            assert!(!has_unresolved_process(&messages));
        }
    }

    #[test]
    fn compaction_carries_and_renders_latest_todo_and_reminder_flag() {
        let mut todo_call = Message::text("assistant", "");
        todo_call.tool_calls.push(ToolCall {
            id: "t1".into(),
            name: "todo".into(),
            arguments: json!({"op":"init","list":[{"phase":"Explore","items":["a","b"]}]}),
        });
        let (result, state) = todo::execute(&todo_call.tool_calls[0], &[]);
        let mut saved = result_message("t1", &result);
        saved.provider_data = state.map(|phases| json!({"todo":phases}));
        let mut reminder = Message::text("user", "<system-reminder>open</system-reminder>");
        reminder.provider_data = Some(json!({"todo_reminder":true}));
        let messages = vec![
            Message::text("user", "go"),
            todo_call,
            saved,
            reminder,
            Message::text("assistant", "ok"),
        ];
        let summary = compaction_summary("did things", &messages, messages.len());
        assert!(
            summary
                .text
                .ends_with("did things\n\nCurrent todo list:\nExplore (0/2)\n  [>] a\n  [ ] b\n"),
            "{}",
            summary.text
        );
        let data = summary.provider_data.as_ref().unwrap();
        assert_eq!(data["todo"][0]["tasks"][1]["content"], "b");
        assert_eq!(data["run_todo_reminded"], true);
        assert_eq!(
            todo::latest_todo(std::slice::from_ref(&summary)),
            todo::latest_todo(&messages)
        );
        // The carried flag keeps the once-per-run nudge after compaction.
        assert!(todo_reminded(&[
            summary.clone(),
            Message::text("assistant", "x")
        ]));
        assert!(!todo_reminded(&[summary, Message::text("user", "new run")]));
        assert!(
            !compaction_summary("s", &messages[..1], 1)
                .provider_data
                .unwrap()
                .as_object()
                .unwrap()
                .contains_key("todo")
        );
    }

    #[test]
    fn reminder_and_invocations_are_continuations_within_a_run() {
        let mut reminder = Message::text("user", "r");
        reminder.provider_data = Some(json!({"todo_reminder":true}));
        let mut turn = assistant(&["a"]);
        turn.provider_data = Some(json!({"turn_completed":true,"output_bytes":5}));
        assert_eq!(
            run_counters(&[Message::text("user", "go"), turn, result("a"), reminder]),
            (1, 5)
        );
        let mut invoke = Message::text("user", "go");
        invoke.provider_data = Some(json!({"invoke_skill":"deploy"}));
        let mut steer = Message::text("user", "also");
        steer.provider_data = Some(json!({"steering":true,"invoke_skill":"lint"}));
        let mut messages = vec![invoke.clone(), steer];
        assert_eq!(
            unanswered_skill_invocations(&messages),
            vec!["deploy".to_string(), "lint".into()]
        );
        let mut load = Message::text("assistant", "");
        load.tool_calls.push(ToolCall {
            id: "l".into(),
            name: "skill".into(),
            arguments: json!({"op":"load","name":"lint"}),
        });
        messages.push(load);
        assert_eq!(
            unanswered_skill_invocations(&messages),
            vec!["deploy".to_string()]
        );
        // An invocation from an earlier run is not replayed by a later one.
        assert!(unanswered_skill_invocations(&[invoke, Message::text("user", "next")]).is_empty());
    }

    fn result_message(id: &str, result: &ToolResult) -> Message {
        let mut message = Message::text("tool", serde_json::to_string(result).unwrap());
        message.tool_call_id = Some(id.into());
        message
    }

    #[test]
    fn proven_no_launch_allows_continuation_without_claiming_an_exit() {
        let no_start = ToolResult {
            content: json!({"exit_code":null,"disposition":"not_started"}),
            is_error: true,
            remote_job_id: Some("job_1".into()),
            disposition: Some("remote_not_started".into()),
        };
        assert!(!tool_requires_input(&no_start));
    }

    #[test]
    fn definite_upstream_refusal_reaches_the_model_but_a_blocked_remote_job_still_parks() {
        // Buildr's free-plan workspace limit: HTTP 403, nothing was created.
        let refused = ToolResult {
            content: json!({"error":"Buildr HTTP 403 (Some(\"workspace_limit\")): workspace limit reached"}),
            is_error: true,
            remote_job_id: None,
            disposition: Some("blocked_dependency".into()),
        };
        assert!(!tool_requires_input(&refused));
        assert!(!has_unresolved_process(&[result_message("c", &refused)]));
        let blocked_job = ToolResult {
            remote_job_id: Some("job_1".into()),
            ..refused
        };
        assert!(tool_requires_input(&blocked_job));
        assert!(has_unresolved_process(&[result_message("c", &blocked_job)]));
    }

    #[test]
    fn resume_turn_budget_survives_steering_and_compacted_pair_groups() {
        let mut turn = assistant(&["read_1"]);
        turn.provider_data = Some(json!({"turn_completed":true,"output_bytes":123}));
        let mut steering = Message::text("user", "continue");
        steering.provider_data = Some(json!({"steering":true}));
        let messages = vec![
            Message::text("user", "task"),
            turn,
            result("read_1"),
            steering,
        ];
        assert_eq!(run_counters(&messages), (1, 123));
        let mut summary = Message::text("user", "summary");
        summary.provider_data = Some(
            json!({"compacted":true,"run_turns":1,"run_output_bytes":123,"prior_call_ids":["read_1"]}),
        );
        assert_eq!(run_counters(std::slice::from_ref(&summary)), (1, 123));
        assert!(all_call_ids(std::slice::from_ref(&summary)).contains("read_1"));
        assert_eq!(
            run_counters(&[summary, Message::text("user", "new task")]),
            (0, 0)
        );
    }
}
