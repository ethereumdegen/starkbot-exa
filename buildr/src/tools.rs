use crate::{BuildrClient, IndeterminateError};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use starkbot_core::{Permission, ToolCall, ToolContext, ToolDefinition, ToolResult};
use std::time::Duration;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
#[path = "publication.rs"]
mod publication;

const HELPER: &str = include_str!("helper.py");
const MAX_CONTENT: usize = 128 * 1024;
const MAX_COMMAND: usize = 16000;

#[async_trait]
pub trait RemoteEvents: Send + Sync {
    async fn emit(&self, kind: &str, data: Value) -> Result<()>;
    async fn bind_workspace(&self, id: Uuid) -> Result<()>;
    async fn checkpoint(&self, state: Value) -> Result<()>;
    async fn checkpoint_state(&self) -> Result<Option<Value>>;
    async fn publication_state(&self) -> Result<Option<Value>> { Ok(None) }
    async fn bind_repository(&self, _publication: &Value) -> Result<()> {
        bail!("durable repository adoption is not supported by this runtime")
    }
}

#[derive(Clone)]
pub struct ToolExecutor {
    client: BuildrClient,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Empty {}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Create {
    name: Option<String>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PublishRepository {
    installation_id: i64,
    name: String,
    #[serde(default = "private_visibility")]
    visibility: String,
    description: Option<String>,
    commit_message: String,
    expected_snapshot: String,
}
fn private_visibility() -> String { "private".into() }
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Read {
    path: String,
    #[serde(default = "one")]
    offset: usize,
    #[serde(default = "two_hundred")]
    limit: usize,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Glob {
    #[serde(default = "all_files")]
    pattern: String,
    #[serde(default = "two_hundred")]
    limit: usize,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Grep {
    pattern: String,
    #[serde(default = "dot")]
    path: String,
    #[serde(default = "yes")]
    literal: bool,
    #[serde(default = "one_hundred")]
    limit: usize,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Write {
    path: String,
    content: String,
    #[serde(default = "missing")]
    expected_sha256: String,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Edit {
    path: String,
    expected_sha256: String,
    old: String,
    new: String,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Command {
    cmd: String,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct BuildCommand {
    cmd: String,
    timeout_secs: Option<u64>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Git {
    op: String,
    message: Option<String>,
    branch: Option<String>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Serve {
    cmd: String,
    #[serde(default = "default_port")]
    port: u16,
    #[serde(default = "ready_timeout")]
    ready_timeout_secs: u64,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct AppPath {
    #[serde(default = "slash")]
    path: String,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Expose {
    public: bool,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Render {
    #[serde(default = "slash")]
    path: String,
    preset: Option<String>,
    selectors: Option<Vec<String>>,
    full_page: Option<bool>,
    expect: Option<String>,
    wait: Option<Value>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Browser {
    op: String,
    session_id: Option<Uuid>,
    path: Option<String>,
    keep_alive_secs: Option<u64>,
    actions: Option<Vec<Action>>,
    preset: Option<String>,
    selectors: Option<Vec<String>>,
    full_page: Option<bool>,
    expect: Option<String>,
    wait: Option<Value>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Action {
    Click(String),
    Type(TypeAction),
    Press(String),
    Hover(String),
    Scroll(String),
    Select(SelectAction),
    Navigate(String),
    Wait(Value),
    Back(bool),
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct TypeAction {
    selector: String,
    text: String,
    #[serde(default)]
    append: bool,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SelectAction {
    selector: String,
    value: String,
}

fn one() -> usize {
    1
}
fn one_hundred() -> usize {
    100
}
fn two_hundred() -> usize {
    200
}
fn all_files() -> String {
    "**/*".into()
}
fn dot() -> String {
    ".".into()
}
fn slash() -> String {
    "/".into()
}
fn missing() -> String {
    "missing".into()
}
fn yes() -> bool {
    true
}
fn default_port() -> u16 {
    8080
}
fn ready_timeout() -> u64 {
    30
}
fn parse<T: serde::de::DeserializeOwned>(call: &ToolCall) -> Result<T> {
    T::deserialize(&call.arguments).with_context(|| format!("invalid {} arguments", call.name))
}
fn bounded(value: &str, max: usize, field: &str) -> Result<()> {
    if value.len() > max || value.contains('\0') {
        bail!("{field} is too long or contains NUL");
    }
    Ok(())
}
fn command(value: &str) -> Result<()> {
    bounded(value, MAX_COMMAND, "cmd")?;
    if value.trim().is_empty() {
        bail!("cmd must not be empty");
    }
    Ok(())
}
fn path(value: &str, allow_dot: bool) -> Result<()> {
    bounded(value, 4096, "path")?;
    if allow_dot && value == "." {
        return Ok(());
    }
    if value.is_empty()
        || value.starts_with('/')
        || value.contains('\\')
        || value
            .split('/')
            .any(|s| matches!(s, "" | "." | ".." | ".git"))
    {
        bail!("path must be checkout-relative without empty, parent, or .git components");
    }
    Ok(())
}
fn hash(value: &str, allow_missing: bool) -> Result<()> {
    if (allow_missing && value == "missing")
        || (value.len() == 64
            && value
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()))
    {
        Ok(())
    } else {
        bail!(
            "expected_sha256 must be the lowercase SHA256 from read{}",
            if allow_missing {
                " or 'missing' for a new file"
            } else {
                ""
            }
        )
    }
}
fn app_path(value: &str) -> Result<()> {
    bounded(value, 4096, "app path")?;
    // No scheme-relative references, alternate URL parsers, encoded path escapes,
    // or backslashes. Query strings remain useful for application inspection.
    let raw = value.split('?').next().unwrap_or("");
    if !value.starts_with('/')
        || value.starts_with("//")
        || value.contains('\\')
        || value.contains('#')
        || value.chars().any(char::is_control)
        || raw.contains('%')
        || raw.split('/').any(|s| matches!(s, "." | ".."))
    {
        bail!("expected a same-workspace absolute app path, not a URL");
    }
    Ok(())
}
fn look(
    preset: &Option<String>,
    selectors: &Option<Vec<String>>,
    expect: &Option<String>,
    wait: &Option<Value>,
) -> Result<()> {
    if let Some(preset) = preset {
        if !matches!(preset.as_str(), "phone" | "desktop") {
            bail!("preset must be phone or desktop");
        }
    }
    if let Some(selectors) = selectors {
        if selectors.len() > 20 {
            bail!("at most 20 selectors");
        }
        for selector in selectors {
            bounded(selector, 1000, "selector")?;
        }
    }
    if let Some(expect) = expect {
        bounded(expect, 4000, "expect")?;
    }
    if let Some(wait) = wait {
        validate_wait(wait)?;
    }
    Ok(())
}
fn validate_wait(wait: &Value) -> Result<()> {
    if matches!(wait.as_str(), Some("idle" | "load")) {
        return Ok(());
    }
    if let Some(object) = wait.as_object() {
        if object.len() == 1 {
            if let Some(selector) = object.get("selector").and_then(Value::as_str) {
                return bounded(selector, 1000, "wait selector");
            }
            if object
                .get("ms")
                .and_then(Value::as_u64)
                .is_some_and(|ms| ms <= 10000)
            {
                return Ok(());
            }
        }
    }
    bail!("wait must be load, idle, {{selector:string}}, or {{ms:0..10000}}");
}

impl ToolExecutor {
    pub fn new(client: BuildrClient) -> Self {
        Self { client }
    }
    /// Read-only owner diff, disabling configured command-execution hooks.
    pub async fn diff(&self, context: &ToolContext) -> Result<ToolResult> {
        let id = context.workspace_id.context("no workspace bound")?;
        let dir = self.repo_dir(id, context).await?;
        if context.repo.is_empty() {
            return Ok(ToolResult::success(json!({
                "repo":null,"diff":null,
                "message":"This empty project has no git repository; no git diff is available."
            })));
        }
        let value = self
            .client
            .request(
                "POST",
                &format!("/api/v1/workspaces/{id}/exec"),
                Some(&json!({"cmd":safe_git_read("diff"),"repo":dir})),
            )
            .await?;
        let exit = value["exit_code"]
            .as_i64()
            .context("Buildr diff response omitted exit_code")?;
        Ok(ToolResult {
            content: bounded_value(value),
            is_error: exit != 0,
            remote_job_id: None,
            disposition: None,
        })
    }
    /// Internal (non-model) repository skill index over `.starkbot/skills`, `.agents/skills`,
    /// `.claude/skills`. Outer error: transport/binding failure; inner: helper refusal text.
    pub async fn repo_skills(&self, context: &ToolContext) -> Result<std::result::Result<Value, String>> {
        self.internal_helper(context, "skills", json!({})).await
    }
    /// Read `SKILL.md` (frontmatter stripped) or a contained file under one repository skill dir.
    pub async fn repo_skill_file(&self, context: &ToolContext, dir: &str, path: Option<&str>) -> Result<std::result::Result<Value, String>> {
        self.internal_helper(context, "skill_read", json!({"dir":dir,"path":path})).await
    }
    async fn internal_helper(&self, context: &ToolContext, op: &str, args: Value) -> Result<std::result::Result<Value, String>> {
        let id = context.workspace_id.context("no workspace bound")?;
        let dir = self.repo_dir(id, context).await?;
        let cmd = helper_command(&dir, op, &args)?;
        let response = self.client
            .request("POST", &format!("/api/v1/workspaces/{id}/exec"), Some(&json!({"cmd":cmd,"repo":dir})))
            .await?;
        let output = response["output"].as_str().context("Buildr exec response omitted output")?;
        let result = parse_helper_output(output)
            .with_context(|| format!("remote Python helper failed; system /usr/bin/python3 is required: {}", output.chars().take(1000).collect::<String>()))?;
        Ok(if result["ok"] == true && response["exit_code"] == 0 {
            Ok(result["data"].clone())
        } else {
            Err(result["error"].as_str().unwrap_or("workspace helper failed").to_owned())
        })
    }
    /// Validate the complete arguments *before* obtaining a policy decision.
    /// Shell is intentionally broad: code can use the workspace's network and secrets.
    pub fn permission(call: &ToolCall) -> Result<Permission> {
        Ok(match call.name.as_str() {
            "github_installations" | "publication_snapshot" => {
                let _: Empty = parse(call)?;
                Permission::Read
            }
            "publish_repository" => {
                let a: PublishRepository = parse(call)?;
                if a.installation_id <= 0 || a.name.is_empty() || a.name.len() > 100
                    || !a.name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
                    || matches!(a.name.as_str(), "." | "..")
                    || !matches!(a.visibility.as_str(), "private" | "public") {
                    bail!("publication requires an installation, valid repository name and private/public visibility");
                }
                bounded(&a.commit_message, 4000, "commit_message")?;
                if a.commit_message.trim().is_empty() { bail!("commit_message is required"); }
                if let Some(description) = &a.description { bounded(description, 350, "description")?; }
                if a.expected_snapshot.len() != 64 || !a.expected_snapshot.bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
                    bail!("expected_snapshot must be the exact lowercase SHA256 from publication_snapshot");
                }
                Permission::RepositoryPublish
            }
            "workspace_create" => {
                let a: Create = parse(call)?;
                if let Some(n) = a.name {
                    bounded(&n, 120, "name")?;
                }
                Permission::Provision
            }
            "buildr_limits" | "workspace_status" | "preview" | "serve_logs" => {
                let _: Empty = parse(call)?;
                Permission::Read
            }
            "workspace_wake" | "workspace_hibernate" => {
                let _: Empty = parse(call)?;
                Permission::Provision
            }
            "workspace_clone" => {
                let _: Empty = parse(call)?;
                Permission::Write
            }
            "read" => {
                let a: Read = parse(call)?;
                path(&a.path, true)?;
                if a.offset == 0 || a.offset > 10_000_000 || a.limit == 0 || a.limit > 1000 {
                    bail!("read offset/limit out of range");
                }
                Permission::Read
            }
            "glob" => {
                let a: Glob = parse(call)?;
                path(&a.pattern, false)?;
                if a.limit == 0 || a.limit > 1000 {
                    bail!("glob limit out of range");
                }
                Permission::Read
            }
            "grep" => {
                let a: Grep = parse(call)?;
                path(&a.path, true)?;
                bounded(&a.pattern, 1000, "pattern")?;
                if a.pattern.is_empty() || !a.literal || a.limit == 0 || a.limit > 200 {
                    bail!("grep requires a nonempty literal pattern and limit 1..200");
                }
                Permission::Read
            }
            "write" => {
                let a: Write = parse(call)?;
                path(&a.path, false)?;
                hash(&a.expected_sha256, true)?;
                bounded(&a.content, MAX_CONTENT, "content")?;
                Permission::Write
            }
            "edit" => {
                let a: Edit = parse(call)?;
                path(&a.path, false)?;
                hash(&a.expected_sha256, false)?;
                bounded(&a.old, MAX_CONTENT, "old")?;
                bounded(&a.new, MAX_CONTENT, "new")?;
                if a.old.is_empty() {
                    bail!("old must not be empty");
                }
                Permission::Write
            }
            "bash" => {
                let a: Command = parse(call)?;
                command(&a.cmd)?;
                Permission::Shell
            }
            "build" | "test" => {
                let a: BuildCommand = parse(call)?;
                command(&a.cmd)?;
                if a.timeout_secs
                    .is_some_and(|seconds| seconds == 0 || seconds > 86400)
                {
                    bail!("timeout_secs must be 1..86400 and within the Buildr plan limit");
                }
                Permission::Shell
            }
            "git" => {
                let a: Git = parse(call)?;
                if let Some(m) = &a.message {
                    bounded(m, 4000, "message")?;
                }
                if let Some(branch) = &a.branch {
                    bounded(branch, 255, "branch")?;
                    if branch.starts_with('-') || branch.chars().any(char::is_whitespace) {
                        bail!("unsafe git branch");
                    }
                }
                match a.op.as_str() {
                    "status" | "diff" => {
                        if a.message.is_some() || a.branch.is_some() {
                            bail!("read-only git operation does not accept message/branch");
                        }
                        Permission::Read
                    }
                    "commit" => {
                        if a.message.as_ref().is_none_or(|s| s.trim().is_empty()) {
                            bail!("commit requires message");
                        }
                        Permission::Shell
                    }
                    "pull" => Permission::Shell,
                    "push" => Permission::Publish,
                    _ => bail!("unknown git operation"),
                }
            }
            "serve" => {
                let a: Serve = parse(call)?;
                command(&a.cmd)?;
                if a.port == 0 || a.ready_timeout_secs == 0 || a.ready_timeout_secs > 90 {
                    bail!("serve port/timeout out of range");
                }
                Permission::Shell
            }
            "serve_stop" => {
                let _: Empty = parse(call)?;
                Permission::Write
            }
            "fetch" => {
                let a: AppPath = parse(call)?;
                app_path(&a.path)?;
                Permission::Write
            }
            "expose" => {
                let _: Expose = parse(call)?;
                Permission::PublicPreview
            }
            "render" => {
                let a: Render = parse(call)?;
                app_path(&a.path)?;
                look(&a.preset, &a.selectors, &a.expect, &a.wait)?;
                if a.wait.as_ref().is_some_and(|w| w.get("ms").is_some()) {
                    bail!("render wait supports only load, idle, or selector");
                }
                Permission::Write
            }
            "browser" => {
                let a: Browser = parse(call)?;
                look(&a.preset, &a.selectors, &a.expect, &a.wait)?;
                if let Some(p) = &a.path {
                    app_path(p)?;
                }
                if a.keep_alive_secs.is_some_and(|s| s == 0 || s > 600) {
                    bail!("browser keep_alive_secs must be 1..600");
                }
                match a.op.as_str() {
                    "open" => {
                        if a.session_id.is_some() || a.actions.is_some() {
                            bail!("browser open does not accept session_id/actions");
                        }
                        Permission::Write
                    }
                    "act" => {
                        if a.session_id.is_none()
                            || a.path.is_some()
                            || a.keep_alive_secs.is_some()
                            || a.wait.is_some()
                        {
                            bail!(
                                "browser act requires session_id, no path/keep_alive_secs/top-level wait; use a wait action"
                            );
                        }
                        let actions = a.actions.as_deref().unwrap_or(&[]);
                        if actions.len() > 25 {
                            bail!("at most 25 browser actions");
                        }
                        for action in actions {
                            match action {
                                Action::Navigate(p) => app_path(p)?,
                                Action::Wait(w) => validate_wait(w)?,
                                Action::Click(s)
                                | Action::Press(s)
                                | Action::Hover(s)
                                | Action::Scroll(s) => bounded(s, 1000, "action")?,
                                Action::Type(t) => {
                                    bounded(&t.selector, 1000, "selector")?;
                                    bounded(&t.text, 4000, "text")?;
                                }
                                Action::Select(s) => {
                                    bounded(&s.selector, 1000, "selector")?;
                                    bounded(&s.value, 4000, "value")?;
                                }
                                Action::Back(_) => {}
                            }
                        }
                        Permission::Publish
                    }
                    "list" | "close" => {
                        if a.op == "close" && a.session_id.is_none() {
                            bail!("browser close requires session_id");
                        }
                        if a.actions.is_some()
                            || a.path.is_some()
                            || a.preset.is_some()
                            || a.selectors.is_some()
                            || a.expect.is_some()
                            || a.wait.is_some()
                            || a.full_page.is_some()
                            || a.keep_alive_secs.is_some()
                            || (a.op == "list" && a.session_id.is_some())
                        {
                            bail!("browser list/close only accepts op and close session_id");
                        }
                        if a.op == "list" {
                            Permission::Read
                        } else {
                            Permission::Write
                        }
                    }
                    _ => bail!("unknown browser operation"),
                }
            }
            _ => bail!("unknown tool {}", call.name),
        })
    }

    pub async fn execute(
        &self,
        call: &ToolCall,
        context: &ToolContext,
        cancel: &CancellationToken,
        sink: &dyn RemoteEvents,
    ) -> Result<ToolResult> {
        let permission = Self::permission(call)?;
        if call.name == "publish_repository" {
            return self.publish_repository(call, context, cancel, sink).await;
        }
        let checkpoint = sink.checkpoint_state().await?;
        if let Some(saved) = checkpoint
            .as_ref()
            .filter(|s| s["tool_call_id"].as_str() == Some(&call.id))
        {
            if saved["phase"] == "completed" {
                return serde_json::from_value(saved["result"].clone())
                    .context("invalid completed tool checkpoint");
            }
            if saved["phase"] == "created" {
                let id: Uuid = serde_json::from_value(saved["workspace_id"].clone())?;
                sink.bind_workspace(id).await?;
                return self
                    .finish(
                        call,
                        Some(id),
                        ToolResult::success(saved["workspace"].clone()),
                        sink,
                    )
                    .await;
            }
            if saved["phase"] == "polling" && matches!(call.name.as_str(), "build" | "test") {
                let id = context
                    .workspace_id
                    .context("workspace binding missing on detached recovery")?;
                if saved["workspace_id"] != json!(id) || saved["kind"] != call.name {
                    bail!("detached checkpoint binding mismatch");
                }
                let job: Uuid = serde_json::from_value(saved["job_id"].clone())?;
                return self.poll(call, id, job, cancel, sink).await;
            }
            return Err(IndeterminateError(format!(
                "{} was dispatching when execution stopped",
                call.name
            ))
            .into());
        }
        if cancel.is_cancelled() {
            return Ok(cancelled(None));
        }
        if call.name == "github_installations" {
            let installations = self.client.request("GET", "/api/v1/github/installations", None).await?;
            return self.finish(call, context.workspace_id, ToolResult::success(installations), sink).await;
        }
        if call.name == "buildr_limits" {
            let limits = self.client.execution_limits().await?;
            return self
                .finish(
                    call,
                    context.workspace_id,
                    ToolResult::success(limits),
                    sink,
                )
                .await;
        }
        if matches!(call.name.as_str(), "build" | "test") {
            let limits = self.client.execution_limits().await?;
            if call.arguments["timeout_secs"]
                .as_u64()
                .is_some_and(|seconds| {
                    seconds
                        > limits["entitlement"]["build_timeout_secs"]
                            .as_u64()
                            .unwrap_or(0)
                })
            {
                bail!("requested timeout_secs exceeds the authenticated Buildr plan limit");
            }
        }
        if call.name == "workspace_create" {
            if context.workspace_id.is_some() {
                bail!("session already has a workspace");
            }
            if context.repo.is_empty() && context.branch.is_some() {
                bail!("empty projects do not have a git branch");
            }
            if !context.repo.is_empty() && context.branch.is_none() {
                bail!("repository projects require a dedicated session branch");
            }
            self.dispatching(call, None, cancel, sink).await?;
            let a: Create = parse(call)?;
            let mut request = json!({"name":a.name});
            if !context.repo.is_empty() {
                request["repo_full_name"] = context.repo.clone().into();
            }
            // Buildr's branch field is clone-time intent for an existing remote
            // branch. A new dedicated session branch is created after cloning.
            let ws = self
                .client
                .request("POST", "/api/v1/workspaces", Some(&request))
                .await?;
            let id: Uuid = serde_json::from_value(ws["id"].clone())
                .map_err(|_| IndeterminateError("workspace created but id was invalid".into()))?;
            sink.checkpoint(
                json!({"tool_call_id":call.id,"phase":"created","workspace_id":id,"workspace":ws}),
            )
            .await
            .map_err(|e| {
                IndeterminateError(format!("workspace {id} created but checkpoint failed: {e}"))
            })?;
            sink.bind_workspace(id).await?;
            return self
                .finish(call, Some(id), ToolResult::success(ws), sink)
                .await;
        }
        let id = context
            .workspace_id
            .context("no workspace bound; workspace_create requires provisioning approval")?;
        let base = format!("/api/v1/workspaces/{id}");
        // Workspace IDs and repository selectors never come from model arguments.
        let mutating = permission != Permission::Read;
        if mutating {
            self.dispatching(call, Some(id), cancel, sink).await?;
        }
        let value = match call.name.as_str() {
            "workspace_status" => {
                let deadline = tokio::time::Instant::now() + Duration::from_secs(600);
                loop {
                    let workspace = tokio::select! {
                        _ = cancel.cancelled() => return self.finish(call, Some(id),
                            ToolResult::error("Stopped observing workspace readiness; provisioning may still continue."), sink).await,
                        result = self.client.request("GET", &base, None) => result?,
                    };
                    if workspace["id"] != json!(id) {
                        bail!("workspace status binding mismatch");
                    }
                    let status = workspace["status"]
                        .as_str()
                        .context("workspace status missing")?;
                    if !matches!(status, "queued" | "provisioning") {
                        break workspace;
                    }
                    if tokio::time::Instant::now() >= deadline {
                        bail!(
                            "workspace {id} is still provisioning; inspect readiness again without creating another workspace"
                        );
                    }
                    tokio::select! {
                        _ = cancel.cancelled() => return self.finish(call, Some(id),
                            ToolResult::error("Stopped observing workspace readiness; provisioning may still continue."), sink).await,
                        _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                    }
                }
            }
            "workspace_wake" => {
                self.client
                    .request("POST", &format!("{base}/wake"), None)
                    .await?
            }
            "workspace_hibernate" => {
                self.client
                    .request("POST", &format!("{base}/hibernate"), None)
                    .await?
            }
            "workspace_clone" => {
                if context.repo.is_empty() {
                    let dir = self.repo_dir(id, context).await?;
                    return self.finish(call, Some(id), ToolResult::success(json!({
                        "empty_project":true,"dir":dir,
                        "message":"Empty project is ready; no repository was cloned or invented."
                    })), sink).await;
                }
                let workspace = self.client.owned_workspace(id).await?;
                BuildrClient::check_reservation_intent(&workspace, &context.repo)?;
                let repos = self
                    .client
                    .request("GET", &format!("{base}/repos"), None)
                    .await?;
                let entries = repos.as_array().context("invalid Buildr repos response")?;
                if entries.iter().any(|r| {
                    r["repo_full_name"]
                        .as_str()
                        .is_some_and(|r| r.eq_ignore_ascii_case(&context.repo))
                }) {
                    let dir = self.repo_dir(id, context).await?;
                    return self.finish(call, Some(id), ToolResult::success(json!({"already_cloned":true,"repo":context.repo,"dir":dir,"message":"Repository origin and session branch verified; preserved the existing checkout and all uncommitted changes."})), sink).await;
                }
                if !entries.is_empty() {
                    bail!("session requires a dedicated workspace without other repositories");
                }
                if context.branch.is_none() {
                    bail!("repository projects require a dedicated session branch");
                }
                // Upstream silently replaces the old checkout when dir matches an
                // existing repo, even with replace=false. Use a fresh directory as
                // well as the records check, so a concurrent clone cannot select it.
                let dir = format!("starkbot-{}", Uuid::new_v4().simple());
                self.dispatching(call, Some(id), cancel, sink).await?;
                let cloned = self
                    .client
                    .request(
                        "POST",
                        &format!("{base}/clone"),
                        Some(&json!({"repo_full_name":context.repo,"dir":dir,"replace":false})),
                    )
                    .await?;
                if cloned["exit_code"] != 0 {
                    return self
                        .finish(
                            call,
                            Some(id),
                            ToolResult {
                                content: bounded_value(cloned),
                                is_error: true,
                                remote_job_id: None,
                                disposition: None,
                            },
                            sink,
                        )
                        .await;
                }
                // A fresh clone and its branch initialization are one journaled
                // effect. Any interruption remains fenced; never reclone on retry.
                let prepared = async {
                    self.dispatching(call, Some(id), cancel, sink).await?;
                    self.client
                        .inspect_project(id, &dir, &context.repo, context.branch.as_deref(), true)
                        .await?;
                    self.repo_dir(id, context).await?;
                    Ok::<(), anyhow::Error>(())
                }
                .await;
                prepared.map_err(|error| IndeterminateError(format!(
                    "workspace {id} cloned into {dir}, but branch preparation was not durably completed: {error}; inspect this checkout, do not clone again"
                )))?;
                cloned
            }
            "read" | "glob" | "grep" | "write" | "edit" | "publication_snapshot" => {
                let dir = self.repo_dir(id, context).await?;
                let cmd = helper_command(&dir, &call.name, &call.arguments)?;
                if mutating {
                    self.dispatching(call, Some(id), cancel, sink).await?;
                }
                let response = self
                    .client
                    .request(
                        "POST",
                        &format!("{base}/exec"),
                        Some(&json!({"cmd":cmd,"repo":dir})),
                    )
                    .await?;
                let output = response["output"].as_str().ok_or_else(|| {
                    IndeterminateError("Buildr exec response omitted output".into())
                })?;
                if response["exit_code"].as_i64().is_none() {
                    return Err(IndeterminateError(
                        "Buildr exec response omitted exit_code".into(),
                    )
                    .into());
                }
                let result = match parse_helper_output(output) {
                    Ok(value) => value,
                    Err(_) if response["exit_code"] != 0 => return self.finish(call, Some(id), ToolResult::error(format!("remote Python helper failed; system /usr/bin/python3 is required: {}", output.chars().take(1000).collect::<String>())), sink).await,
                    Err(_) => return Err(IndeterminateError("workspace helper output was invalid after execution".into()).into()),
                };
                let success = result["ok"] == true && response["exit_code"] == 0;
                let result = ToolResult {
                    content: if success {
                        result["data"].clone()
                    } else {
                        result
                    },
                    is_error: !success,
                    remote_job_id: None,
                    disposition: None,
                };
                return self.finish(call, Some(id), result, sink).await;
            }
            "bash" => {
                let a: Command = parse(call)?;
                let dir = self.repo_dir(id, context).await?;
                self.dispatching(call, Some(id), cancel, sink).await?;
                self.client
                    .request(
                        "POST",
                        &format!("{base}/exec"),
                        Some(&json!({"cmd":a.cmd,"repo":dir})),
                    )
                    .await?
            }
            "build" | "test" => {
                let a: BuildCommand = parse(call)?;
                let dir = self.repo_dir(id, context).await?;
                self.dispatching(call, Some(id), cancel, sink).await?;
                let mut request = json!({"cmd":a.cmd,"repo":dir,"wait_secs":0});
                if let Some(seconds) = a.timeout_secs {
                    request["timeout_secs"] = seconds.into();
                }
                let run = self
                    .client
                    .request("POST", &format!("{base}/{}", call.name), Some(&request))
                    .await?;
                let job: Uuid = serde_json::from_value(run["id"].clone()).map_err(|_| {
                    IndeterminateError("detached command launched but id was invalid".into())
                })?;
                sink.checkpoint(json!({"tool_call_id":call.id,"workspace_id":id,"job_id":job,"kind":call.name,"deadline_at":run["deadline_at"],"phase":"polling"})).await.map_err(|e| IndeterminateError(format!("job {job} launched but checkpoint failed: {e}")))?;
                sink.emit(
                    "remote_job",
                    json!({"workspace_id":id,"job_id":job,"kind":call.name}),
                )
                .await?;
                return self.poll(call, id, job, cancel, sink).await;
            }
            "git" => {
                let a: Git = parse(call)?;
                let dir = self.repo_dir(id, context).await?;
                if context.repo.is_empty() {
                    return self
                        .finish(
                            call,
                            Some(id),
                            ToolResult::error(
                                "This empty project has no git repository; use file tools instead.",
                            ),
                            sink,
                        )
                        .await;
                }
                if matches!(a.op.as_str(), "status" | "diff") {
                    let cmd = safe_git_read(&a.op);
                    self.client
                        .request(
                            "POST",
                            &format!("{base}/exec"),
                            Some(&json!({"cmd":cmd,"repo":dir})),
                        )
                        .await?
                } else {
                    if a.branch
                        .as_deref()
                        .is_some_and(|branch| Some(branch) != context.branch.as_deref())
                    {
                        bail!("git operation must use the dedicated session branch");
                    }
                    self.dispatching(call, Some(id), cancel, sink).await?;
                    self.client.request("POST", &format!("{base}/git"), Some(&json!({"op":a.op,"message":a.message,"branch":context.branch,"repo":dir}))).await?
                }
            }
            "serve" => {
                let a: Serve = parse(call)?;
                let dir = self.repo_dir(id, context).await?;
                self.dispatching(call, Some(id), cancel, sink).await?;
                self.client.request("POST", &format!("{base}/serve"), Some(&json!({"cmd":a.cmd,"port":a.port,"ready_timeout_secs":a.ready_timeout_secs,"repo":dir}))).await?
            }
            "serve_stop" => {
                self.client
                    .request("POST", &format!("{base}/serve/stop"), None)
                    .await?
            }
            "serve_logs" => {
                self.client
                    .request("GET", &format!("{base}/serve/logs"), None)
                    .await?
            }
            "preview" => {
                self.client
                    .request("GET", &format!("{base}/preview"), None)
                    .await?
            }
            "fetch" => {
                let a: AppPath = parse(call)?;
                let query: String = reqwest::Url::parse("https://unused.invalid/")?
                    .query_pairs_mut()
                    .append_pair("path", &a.path)
                    .finish()
                    .query()
                    .unwrap_or("")
                    .to_owned();
                self.client
                    .request_with_effect("GET", &format!("{base}/fetch?{query}"), None, true)
                    .await?
            }
            "expose" => {
                self.client
                    .request("PUT", &format!("{base}/expose"), Some(&call.arguments))
                    .await?
            }
            "render" => {
                self.client
                    .request("POST", &format!("{base}/render"), Some(&call.arguments))
                    .await?
            }
            "browser" => {
                let a: Browser = parse(call)?;
                let mut body = call.arguments.clone();
                let obj = body.as_object_mut().context("browser object required")?;
                obj.remove("op");
                obj.remove("session_id");
                match a.op.as_str() {
                    "open" => {
                        self.client
                            .request("POST", &format!("{base}/browser"), Some(&body))
                            .await?
                    }
                    "list" => {
                        self.client
                            .request("GET", &format!("{base}/browser"), None)
                            .await?
                    }
                    "act" => {
                        self.client
                            .request(
                                "POST",
                                &format!(
                                    "{base}/browser/{}/act",
                                    a.session_id.context("session_id missing")?
                                ),
                                Some(&body),
                            )
                            .await?
                    }
                    "close" => {
                        self.client
                            .request(
                                "DELETE",
                                &format!(
                                    "{base}/browser/{}",
                                    a.session_id.context("session_id missing")?
                                ),
                                None,
                            )
                            .await?
                    }
                    _ => unreachable!(),
                }
            }
            _ => bail!("unknown tool"),
        };
        let is_error = value["exit_code"].as_i64().is_some_and(|c| c != 0)
            || value["ok"] == false
            || value["ready"] == false
            || value["status"] == "failed";
        self.finish(
            call,
            Some(id),
            ToolResult {
                content: bounded_value(value),
                is_error,
                remote_job_id: None,
                disposition: None,
            },
            sink,
        )
        .await
    }

    async fn repo_dir(&self, id: Uuid, context: &ToolContext) -> Result<String> {
        let (_, dir) = self
            .client
            .workspace_binding(id, &context.repo, context.branch.as_deref())
            .await?;
        Ok(dir)
    }
    async fn dispatching(
        &self,
        call: &ToolCall,
        id: Option<Uuid>,
        cancel: &CancellationToken,
        sink: &dyn RemoteEvents,
    ) -> Result<()> {
        if cancel.is_cancelled() {
            bail!("cancelled before remote dispatch; no remote operation started");
        }
        sink.checkpoint(json!({"tool_call_id":call.id,"workspace_id":id,"kind":call.name,"phase":"dispatching"})).await?;
        if cancel.is_cancelled() {
            bail!("cancelled before remote dispatch; no remote operation started");
        }
        Ok(())
    }
    async fn finish(
        &self,
        call: &ToolCall,
        id: Option<Uuid>,
        result: ToolResult,
        sink: &dyn RemoteEvents,
    ) -> Result<ToolResult> {
        sink.checkpoint(
            json!({"tool_call_id":call.id,"workspace_id":id,"phase":"completed","result":result}),
        )
        .await
        .map_err(|e| {
            IndeterminateError(format!(
                "{} completed but durable result checkpoint failed: {e}",
                call.name
            ))
        })?;
        Ok(result)
    }
    async fn poll(
        &self,
        call: &ToolCall,
        id: Uuid,
        job: Uuid,
        cancel: &CancellationToken,
        sink: &dyn RemoteEvents,
    ) -> Result<ToolResult> {
        let mut deadline = tokio::time::Instant::now() + Duration::from_secs(86400 + 120);
        loop {
            if tokio::time::Instant::now() >= deadline {
                return Err(IndeterminateError(format!("job {job} is still pending after the observation deadline; resume its stored job checkpoint, do not relaunch")).into());
            }
            if cancel.is_cancelled() {
                return Ok(cancelled(Some(job)));
            }
            let route = format!("/api/v1/workspaces/{id}/runs/{job}");
            let request = self.client.request("GET", &route, None);
            let run = tokio::select! { _ = cancel.cancelled() => return Ok(cancelled(Some(job))), run = request => run.map_err(|e| IndeterminateError(format!("job {job} observation failed; resume its stored checkpoint: {e}")))? };
            if run["id"] != json!(job) || run["workspace_id"] != json!(id) {
                return Err(IndeterminateError("Buildr run binding mismatch".into()).into());
            }
            let status = run["status"]
                .as_str()
                .ok_or_else(|| IndeterminateError("Buildr run status missing".into()))?;
            if run["tracking_state"] == "stopped" {
                let result = ToolResult {
                    content: json!({"error":"Buildr cannot safely continue tracking this job. No remote exit is proved; reconcile before further tools.","remote_exit_observed":false,"remote_cancelled":false,"run":bounded_value(run)}),
                    is_error: true,
                    remote_job_id: Some(job.to_string()),
                    disposition: Some("remote_job_still_running".into()),
                };
                return self.finish(call, Some(id), result, sink).await;
            }
            match status {
                "succeeded" | "failed" | "cancelled" => {
                    if crate::confirmed_not_started(&run) {
                        let result = ToolResult {
                            is_error: true,
                            content: bounded_value(run),
                            remote_job_id: Some(job.to_string()),
                            disposition: Some("remote_not_started".into()),
                        };
                        return self.finish(call, Some(id), result, sink).await;
                    }
                    if crate::observed_exit_code(&run).is_none() {
                        let result = ToolResult {
                            content: json!({"error":"Buildr stopped observing this job without an observed process exit. The remote process may still be running; reconcile it externally before any further tools.","remote_exit_observed":false,"remote_cancelled":false,"run":bounded_value(run)}),
                            is_error: true,
                            remote_job_id: Some(job.to_string()),
                            disposition: Some("remote_job_still_running".into()),
                        };
                        return self.finish(call, Some(id), result, sink).await;
                    }
                    let result = ToolResult {
                        is_error: status != "succeeded" || run["exit_code"].as_i64() != Some(0),
                        content: bounded_value(run),
                        remote_job_id: Some(job.to_string()),
                        disposition: Some("remote_finished".into()),
                    };
                    return self.finish(call, Some(id), result, sink).await;
                }
                "queued" | "running" => {
                    let remote_deadline = run["deadline_at"]
                        .as_str()
                        .and_then(|value| chrono::DateTime::parse_from_rfc3339(value).ok())
                        .ok_or_else(|| {
                            IndeterminateError(format!(
                                "job {job} omitted its durable deadline; do not relaunch"
                            ))
                        })?;
                    let remaining = remote_deadline
                        .signed_duration_since(chrono::Utc::now())
                        .num_seconds()
                        .max(0) as u64;
                    deadline = deadline.min(
                        tokio::time::Instant::now()
                            + Duration::from_secs(remaining.min(86400) + 120),
                    );
                }
                _ => {
                    return Err(
                        IndeterminateError(format!("unknown Buildr run status: {status}")).into(),
                    );
                }
            }
            tokio::select! { _ = cancel.cancelled() => return Ok(cancelled(Some(job))), _ = tokio::time::sleep(Duration::from_secs(2)) => {} }
        }
    }
}

/// Buildr exec combines terminal streams; require exactly one framed result.
pub(crate) fn parse_helper_output(output: &str) -> Result<Value> {
    let mut results = output.lines()
        .filter_map(|line| line.strip_prefix("__STARKBOT_HELPER_RESULT__"));
    let result = results.next().context("workspace helper result frame missing")?;
    if results.next().is_some() {
        bail!("workspace helper returned multiple result frames");
    }
    serde_json::from_str(result).context("invalid workspace helper result frame")
}

pub(crate) fn helper_command(dir: &str, operation: &str, args: &Value) -> Result<String> {
    path(dir, false)?;
    if dir.contains('/') {
        bail!("repository dir must be one segment");
    }
    let data = STANDARD.encode(serde_json::to_vec(
        &json!({"root":format!("/workspace/{dir}"),"op":operation,"args":args}),
    )?);
    Ok(python_command(HELPER, &data))
}
pub(crate) fn python_command(script: &str, encoded_data: &str) -> String {
    let script = STANDARD.encode(script);
    // Isolate before the loader's first import: repo base64.py/sitecustomize.py
    // and PYTHONPATH must never run under a read-only file permission. Absolute
    // system executables and a clean environment avoid repo-influenced PATH.
    format!(
        "/usr/bin/env -i PATH=/usr/bin:/bin /usr/bin/python3 -I -S -c 'import base64;exec(base64.b64decode(\"{script}\"))' '{encoded_data}'"
    )
}
fn cancelled(job: Option<Uuid>) -> ToolResult {
    ToolResult {
        content: json!({"cancelled":true,"remote_cancelled":false,"message":if job.is_some() { "Stopped observing; remote job may still be running. Buildr exposes no cancellation endpoint." } else { "Cancelled before dispatch; no remote operation started." }}),
        is_error: true,
        remote_job_id: job.map(|j| j.to_string()),
        disposition: Some(
            if job.is_some() {
                "cancelled_remote_running"
            } else {
                "cancelled_before_dispatch"
            }
            .into(),
        ),
    }
}
fn bounded_value(mut value: Value) -> Value {
    fn trim(value: &mut Value) {
        match value {
            Value::String(s) if s.len() > 32000 => {
                let mut end = 32000;
                while !s.is_char_boundary(end) {
                    end -= 1;
                }
                s.truncate(end);
                s.push_str("\n[output truncated at 32000 bytes]");
            }
            Value::Array(a) => {
                a.truncate(1000);
                for v in a {
                    trim(v);
                }
            }
            Value::Object(o) => {
                for v in o.values_mut() {
                    trim(v);
                }
            }
            _ => {}
        }
    }
    trim(&mut value);
    if serde_json::to_vec(&value).is_ok_and(|b| b.len() > 128 * 1024) {
        json!({"error":"result exceeded 128 KiB bound; narrow the request","truncated":true})
    } else {
        value
    }
}

impl ToolExecutor {
    pub fn definitions() -> Vec<ToolDefinition> {
        fn definition(
            name: &str,
            description: &str,
            properties: Value,
            required: &[&str],
        ) -> ToolDefinition {
            ToolDefinition {
                name: name.into(),
                description: description.into(),
                parameters: json!({"type":"object","properties":properties,"required":required,"additionalProperties":false}),
            }
        }
        let string = json!({"type":"string"});
        let hash = json!({"type":"string","description":"Full lowercase SHA256 returned by read; 'missing' only when creating a new file."});
        let path = json!({"type":"string","description":"Checkout-relative path; no absolute paths, parent traversal, symlinks, or .git."});
        vec![
            definition("github_installations",
                "Discover connected GitHub installation destinations and grants. Read-only; no workspace required. Choose the user's exact installation; repository_creation:write must be granted and accepted, not assumed.",
                json!({}), &[]),
            definition("publication_snapshot",
                "Inspect an empty project's exact candidate publication manifest (filenames, modes, SHA256 and snapshot digest) using Git ignore rules, without initializing Git. Review .gitignore first. Refresh after any source change; never fabricate the returned digest.",
                json!({}), &[]),
            definition("publish_repository",
                "Publish the approved empty project in place to a NEW GitHub repository. Always requires exact-action approval covering shell + write + publication; provisioning is not consent. Uses this session's workspace/app and owned starkbot/<session-id> branch. Default private; public must be explicitly requested. Prepares one durable commit, uses stable idempotency, verifies upstream SHA, then updates only this session. For partial/blocked outcomes fix the reported dependency and repeat EXACT arguments to resume. Only authoritative status=failed, phase=preflight, repository_id=null permits a newly approved destination while preserving expected_snapshot and commit_message. Unknown creation never qualifies. Never clone/init/push manually.",
                json!({"installation_id":{"type":"integer","minimum":1},"name":string,
                    "visibility":{"type":"string","enum":["private","public"],"default":"private"},
                    "description":string,"commit_message":string,
                    "expected_snapshot":{"type":"string","description":"Exact snapshot SHA256 from publication_snapshot, bound into approval."}}),
                &["installation_id","name","commit_message","expected_snapshot"]),
            definition(
                "buildr_limits",
                "Read authenticated Buildr execution limits and protocol/resource-selection capabilities before provisioning or long builds. Does not provision or wake a workspace; no billing identifiers are exposed.",
                json!({}),
                &[],
            ),
            definition(
                "workspace_create",
                "Provision a dedicated remote Buildr workspace for this session's bound project. Empty projects get a real empty directory, not a fake repository. Costs compute; binds it durably. Poll workspace_status until ready, then workspace_clone.",
                json!({"name":string}),
                &[],
            ),
            definition(
                "workspace_status",
                "Get the bound workspace lifecycle/status. Queued/provisioning workspaces are polled up to ten minutes without more model turns; cancellation only stops observation. Never provisions or wakes.",
                json!({}),
                &[],
            ),
            definition(
                "workspace_wake",
                "Wake the bound workspace. Requires provisioning permission and may incur compute cost.",
                json!({}),
                &[],
            ),
            definition(
                "workspace_hibernate",
                "Hibernate the bound workspace, stopping running apps and revoking public exposure.",
                json!({}),
                &[],
            ),
            definition(
                "workspace_clone",
                "Prepare the bound project: clone a real repository into a fresh directory and create its dedicated session branch, or verify the empty project's real directory without cloning. Existing checkouts must match the actual origin and session branch; never replaces or resets them.",
                json!({}),
                &[],
            ),
            definition(
                "read",
                "Read UTF-8 remote file lines with full-content SHA256 for guarded edits; path '.' lists root. Files over 8 MiB are refused. Output is bounded.",
                json!({"path":path,"offset":{"type":"integer","minimum":1},"limit":{"type":"integer","minimum":1,"maximum":1000}}),
                &["path"],
            ),
            definition(
                "glob",
                "Find remote checkout files using a glob. Does not follow symlinks; skips .git/node_modules/target/.next. Scan capped at 20000 files.",
                json!({"pattern":string,"limit":{"type":"integer","minimum":1,"maximum":1000}}),
                &[],
            ),
            definition(
                "grep",
                "Search literal text remotely; returns bounded matching lines, never downloads a repository. UTF-8 files only; excludes generated directories. Scan capped at 32 MiB/20000 files.",
                json!({"pattern":string,"path":path,"literal":{"type":"boolean","enum":[true]},"limit":{"type":"integer","minimum":1,"maximum":200}}),
                &["pattern"],
            ),
            definition(
                "write",
                "Atomically create or replace a UTF-8 file. Existing file requires expected_sha256 from read; absent hash means only create if missing. Parents must already exist. Cooperating edits lock and compare content hash.",
                json!({"path":path,"content":string,"expected_sha256":hash}),
                &["path", "content"],
            ),
            definition(
                "edit",
                "Guarded atomic unique literal replacement in a remote file. Requires full-content SHA256 from read; stale hash or zero/multiple old matches is an error.",
                json!({"path":path,"expected_sha256":hash,"old":string,"new":string}),
                &["path", "expected_sha256", "old", "new"],
            ),
            definition(
                "bash",
                "Run arbitrary shell only on the remote bound checkout. Requires Shell approval, which grants remote filesystem/network authority (not sandboxed). For long commands use build or test.",
                json!({"cmd":string}),
                &["cmd"],
            ),
            definition(
                "build",
                "Run a remote build with durable deadline and restart-resilient tracking. Read buildr_limits first; optional timeout_secs must fit the account plan. Shell permission required. Cancellation stops observing, not the remote job.",
                json!({"cmd":string,"timeout_secs":{"type":"integer","minimum":1,"maximum":86400}}),
                &["cmd"],
            ),
            definition(
                "test",
                "Run remote tests with a durable deadline and observed exit. Read buildr_limits first; optional timeout_secs must fit the account plan. Shell permission required. Cancellation does not kill the remote job.",
                json!({"cmd":string,"timeout_secs":{"type":"integer","minimum":1,"maximum":86400}}),
                &["cmd"],
            ),
            definition(
                "git",
                "Typed remote git operation on the session repository. status/diff are read; commit/pull require Shell (hooks can execute); push requires Publish.",
                json!({"op":{"type":"string","enum":["status","diff","commit","pull","push"]},"message":string,"branch":string}),
                &["op"],
            ),
            definition(
                "serve",
                "Start a remote app server with a private owner preview. Arbitrary cmd requires Shell. Never makes a public exposure; bind the app to 0.0.0.0.",
                json!({"cmd":string,"port":{"type":"integer","minimum":1,"maximum":65535},"ready_timeout_secs":{"type":"integer","minimum":1,"maximum":90}}),
                &["cmd"],
            ),
            definition(
                "serve_stop",
                "Stop the bound remote app server.",
                json!({}),
                &[],
            ),
            definition(
                "serve_logs",
                "Read bounded remote app-server logs.",
                json!({}),
                &[],
            ),
            definition(
                "preview",
                "Mint an expiring authenticated owner preview link. This is not public exposure.",
                json!({}),
                &[],
            ),
            definition(
                "fetch",
                "Fetch a path only from the bound workspace app, never a host or external URL. Requires Write: an arbitrary app GET may mutate. Does not prove a SPA rendered.",
                json!({"path":{"type":"string","description":"Absolute same-app path such as / or /api/health; not a URL."}}),
                &[],
            ),
            definition(
                "expose",
                "Open the app to anyone with the address or revoke exposure. PublicPreview approval required, including revocation. Prefer authenticated preview.",
                json!({"public":{"type":"boolean"}}),
                &["public"],
            ),
            definition(
                "render",
                "Inspect the actual served app in a remote browser. Workspace app path only. Requires Write/browser time; optional expect costs owner inference credits. Screenshots can contain page secrets.",
                json!({"path":string,"preset":{"type":"string","enum":["phone","desktop"]},"selectors":{"type":"array","items":{"type":"string"},"maxItems":20},"full_page":{"type":"boolean"},"expect":string,"wait":{"oneOf":[{"type":"string","enum":["load","idle"]},{"type":"object","properties":{"selector":{"type":"string"}},"required":["selector"],"additionalProperties":false}]}}),
                &[],
            ),
            definition(
                "browser",
                "Stateful remote browser on the workspace app only. open consumes browser time (Write), list is Read, close is Write; act requires Publish because UI actions may submit/publish data. No JavaScript eval or external URL navigation. Keep session_id to act/close; expired sessions fail truthfully. Optional expect costs inference credits.",
                json!({
                    "op":{"type":"string","enum":["open","act","list","close"]},"session_id":{"type":"string","format":"uuid"},"path":string,
                    "keep_alive_secs":{"type":"integer","minimum":1,"maximum":600},"preset":{"type":"string","enum":["phone","desktop"]},
                    "selectors":{"type":"array","items":{"type":"string"},"maxItems":20},"full_page":{"type":"boolean"},"expect":string,
                    "wait":{"oneOf":[{"type":"string","enum":["load","idle"]},{"type":"object","properties":{"selector":{"type":"string"}},"required":["selector"],"additionalProperties":false}]},
                    "actions":{"type":"array","maxItems":25,"items":{"oneOf":[
                        {"type":"object","properties":{"click":{"type":"string"}},"required":["click"],"additionalProperties":false},
                        {"type":"object","properties":{"type":{"type":"object","properties":{"selector":{"type":"string"},"text":{"type":"string"},"append":{"type":"boolean"}},"required":["selector","text"],"additionalProperties":false}},"required":["type"],"additionalProperties":false},
                        {"type":"object","properties":{"press":{"type":"string"}},"required":["press"],"additionalProperties":false},
                        {"type":"object","properties":{"hover":{"type":"string"}},"required":["hover"],"additionalProperties":false},
                        {"type":"object","properties":{"scroll":{"type":"string"}},"required":["scroll"],"additionalProperties":false},
                        {"type":"object","properties":{"select":{"type":"object","properties":{"selector":{"type":"string"},"value":{"type":"string"}},"required":["selector","value"],"additionalProperties":false}},"required":["select"],"additionalProperties":false},
                        {"type":"object","properties":{"navigate":{"type":"string"}},"required":["navigate"],"additionalProperties":false},
                        {"type":"object","properties":{"wait":{"oneOf":[{"type":"string","enum":["idle","load"]},{"type":"object","properties":{"ms":{"type":"integer","minimum":0,"maximum":10000}},"required":["ms"],"additionalProperties":false},{"type":"object","properties":{"selector":{"type":"string"}},"required":["selector"],"additionalProperties":false}]}},"required":["wait"],"additionalProperties":false},
                        {"type":"object","properties":{"back":{"type":"boolean"}},"required":["back"],"additionalProperties":false}
                    ]}}
                }),
                &["op"],
            ),
        ]
    }
}

fn safe_git_read(op: &str) -> String {
    let operation = if op == "status" {
        "status --porcelain=v1 --untracked-files=normal"
    } else {
        "diff --no-ext-diff --no-textconv HEAD"
    };
    format!(
        "env -i PATH=/usr/bin:/bin GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null GIT_OPTIONAL_LOCKS=0 git -c core.fsmonitor=false -c core.hooksPath=/dev/null --no-pager {operation}"
    )
}
