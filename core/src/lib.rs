//! Pure shared wire types. No filesystem, network, database, or async runtime.
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Queued,
    Running,
    AwaitingInput,
    Succeeded,
    Failed,
    Cancelled,
}
impl RunStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::AwaitingInput => "awaiting_input",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
    pub fn terminal(&self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Cancelled)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Policy {
    pub allow_provision: bool,
    pub allow_write: bool,
    pub allow_shell: bool,
    pub allow_publish: bool,
    pub allow_public_preview: bool,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Permission {
    Read,
    Provision,
    Write,
    Shell,
    Publish,
    RepositoryPublish,
    PublicPreview,
    /// A proposed plan leaving plan mode. Never allowed by policy: always needs a human.
    PlanApproval,
    /// Taking the working-tree lease of an orphaned checkout (dirty tree, no holder),
    /// thereby owning changes nobody in this session made. Never allowed by policy.
    CheckoutAdoption,
}
impl Policy {
    /// Requested defaults for a new session; organization policy is still enforced at execution.
    pub fn requested() -> Self {
        Self {
            allow_provision: true,
            allow_write: true,
            allow_shell: true,
            allow_publish: true,
            allow_public_preview: true,
        }
    }
    pub fn allows(&self, permission: &Permission) -> bool {
        match permission {
            Permission::Read => true,
            Permission::Provision => self.allow_provision,
            Permission::Write => self.allow_write,
            Permission::Shell => self.allow_shell,
            Permission::Publish => self.allow_publish,
            Permission::RepositoryPublish => self.allow_shell && self.allow_write && self.allow_publish,
            Permission::PublicPreview => self.allow_public_preview,
            Permission::PlanApproval | Permission::CheckoutAdoption => false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct CreateSession {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub task_id: Option<Uuid>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default = "Policy::requested")]
    pub policy: Policy,
}
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct Session {
    pub id: Uuid,
    pub user_id: Option<Uuid>,
    pub title: String,
    /// The bot whose Agent Chat this session belongs to.
    pub bot_id: Uuid,
    pub task_id: Option<Uuid>,
    pub archived: bool,
    #[serde(default)]
    pub run_status: Option<RunStatus>,
    pub updated_at: DateTime<Utc>,
    pub provider: Option<String>,
    pub model: Option<String>,
    /// The bot's shared workspace this session is attached to (none until `workspace_create`).
    pub workspace_id: Option<Uuid>,
    pub policy: Policy,
    pub mode: SessionMode,
    /// Auto mode: the requested `policy` runs without per-call approval (repository creation,
    /// plan review and checkout adoption still ask) while the member who enabled it keeps authority.
    #[serde(default)]
    pub auto_approve: bool,
    pub created_at: DateTime<Utc>,
}
/// Plan mode restricts a session's runs to read-only exploration plus `propose_plan`.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SessionMode {
    #[default]
    Default,
    Plan,
}
impl SessionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Plan => "plan",
        }
    }
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "default" => Some(Self::Default),
            "plan" => Some(Self::Plan),
            _ => None,
        }
    }
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    Pending,
    InProgress,
    Completed,
    Abandoned,
    Blocked,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct TodoTask {
    pub content: String,
    pub status: TodoStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocker: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct TodoPhase {
    pub name: String,
    pub tasks: Vec<TodoTask>,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, utoipa::ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum SkillSource {
    Account,
    Repository,
}
/// Prompt/autocomplete view of one skill; bodies load on demand.
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct SkillSummary {
    pub name: String,
    pub description: String,
    pub source: SkillSource,
    pub hidden: bool,
    #[serde(default)]
    pub owner_id: Option<Uuid>,
    #[serde(default)]
    pub owner_name: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct Input {
    pub message: String,
    #[serde(default)]
    pub command_id: Option<Uuid>,
}
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct Accepted {
    pub session_id: Uuid,
    pub run_id: Uuid,
}
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct PendingInput {
    pub id: Uuid,
    pub session_id: Uuid,
    pub user_id: Uuid,
    pub message: String,
    pub created_at: DateTime<Utc>,
}
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct SessionReadState {
    pub session_id: Uuid,
    pub position: String,
    pub head: String,
    /// Unread session-stream activity events, not a count of user messages.
    pub unread: String,
}
#[derive(Debug, Clone, Default, Serialize, Deserialize, utoipa::ToSchema)]
pub struct Usage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
}
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct Run {
    pub id: Uuid,
    pub session_id: Uuid,
    #[serde(default)]
    pub user_id: Option<Uuid>,
    #[serde(default)]
    pub cancelled_by: Option<Uuid>,
    pub status: RunStatus,
    pub final_text: String,
    pub error: Option<String>,
    pub usage: Usage,
    pub remote_job: Option<Value>,
    pub created_at: DateTime<Utc>,
}
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct Event {
    pub id: i64,
    pub run_id: Uuid,
    pub kind: String,
    pub data: Value,
    pub created_at: DateTime<Utc>,
}
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct Message {
    pub role: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_id: Option<Uuid>,
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default)]
    pub tool_call_id: Option<String>,
    #[serde(default)]
    pub is_error: bool,
    /// Provider-specific reasoning/signatures needed to replay a tool turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_data: Option<Value>,
}
impl Message {
    pub fn text(role: &str, text: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            user_id: None,
            text: text.into(),
            tool_calls: vec![],
            tool_call_id: None,
            is_error: false,
            provider_data: None,
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDefinition {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolResult {
    pub content: Value,
    pub is_error: bool,
    #[serde(default)]
    pub remote_job_id: Option<String>,
    #[serde(default)]
    pub disposition: Option<String>,
}
impl ToolResult {
    pub fn success(content: Value) -> Self {
        Self {
            content,
            is_error: false,
            remote_job_id: None,
            disposition: None,
        }
    }
    pub fn error(message: impl Into<String>) -> Self {
        Self {
            content: serde_json::json!({"error":message.into()}),
            is_error: true,
            remote_job_id: None,
            disposition: None,
        }
    }
}
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct Approval {
    pub id: Uuid,
    pub run_id: Uuid,
    #[serde(default)]
    pub resolved_by: Option<Uuid>,
    pub tool_call: ToolCall,
    #[serde(default)]
    pub binding: Value,
    pub status: String,
    pub expires_at: DateTime<Utc>,
}
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
#[serde(deny_unknown_fields)]
pub struct ResolveApproval {
    pub approved: bool,
    /// Reviewer feedback returned to the agent (≤4000 chars), e.g. requested plan changes.
    #[serde(default)]
    pub note: Option<String>,
}
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ErrorBody {
    pub error: ErrorDetail,
}
#[derive(Debug, Clone, Serialize, Deserialize, utoipa::ToSchema)]
pub struct ErrorDetail {
    pub code: String,
    pub message: String,
}

/// One checkout in the bot's shared workspace (`workspace_checkouts`), seen by every
/// session attached to it. `repo` is the GitHub `owner/name` of its remote; `None`
/// for the workspace's own `app` directory until `publish_repository` publishes it.
/// `branch` is *this* session's branch `starkbot/<session-id>` in it, set once its
/// first commit (or its publication) there created it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, utoipa::ToSchema)]
pub struct Checkout {
    pub repo: Option<String>,
    pub dir: String,
    #[serde(default)]
    pub branch: Option<String>,
    /// Branch the clone checked out; sessions without their own branch work on it.
    #[serde(default)]
    pub default_branch: Option<String>,
    /// Session holding the checkout's working-tree lease (mutating tools need it).
    #[serde(default)]
    pub lease_session_id: Option<Uuid>,
    /// Another session's lease as the viewing session sees it: whether that holder is
    /// active (blocks), unreconciled (blocks until the user resolves or reconciles its
    /// run) or idle (reclaimable or adoptable). Absent when free or own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease: Option<LeaseHolder>,
}
/// The session holding a checkout's lease and its state: `active` (a run queued or
/// running, or awaiting input with nothing to reconcile), `unreconciled` (no run queued
/// or running, and unresolved remote effects of run `run_id` that could not be settled
/// automatically: that run paused awaiting reconciliation, or ended) or `idle`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, utoipa::ToSchema)]
pub struct LeaseHolder {
    pub session_id: Uuid,
    pub holder: String,
    /// The `unreconciled` holder's newest run with unresolved remote effects: the run
    /// the user can reconcile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<Uuid>,
}
impl Checkout {
    /// `owner/name` of its remote, or `dir` for the unpublished `app` checkout.
    pub fn label(&self) -> &str {
        self.repo.as_deref().unwrap_or(&self.dir)
    }
}

/// Per-execution remote binding. Never contains provider/control-plane credentials.
#[derive(Debug, Clone)]
pub struct ToolContext {
    pub session_id: Uuid,
    pub run_id: Uuid,
    /// The bot workspace this session is attached to, when this run may use it.
    pub workspace_id: Option<Uuid>,
    /// Authoritative checkouts of `workspace_id` (empty when unbound).
    pub checkouts: Vec<Checkout>,
    /// The bot's workspace reusable by this run's pinned Buildr connection.
    pub bot_workspace: Option<Uuid>,
}
