use crate::{BuildrClient, IndeterminateError, SecretEnv};
use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use starkbot_core::{Checkout, Permission, ToolCall, ToolContext, ToolDefinition, ToolResult};
use std::{collections::BTreeMap, sync::LazyLock, time::Duration};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;
#[path = "publication.rs"]
mod publication;

/// Descriptions of the Buildr tools, `buildr/prompts.ron`
/// (docs/adr/0001-prompts-live-in-ron-files.md).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Prompts {
    pub(crate) tools: BTreeMap<String, String>,
}
pub(crate) static PROMPTS: LazyLock<Prompts> = LazyLock::new(|| {
    ron::from_str(include_str!("../prompts.ron")).expect("buildr/prompts.ron is valid")
});
const HELPER: &str = include_str!("helper.py");
const MAX_CONTENT: usize = 128 * 1024;
const MAX_COMMAND: usize = 16000;

#[async_trait]
pub trait RemoteEvents: Send + Sync {
    async fn emit(&self, kind: &str, data: Value) -> Result<()>;
    async fn bind_workspace(&self, id: Uuid) -> Result<()>;
    async fn checkpoint(&self, state: Value) -> Result<()>;
    async fn checkpoint_state(&self) -> Result<Option<Value>>;
    /// This session's durable publication journal for the app checkout of `workspace_id`.
    async fn publication_state(&self, _workspace_id: Uuid) -> Result<Option<Value>> { Ok(None) }
    /// Record a verified publication's new remote on the published checkout (and the
    /// publishing session's branch in it), atomically with the journal's success.
    async fn publish_checkout(&self, _workspace_id: Uuid, _dir: &str, _publication: &Value) -> Result<()> {
        bail!("durable checkout publication is not supported by this runtime")
    }
    /// Record a verified fresh `repo_clone` as the bound workspace's checkout authority,
    /// inside the run's fenced transaction.
    async fn record_checkout(&self, _workspace_id: Uuid, _checkout: &Checkout) -> Result<()> {
        bail!("durable checkout recording is not supported by this runtime")
    }
    /// Record the session branch lazily created in a checkout by its first commit.
    async fn record_checkout_branch(&self, _workspace_id: Uuid, _checkout: &Checkout) -> Result<()> {
        bail!("durable checkout recording is not supported by this runtime")
    }
    /// Attach this Agent Chat session to its bot's existing workspace (no new compute)
    /// and return that workspace's checkouts as this session sees them.
    async fn attach_workspace(&self, _id: Uuid) -> Result<Vec<Checkout>> {
        bail!("shared bot workspaces are not supported by this runtime")
    }
    /// Forget a bot workspace Buildr reports deleted, so a new one can be created.
    async fn retire_bot_workspace(&self, _id: Uuid) -> Result<()> {
        bail!("shared bot workspaces are not supported by this runtime")
    }
    /// Take `checkout`'s working-tree lease for this session, only if it is still held
    /// by `checkout.lease_session_id` (compare-and-set in the run's fenced transaction).
    async fn take_checkout_lease(&self, _workspace_id: Uuid, _checkout: &Checkout) -> Result<()> {
        bail!("checkout leases are not supported by this runtime")
    }
    /// Release this session's own just-taken lease of `checkout` (compare-and-set
    /// session → none) after its fresh-base sync failed, so the next mutating call
    /// syncs again instead of building on a stale base.
    async fn release_own_lease(&self, _workspace_id: Uuid, _checkout: &Checkout) -> Result<()> {
        Ok(())
    }
    /// Record that a checkout was moved to a freshly fetched base for this call
    /// (event `checkout_synced`); [`RemoteEvents::synced_note`] returns it for the result.
    async fn checkout_synced(&self, _workspace_id: Uuid, _note: Value) -> Result<()> {
        Ok(())
    }
    /// This call's `checkout_synced` note, joined to its tool result.
    fn synced_note(&self) -> Option<Value> {
        None
    }
    /// Whether `holder` is idle (no queued, running or awaiting-input run and no
    /// unresolved remote effects). Conservatively not idle without durable state.
    async fn lease_holder_idle(&self, _holder: Uuid) -> Result<bool> {
        Ok(false)
    }
    /// Release `checkout`'s lease held by an idle other session (its tree verified clean
    /// by the caller), compare-and-set holder → none with idleness re-checked under the
    /// lock, recording `checkout_lease_reclaimed`. `false` when the holder is (now) active.
    async fn release_idle_lease(&self, _workspace_id: Uuid, _checkout: &Checkout) -> Result<bool> {
        Ok(false)
    }
}

#[derive(Clone)]
pub struct ToolExecutor {
    client: BuildrClient,
}

/// An idle session's git checkout with uncommitted changes that a shell call may reach:
/// its changes fingerprint before dispatch, kept in the build/test polling checkpoint
/// so a resumed observation still compares against it.
#[derive(Clone, Debug, Deserialize, Serialize)]
struct Watched {
    repo: String,
    dir: String,
    holder: Uuid,
    before: String,
}

impl Watched {
    fn checkout(&self) -> Checkout {
        Checkout {
            repo: Some(self.repo.clone()),
            dir: self.dir.clone(),
            branch: None,
            default_branch: None,
            lease_session_id: Some(self.holder),
            lease: None,
        }
    }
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
struct GithubRepos {
    query: Option<String>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RepoClone {
    repo: String,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PublicationSnapshot {
    repo: String,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PublishRepository {
    repo: String,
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
    repo: Option<String>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Glob {
    #[serde(default = "all_files")]
    pattern: String,
    #[serde(default = "two_hundred")]
    limit: usize,
    repo: Option<String>,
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
    repo: Option<String>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Write {
    path: String,
    content: String,
    #[serde(default = "missing")]
    expected_sha256: String,
    repo: Option<String>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Edit {
    path: String,
    expected_sha256: String,
    old: String,
    new: String,
    repo: Option<String>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Command {
    cmd: String,
    repo: Option<String>,
    /// Secrets Store names injected as environment variables (see [`crate::env`]).
    #[serde(default)]
    secrets: Vec<String>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct BuildCommand {
    cmd: String,
    timeout_secs: Option<u64>,
    repo: Option<String>,
    #[serde(default)]
    secrets: Vec<String>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Git {
    op: String,
    message: Option<String>,
    branch: Option<String>,
    limit: Option<usize>,
    rev: Option<String>,
    repo: Option<String>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PullRequest {
    repo: String,
    title: String,
    body: Option<String>,
    base: Option<String>,
    #[serde(default)]
    draft: bool,
}
/// A pull request or issue of a repository reachable through the user's GitHub installations.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PullRequestRead {
    repo: String,
    number: u64,
}
/// Pull requests of a reachable repository, filtered by state and head/base branch.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PullRequests {
    repo: String,
    state: Option<String>,
    head: Option<String>,
    base: Option<String>,
    page: Option<u32>,
}
/// Issues (not pull requests) of a reachable repository.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Issues {
    repo: String,
    state: Option<String>,
    labels: Option<Vec<String>>,
    page: Option<u32>,
}
/// CI of a branch/tag/SHA, or of a pull request's head commit: exactly one of the two.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct CiStatus {
    repo: String,
    #[serde(rename = "ref")]
    git_ref: Option<String>,
    pull_request: Option<u64>,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PullRequestReview {
    repo: String,
    number: u64,
    body: String,
    comments: Option<Vec<ReviewComment>>,
}
/// An inline review comment on head-side `line` of `path`.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ReviewComment {
    path: String,
    line: u64,
    body: String,
}
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Serve {
    cmd: String,
    #[serde(default = "default_port")]
    port: u16,
    #[serde(default = "ready_timeout")]
    ready_timeout_secs: u64,
    repo: Option<String>,
    #[serde(default)]
    secrets: Vec<String>,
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
fn segment(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 100
        && !matches!(value, "." | "..")
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}
/// GitHub `owner/name`, matching the `workspace_checkouts.repo` constraint.
pub fn valid_repo(value: &str) -> bool {
    value
        .split_once('/')
        .is_some_and(|(owner, name)| segment(owner) && segment(name))
}
/// Optional `repo` selector of repository-scoped tools: `owner/name` or a checkout dir.
fn repo_selector(value: Option<&str>) -> Result<()> {
    if value.is_some_and(|value| !valid_repo(value) && !segment(value)) {
        bail!("repo must be owner/name or a checkout directory");
    }
    Ok(())
}
/// `owner/name` and number of a pull request or issue (the repository need not be cloned).
fn pull_request_ref(repo: &str, number: u64) -> Result<()> {
    github_repo(repo)?;
    if number == 0 || number > u64::from(u32::MAX) {
        bail!("number must be a pull request or issue number");
    }
    Ok(())
}
/// A GitHub `owner/name` the user's installations may reach (no checkout needed).
fn github_repo(repo: &str) -> Result<()> {
    if !valid_repo(repo) {
        bail!("repo must be a GitHub owner/name as listed by github_repos, e.g. octocat/hello-world");
    }
    Ok(())
}
/// Filters of the GitHub listings: `state` (open, closed or all) and a 1-based `page`.
fn listing_filters(state: Option<&str>, page: Option<u32>) -> Result<()> {
    if state.is_some_and(|state| !matches!(state, "open" | "closed" | "all")) {
        bail!("state must be open, closed or all");
    }
    if page.is_some_and(|page| page == 0 || page > 1000) {
        bail!("page must be 1..1000");
    }
    Ok(())
}
/// A branch, tag or SHA named to GitHub (`head` may be `owner:branch`).
fn github_ref(value: &str, field: &str) -> Result<()> {
    if safe_branch(&json!(value)).is_none() {
        bail!("{field} must be a branch, tag or commit SHA");
    }
    Ok(())
}
/// Buildr's pull-request request for `a` in `checkout` (head is always `branch`, this
/// session's own) and the base it names: the requested one, else the checkout's
/// recorded default branch (Buildr defaults to the repository's when neither is known).
fn pull_request_request(a: &PullRequest, checkout: &Checkout, branch: &str) -> (Value, Option<String>) {
    let base = a.base.clone().or_else(|| checkout.default_branch.clone());
    (json!({"title":a.title.trim(),"body":a.body,"head":branch,"base":base,"draft":a.draft,"repo":checkout.dir}), base)
}
/// A definite refusal of a pull request (GitHub's reason, or Buildr's): an ordinary error
/// result. `uncertain` names an earlier request whose outcome was unknown.
fn pull_request_refused(refused: &crate::RemoteError, uncertain: Option<&str>) -> ToolResult {
    let mut content = json!({"error":format!("Buildr/GitHub refused the pull request (HTTP {}): {}", refused.status, refused.message),"status":refused.status});
    if let Some(uncertain) = uncertain {
        content["uncertain"] = json!(format!("The earlier request's outcome was unknown ({uncertain}); re-issuing the same request was refused instead of returning an open pull request for this branch and base (Buildr returns one when it exists), so the earlier request most likely opened none."));
    }
    ToolResult { content, is_error: true, remote_job_id: None, disposition: None }
}
/// The result of an opened (or returned, `created: false`) pull request. `uncertain`
/// names an earlier request whose outcome was unknown and that this answer settles;
/// `reconciled` marks an answer obtained after the run paused.
fn pull_request_result(pr: &Value, label: &str, branch: &str, base: Option<&str>, uncertain: Option<&str>, reconciled: bool) -> Value {
    let existed = pr["created"] == false;
    let message = match uncertain {
        None if existed => "An open pull request for this branch already existed; it was returned, not duplicated.".to_owned(),
        None => "Pull request opened.".to_owned(),
        Some(uncertain) if existed => format!("The earlier request's outcome was unknown ({uncertain}); re-issuing the same request returned the open pull request for this branch and base (Buildr never opens a duplicate), so it is open."),
        Some(uncertain) => format!("The earlier request's outcome was unknown ({uncertain}); re-issuing the same request opened the pull request."),
    };
    let mut result = json!({
        "number":pr["number"],"html_url":pr["html_url"],"state":pr["state"],"title":pr["title"],
        "created":pr["created"],"repo":label,"head":branch,"base":pr["base"].as_str().or(base),"message":message,
    });
    if reconciled {
        result["reconciled"] = json!(true);
    }
    result
}
/// Tools that act inside one checkout and accept the `repo` selector (optional except
/// for publication and pull requests, which always name their checkout).
const REPO_SCOPED: [&str; 13] = [
    "read", "glob", "grep", "write", "edit", "bash", "build", "test", "serve", "git",
    "publication_snapshot", "publish_repository", "pull_request",
];
/// Resolve the recorded checkout of the bound workspace (shared by every session
/// attached to it) a repository-scoped tool runs in: `requested` names it by
/// `owner/name` or dir; omitted, it is the single checkout with a remote, else the
/// workspace's unpublished `app` checkout when no repository is cloned. Repositories
/// never cloned into the workspace are refused.
pub fn resolve_checkout<'a>(
    requested: Option<&str>,
    context: &'a ToolContext,
) -> Result<&'a Checkout> {
    let listed = || {
        if context.checkouts.is_empty() {
            "none; call workspace_create first".to_owned()
        } else {
            context
                .checkouts
                .iter()
                .map(|c| match &c.repo {
                    Some(repo) => format!("{repo} (dir {})", c.dir),
                    None => format!("{} (unpublished, no remote)", c.dir),
                })
                .collect::<Vec<_>>()
                .join(", ")
        }
    };
    match requested {
        Some(requested) => context
            .checkouts
            .iter()
            .find(|c| {
                c.dir == requested
                    || c.repo.as_deref().is_some_and(|repo| repo.eq_ignore_ascii_case(requested))
            })
            .with_context(|| format!(
                "{requested} is not a checkout of this session's workspace; resolve it with github_repos and clone it with repo_clone first (workspace checkouts: {})",
                listed()
            )),
        None => {
            let mut remotes = context.checkouts.iter().filter(|c| c.repo.is_some());
            match (remotes.next(), remotes.next()) {
                (Some(only), None) => Ok(only),
                (None, _) => match context.checkouts.as_slice() {
                    [unpublished] => Ok(unpublished),
                    _ => bail!("no checkout to act in (workspace checkouts: {})", listed()),
                },
                _ => bail!(
                    "several repositories are checked out in this workspace; pass repo (one of: {})",
                    listed()
                ),
            }
        }
    }
}
/// Resolved repository target recorded in the exact-action approval binding.
pub fn approval_target(call: &ToolCall, context: &ToolContext) -> Value {
    if call.name == "repo_clone" {
        return json!({"repo":call.arguments["repo"]});
    }
    if call.name == "pull_request_review" {
        // The exact review: repository, pull request, body and where each inline
        // comment lands (the call digest also covers the comment texts).
        let comments = call.arguments["comments"].as_array().map(Vec::as_slice).unwrap_or_default();
        let locations: Vec<String> = comments
            .iter()
            .map(|comment| format!("{}:{}", comment["path"].as_str().unwrap_or_default(), comment["line"]))
            .collect();
        return json!({"repo":call.arguments["repo"],"number":call.arguments["number"],"body":call.arguments["body"],
            "comment_count":comments.len(),"comment_locations":locations});
    }
    if call.name == "workspace_create" {
        // Only provisioning a new workspace is approved (see `permission_in`): `null`
        // binds the approval to "the bot had no workspace", so one appearing before
        // dispatch invalidates it instead of provisioning a second one.
        return json!({"bot_workspace":context.bot_workspace});
    }
    if !REPO_SCOPED.contains(&call.name.as_str()) {
        return Value::Null;
    }
    let requested = call.arguments.get("repo").and_then(Value::as_str);
    match resolve_checkout(requested, context) {
        Ok(checkout) => {
            json!({"repo":checkout.repo,"dir":checkout.dir,"branch":checkout.branch})
        }
        Err(_) => json!({"unresolved":requested}),
    }
}
/// Whether a call names a checkout target: repository-scoped tools, or `skill` with `repo`.
pub fn repo_scoped(call: &ToolCall) -> bool {
    REPO_SCOPED.contains(&call.name.as_str())
        || (call.name == "skill" && call.arguments.get("repo").is_some_and(Value::is_string))
}
/// Secrets Store names a shell call (`bash`, `build`, `test`, `serve`) asks to inject as
/// environment variables, sorted; empty for every other tool. [`ToolExecutor::permission`]
/// validates them; anything unparsable is reported there, not here.
pub fn requested_secrets(call: &ToolCall) -> Vec<String> {
    if !matches!(call.name.as_str(), "bash" | "build" | "test" | "serve") {
        return Vec::new();
    }
    let mut names: Vec<String> = call.arguments.get("secrets").and_then(|v| serde_json::from_value(v.clone()).ok()).unwrap_or_default();
    names.sort();
    names
}
/// The recorded checkout a [`repo_scoped`] call acts in, if any. Unresolvable
/// selectors are `None`; execution reports them.
pub fn targeted_checkout<'a>(call: &ToolCall, context: &'a ToolContext) -> Option<&'a Checkout> {
    if !repo_scoped(call) {
        return None;
    }
    let requested = call.arguments.get("repo").and_then(Value::as_str);
    resolve_checkout(requested, context).ok()
}
/// One line about other sessions' leases in a checkout listing, only when relevant:
/// idle holders of git checkouts never block (clean trees are reclaimed on use,
/// uncommitted changes can be taken over with the user's approval, and they never
/// block shell elsewhere); an idle holder of the unpublished `app` checkout, active
/// holders and unreconciled holders (until the user resolves the named run) block.
/// Blocking lines say where the user unblocks them in Starkbot.
fn lease_guidance(checkouts: &[Checkout]) -> Option<String> {
    let held = |state: &str, git: Option<bool>| {
        checkouts
            .iter()
            .filter(|c| {
                c.lease.as_ref().is_some_and(|lease| lease.holder == state)
                    && git.is_none_or(|git| c.repo.is_some() == git)
            })
            .map(Checkout::label)
            .collect::<Vec<_>>()
            .join(", ")
    };
    let (idle, idle_app, active) = (held("idle", Some(true)), held("idle", Some(false)), held("active", None));
    let unreconciled = checkouts
        .iter()
        .filter_map(|c| {
            let lease = c.lease.as_ref().filter(|lease| lease.holder == "unreconciled")?;
            Some(match lease.run_id {
                Some(run) => format!("{} (session {}, run {run})", c.label(), lease.session_id),
                None => format!("{} (session {})", c.label(), lease.session_id),
            })
        })
        .collect::<Vec<_>>()
        .join(", ");
    let mut lines = Vec::new();
    if !idle.is_empty() {
        lines.push(format!("Checkouts held by idle sessions ({idle}) do not block you: a clean tree's lease is reclaimed automatically on use; for uncommitted changes there, make the mutating call (write, edit or git commit), which asks the user's approval to take them over, then review them and commit them, or discard them if they are unrelated to your task. Their uncommitted changes do not block shell (bash, build, test, serve) in your own checkout either, so never take them over just to run commands elsewhere; but never modify those checkouts from shell: shell reaches every directory, so such a change is not prevented, only detected and flagged to the user."));
    }
    if !idle_app.is_empty() {
        lines.push(format!("The unpublished app checkout is held by an idle session ({idle_app}): it has no git history, so its changes can neither be taken over nor detected, and mutation there and shell anywhere stay refused until that session releases the workspace (release-workspace)."));
    }
    if !active.is_empty() {
        lines.push(format!("Active holders block: checkouts held by active sessions ({active}) refuse mutation there, and shell anywhere, until those sessions finish; {RELEASE_IN_STARKBOT}."));
    }
    if !unreconciled.is_empty() {
        lines.push(format!("Checkouts held by sessions awaiting reconciliation of unresolved remote operations ({unreconciled}) refuse mutation there, and shell anywhere: those sessions are not working and will not finish on their own, so do not wait; {RESOLVE_IN_STARKBOT}, then retry."));
    }
    (!lines.is_empty()).then(|| lines.join(" "))
}
/// Where the user unblocks a holder awaiting reconciliation, in Starkbot (never Buildr:
/// leases are Starkbot's).
const RESOLVE_IN_STARKBOT: &str = "tell the user to open that session in Starkbot and use Resolve on its run (marking each unresolved operation as happened or not), or to have the bot's owner or an admin use Release lease on that checkout on the bot's page in Starkbot (leases are Starkbot's, not Buildr's: never send the user to Buildr for this)";
/// Where the bot's owner or an admin frees a lease of a stuck active holder, in Starkbot.
const RELEASE_IN_STARKBOT: &str = "if that session is stuck, the bot's owner or an admin can use Release lease on that checkout on the bot's page in Starkbot (leases are Starkbot's, not Buildr's: never send the user to Buildr for this)";
/// How a refusal names the non-idle session holding `leased`: an active session, or
/// one awaiting reconciliation of its unresolved operations (as the listing reports
/// it), with where the user unblocks it in Starkbot.
fn busy_holder(leased: &Checkout, holder: Uuid) -> String {
    match leased.lease.as_ref().filter(|lease| lease.holder == "unreconciled") {
        Some(lease) => format!(
            "session {holder}, which is not working but awaits reconciliation of unresolved remote operations{}; waiting will not help: {RESOLVE_IN_STARKBOT}, then retry",
            lease.run_id.map(|run| format!(" in run {run}")).unwrap_or_default()
        ),
        None => format!("active session {holder}; it is refused until that session finishes or releases the workspace (release-workspace); {RELEASE_IN_STARKBOT}"),
    }
}
/// The workspace this run uses. When none is bound the error says what to do: attaching
/// to the bot's existing workspace needs no approval; provisioning a new one does.
pub(crate) fn bound_workspace(context: &ToolContext) -> Result<Uuid> {
    context.workspace_id.ok_or_else(|| match context.bot_workspace {
        Some(_) => anyhow::anyhow!(
            "no workspace attached yet: call workspace_create first; it attaches to this bot's existing workspace without approval or new compute"
        ),
        None => anyhow::anyhow!(
            "no workspace bound and this bot has none: workspace_create provisions one, which requires provisioning approval"
        ),
    })
}
/// A branch name taken from repository state (untrusted): bounded, no whitespace or
/// control characters and no option-like prefix, matching the database constraint.
fn safe_branch(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|name| {
            !name.is_empty()
                && name.len() <= 255
                && !name.starts_with('-')
                && !name.chars().any(|c| c.is_whitespace() || c.is_control())
        })
        .map(str::to_owned)
}
/// Directory for a fresh clone: the sanitized repository name (as Buildr would
/// choose), suffixed `-2`…`-9` when the workspace or this session already uses it.
fn checkout_dir(repo: &str, entries: &[Value], checkouts: &[Checkout]) -> Result<String> {
    let name = repo.rsplit('/').next().unwrap_or("");
    let name = name.strip_suffix(".git").unwrap_or(name);
    let cleaned: String = name.chars().take(60).collect();
    let cleaned = cleaned.trim_matches(['-', '.']);
    let base = if cleaned.is_empty() { "repo" } else { cleaned };
    let taken = |dir: &str| {
        matches!(dir, "app" | "." | "..")
            || entries.iter().any(|entry| entry["dir"] == dir)
            || checkouts.iter().any(|checkout| checkout.dir == dir)
    };
    std::iter::once(base.to_owned())
        .chain((2..=9).map(|n| format!("{base}-{n}")))
        .find(|dir| !taken(dir))
        .context("no free checkout directory for this repository name (tried -2 through -9)")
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
    /// `repo` selects a session checkout exactly like the model tools.
    pub async fn diff(&self, context: &ToolContext, repo: Option<&str>) -> Result<ToolResult> {
        let id = bound_workspace(context)?;
        let (dir, checkout) = self.target_dir(id, context, repo).await?;
        if checkout.repo.is_none() {
            return Ok(ToolResult::success(json!({
                "repo":null,"dir":dir,"diff":null,
                "message":"This checkout has no git history until it is published; no git diff is available."
            })));
        }
        let value = self
            .client
            .request_with_effect(
                "POST",
                &format!("/api/v1/workspaces/{id}/exec"),
                Some(&json!({"cmd":safe_git_read("diff", None, None),"repo":dir})),
                false,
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
    pub async fn repo_skills(&self, context: &ToolContext, repo: Option<&str>) -> Result<std::result::Result<Value, String>> {
        self.internal_helper(context, repo, "skills", json!({})).await
    }
    /// Read `SKILL.md` (frontmatter stripped) or a contained file under one repository skill dir.
    pub async fn repo_skill_file(&self, context: &ToolContext, repo: Option<&str>, dir: &str, path: Option<&str>) -> Result<std::result::Result<Value, String>> {
        self.internal_helper(context, repo, "skill_read", json!({"dir":dir,"path":path})).await
    }
    async fn internal_helper(&self, context: &ToolContext, repo: Option<&str>, op: &str, args: Value) -> Result<std::result::Result<Value, String>> {
        let id = bound_workspace(context)?;
        let (dir, _) = self.target_dir(id, context, repo).await?;
        let cmd = helper_command(&dir, op, &args)?;
        let response = self.client
            .request_with_effect("POST", &format!("/api/v1/workspaces/{id}/exec"), Some(&json!({"cmd":cmd,"repo":dir})), false)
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
    /// Verified directory of the resolved checkout for reading (origin checked; the
    /// shared tree is read as it is, on whatever branch; the unpublished `app` checkout
    /// must still be a plain directory). Never takes the working-tree lease.
    async fn target_dir<'a>(
        &self,
        id: Uuid,
        context: &'a ToolContext,
        repo: Option<&str>,
    ) -> Result<(String, &'a Checkout)> {
        let checkout = resolve_checkout(repo, context)?;
        self.client.checkout_binding(id, checkout, None).await?;
        Ok((checkout.dir.clone(), checkout))
    }
    /// The recorded checkout whose working-tree lease `call` would take: file writes,
    /// shell, and git commit (or pull/push once the session's branch exists). The
    /// runtime asks the user to adopt it first when that lease is free but the tree is
    /// dirty (an orphaned checkout).
    pub fn lease_target<'a>(call: &ToolCall, context: &'a ToolContext) -> Option<&'a Checkout> {
        let requested = call.arguments.get("repo").and_then(Value::as_str);
        let checkout = resolve_checkout(requested, context).ok()?;
        let leases = match call.name.as_str() {
            "write" | "edit" | "bash" | "build" | "test" | "serve" => true,
            "git" => match call.arguments["op"].as_str() {
                Some("commit") => true,
                Some("pull" | "push") => checkout.branch.is_some(),
                _ => false,
            },
            _ => false,
        };
        leases.then_some(checkout)
    }
    /// Read-only inventory and fingerprint of a checkout's uncommitted changes.
    pub async fn checkout_changes(&self, id: Uuid, checkout: &Checkout) -> Result<Value> {
        self.client.checkout_changes(id, checkout).await
    }
    /// The shell guard: shell (`bash`, `build`, `test`, `serve`) reaches every directory
    /// of the shared workspace, so it is refused while another active session holds the
    /// lease of any other checkout (`app` included), and while an idle session holds the
    /// unpublished `app` checkout's lease (no git history to fingerprint, so a change
    /// there could not be detected). An idle holder's lease on a verified clean git
    /// checkout is reclaimed (released) instead: its commits stay on its branch, so
    /// nothing is lost. An idle holder's git checkout with uncommitted changes does not
    /// block: it is returned with its changes fingerprint, taken before dispatch, so
    /// [`Self::finish_shell`] can detect (not prevent) a change to it by this call.
    /// Fingerprints are read-only helper reads; no transaction spans them.
    async fn shell_guard(
        &self,
        id: Uuid,
        context: &ToolContext,
        repo: Option<&str>,
        call: &ToolCall,
        sink: &dyn RemoteEvents,
    ) -> Result<Vec<Watched>> {
        let target = resolve_checkout(repo, context)?;
        let mut watched = Vec::new();
        for leased in context.checkouts.iter().filter(|c| {
            c.lease_session_id.is_some_and(|holder| holder != context.session_id)
                && c.dir != target.dir
        }) {
            let holder = leased.lease_session_id.unwrap_or_default();
            if !sink.lease_holder_idle(holder).await? {
                bail!(
                    "{} can reach every checkout of this shared workspace, and checkout {} (dir {}) is leased by {}",
                    call.name,
                    leased.label(),
                    leased.dir,
                    busy_holder(leased, holder)
                );
            }
            let Some(repo) = leased.repo.clone() else {
                bail!(
                    "{} can reach every checkout of this shared workspace, and the unpublished checkout {} (dir {}) is leased by idle session {holder}; it has no git history, so a change to it could not be detected, and shell is refused until that session releases the workspace (release-workspace)",
                    call.name,
                    leased.label(),
                    leased.dir
                );
            };
            let changes = self.client.checkout_changes(id, leased).await?;
            if changes["clean"] == true {
                if sink.release_idle_lease(id, leased).await? {
                    continue;
                }
                bail!(
                    "{} can reach every checkout of this shared workspace, and checkout {} (dir {}) is leased by session {holder}, which became active; it is refused until that session finishes or releases the workspace (release-workspace)",
                    call.name,
                    leased.label(),
                    leased.dir
                );
            }
            let before = changes["fingerprint"].as_str().unwrap_or_default().to_owned();
            watched.push(Watched { repo, dir: leased.dir.clone(), holder, before });
        }
        Ok(watched)
    }
    /// Finish a shell call: first re-read the changes fingerprint of every idle holder's
    /// checkout [`Self::shell_guard`] watched. Any that changed (or can no longer be
    /// read) gets a `foreign_checkout_modified {repo, dir, holder, before, after}` event
    /// and a prominent `warning` in the result. The call already ran, so a failed
    /// re-read never fails it.
    async fn finish_shell(
        &self,
        call: &ToolCall,
        id: Uuid,
        mut result: ToolResult,
        watched: &[Watched],
        sink: &dyn RemoteEvents,
    ) -> Result<ToolResult> {
        let mut modified = Vec::new();
        for checkout in watched {
            let after = self
                .client
                .checkout_changes(id, &checkout.checkout())
                .await
                .ok()
                .and_then(|changes| changes["fingerprint"].as_str().map(str::to_owned));
            if after.as_deref() == Some(checkout.before.as_str()) {
                continue;
            }
            sink.emit(
                "foreign_checkout_modified",
                json!({"tool_call_id":call.id,"workspace_id":id,"repo":checkout.repo,"dir":checkout.dir,"holder":checkout.holder,"before":checkout.before,"after":after}),
            )
            .await
            .map_err(|e| IndeterminateError(format!("{} completed but recording foreign_checkout_modified failed: {e}", call.name)))?;
            modified.push(format!(
                "{} (dir {}){}, holding uncommitted changes of idle session {}",
                checkout.repo,
                checkout.dir,
                if after.is_none() { " could not be re-inspected and may have changed" } else { "" },
                checkout.holder
            ));
        }
        if !modified.is_empty() {
            let warning = format!(
                "WARNING: this {} changed another session's checkout: {}. Its uncommitted changes differ from before the call. Shell reaches every checkout of the shared workspace; never modify other checkouts from shell. Tell the user which checkout changed (inspect it with git status/diff and its repo); do not commit, discard or further edit those changes unless the user asks.",
                call.name,
                modified.join("; ")
            );
            match result.content.as_object_mut() {
                Some(content) => {
                    content.insert("warning".into(), warning.into());
                }
                None => result.content = json!({"result":result.content,"warning":warning}),
            }
        }
        self.finish(call, Some(id), result, sink).await
    }
    /// Verified directory of the resolved checkout for a mutating call. A checkout's
    /// working tree is shared by the workspace's sessions, so this session must hold
    /// its lease: a free lease is taken; another holder's lease transfers only when
    /// that tree is verified clean, else the call is refused naming the holder. On
    /// acquiring, the tree switches to this session's branch (or, without one, to the
    /// checkout's default branch). A holder's tree must stay on its own branch. The
    /// unpublished `app` checkout has no git state to prove clean, so its lease never
    /// transfers: it frees when the holder releases the workspace. Shell calls pass
    /// [`Self::shell_guard`] first.
    async fn leased_dir<'a>(
        &self,
        id: Uuid,
        context: &'a ToolContext,
        repo: Option<&str>,
        call: &ToolCall,
        cancel: &CancellationToken,
        sink: &dyn RemoteEvents,
    ) -> Result<(String, &'a Checkout)> {
        let checkout = resolve_checkout(repo, context)?;
        let holding = checkout.lease_session_id == Some(context.session_id);
        let Some(label) = checkout.repo.as_deref() else {
            if let Some(holder) = checkout.lease_session_id.filter(|_| !holding) {
                bail!(
                    "checkout {} has no git history, so its working tree cannot be verified clean, and session {holder} holds its working-tree lease; mutating tools are refused until that session releases the workspace (read tools still see the current tree)",
                    checkout.dir
                );
            }
            self.client.checkout_binding(id, checkout, None).await?;
            if !holding {
                self.dispatching(call, Some(id), cancel, sink).await?;
                sink.take_checkout_lease(id, checkout).await?;
            }
            return Ok((checkout.dir.clone(), checkout));
        };
        let tree = self.client.checkout_tree(id, checkout).await?;
        let clean = tree["clean"] == true;
        let current = tree["branch"].as_str();
        if !holding && !clean {
            match checkout.lease_session_id {
                Some(holder) if checkout.lease.as_ref().is_some_and(|lease| lease.holder == "unreconciled") => bail!(
                    "checkout {label} (dir {}) has uncommitted changes and is leased by {}",
                    checkout.dir,
                    busy_holder(checkout, holder)
                ),
                Some(holder) => bail!(
                    "checkout {label} (dir {}) has uncommitted changes from session {holder}, which holds its working-tree lease; mutating tools are refused while that session is active (once it is idle, repeating the call asks the user to take the changes over) or until it commits or discards them (read tools still see the current tree); {RELEASE_IN_STARKBOT}",
                    checkout.dir
                ),
                None => bail!(
                    "checkout {label} (dir {}) has uncommitted changes made outside any working-tree lease, which appeared after the user's adoption check; repeat the call to request the user's approval to adopt them (read tools see the current tree)",
                    checkout.dir
                ),
            }
        }
        let default = checkout
            .default_branch
            .clone()
            .or_else(|| safe_branch(&tree["default_branch"]));
        let foreign = |branch: &str| {
            branch.starts_with("starkbot/") && Some(branch) != checkout.branch.as_deref()
        };
        /// What taking (or keeping) the lease does to the shared tree first.
        enum Move {
            Stay,
            /// Check out this session's own branch.
            Own(String),
            /// Fresh base: fetch origin/<default> and detach there.
            Sync(String),
        }
        let unknown_default = || format!(
            "checkout {} is on {}, and its default branch is unknown; inspect it before mutating",
            checkout.dir,
            current.unwrap_or("a detached HEAD")
        );
        let action = match (holding, &checkout.branch) {
            // A holder whose own branch exists is put back on it from the default or
            // another session's branch (e.g. after an interrupted switch); any other
            // branch means the checkout was moved, which fails verification.
            (true, Some(own)) if current != Some(own.as_str()) => {
                if !current.is_some_and(|branch| foreign(branch) || Some(branch) == default.as_deref()) {
                    bail!(
                        "remote project verification failed: checkout {} is on {}, not this session's branch {own}",
                        checkout.dir,
                        current.unwrap_or("a detached HEAD")
                    );
                }
                Move::Own(own.clone())
            }
            (true, Some(_)) => Move::Stay,
            // A holder without its own branch keeps its tree (an adopted dirty tree keeps
            // its HEAD) unless that is clean on another session's branch: then its first
            // commit would carry their unmerged work, so it gets the fresh base.
            (true, None) if clean && current.is_some_and(foreign) => {
                Move::Sync(default.clone().with_context(unknown_default)?)
            }
            (true, None) => Move::Stay,
            // Taking a clean tree: a returning session continues on its own branch; any
            // other starts from the freshly fetched default branch, never from whatever
            // HEAD the previous holder left (its unmerged commits).
            (false, Some(own)) if current == Some(own.as_str()) => Move::Stay,
            (false, Some(own)) => Move::Own(own.clone()),
            (false, None) => Move::Sync(default.clone().with_context(unknown_default)?),
        };
        if let Move::Own(branch) = &action
            && !clean
        {
            bail!(
                "checkout {label} (dir {}) has uncommitted changes on {} and cannot be switched to {branch}; commit or discard them first",
                checkout.dir,
                current.unwrap_or("a detached HEAD")
            );
        }
        if holding && matches!(action, Move::Stay) {
            return Ok((checkout.dir.clone(), checkout));
        }
        self.dispatching(call, Some(id), cancel, sink).await?;
        if !holding {
            sink.take_checkout_lease(id, checkout).await?;
        }
        match action {
            Move::Stay => {}
            Move::Own(branch) => {
                // Verified clean just now and serialized by the lease: no work can be lost.
                self.client.switch_checkout(id, checkout, &branch).await.with_context(|| {
                    format!("this session now holds the working-tree lease of checkout {}, but switching it to {branch} failed and nothing was written; repeating the call retries the switch", checkout.dir)
                })?;
            }
            Move::Sync(base) => self.sync_base(id, checkout, current, &base, sink).await?,
        }
        Ok((checkout.dir.clone(), checkout))
    }
    /// Move a clean checkout this session now holds to the freshly fetched
    /// `origin/<base>` on a detached HEAD (its first commit names the session branch):
    /// switch to the local default branch, fast-forward it with Buildr's authenticated
    /// `pull`, then detach at `origin/<base>`. Any definite failure releases the lease
    /// again and refuses the call, so nothing is ever built on a stale base.
    async fn sync_base(
        &self,
        id: Uuid,
        checkout: &Checkout,
        current: Option<&str>,
        base: &str,
        sink: &dyn RemoteEvents,
    ) -> Result<()> {
        let label = checkout.label();
        let synced = async {
            if current != Some(base) {
                self.client.switch_checkout(id, checkout, base).await?;
            }
            let pulled = self
                .client
                .request("POST", &format!("/api/v1/workspaces/{id}/git"), Some(&json!({"op":"pull","branch":base,"repo":checkout.dir})))
                .await?;
            if pulled["exit_code"] != 0 {
                bail!(
                    "git pull exited {}: {}",
                    pulled["exit_code"],
                    pulled["output"].as_str().unwrap_or_default().chars().take(500).collect::<String>()
                );
            }
            self.client.sync_checkout_base(id, checkout, base).await
        }
        .await;
        let data = match synced {
            Ok(data) => data,
            // An interrupted pull may still be running: keep the lease and stay fenced.
            Err(error) if error.downcast_ref::<IndeterminateError>().is_some() => return Err(error),
            Err(error) => {
                sink.release_own_lease(id, checkout).await?;
                bail!(
                    "could not update {label} (dir {}) to origin/{base}; retry ({error}). Nothing was written and the checkout's lease was released",
                    checkout.dir
                );
            }
        };
        sink.checkout_synced(id, json!({
            "repo":label,"dir":checkout.dir,"base":format!("origin/{base}"),"sha":data["head"]["sha"],
            "previous":current,
            "message":format!("This session had no branch in {label}, so the checkout was moved to the freshly fetched origin/{base} (detached HEAD); your first commit creates your session branch from it."),
        })).await
    }
    /// Every workspace of the connected Buildr account (newest first, at most
    /// `MAX_LISTED_WORKSPACES`) with its checkouts, read from Buildr's records only: no
    /// workspace is attached, woken or provisioned. A workspace whose checkouts cannot be
    /// read carries `repos_error` instead of `repos`.
    async fn buildr_workspaces(&self, context: &ToolContext) -> Result<Value> {
        const MAX_LISTED_WORKSPACES: usize = 25;
        let listing = self.client.request("GET", "/api/v1/workspaces", None).await?;
        let all = listing.as_array().context("invalid Buildr workspaces response")?;
        let bot_workspace = context.bot_workspace.map(|id| id.to_string());
        let mut workspaces = Vec::new();
        for workspace in all.iter().take(MAX_LISTED_WORKSPACES) {
            let id = workspace["id"].as_str().context("invalid Buildr workspace id")?;
            let mut entry = json!({
                "id": id, "name": workspace["name"], "status": workspace["status"],
                "created_at": workspace["created_at"], "last_active_at": workspace["last_active_at"],
                "this_bot": bot_workspace.as_deref() == Some(id),
            });
            match self.client.request("GET", &format!("/api/v1/workspaces/{id}/repos"), None).await {
                Ok(repos) => {
                    let repos = repos.as_array().context("invalid Buildr workspace repos response")?;
                    entry["repos"] = repos.iter().map(|repo| json!({
                        "dir": repo["dir"], "repo": repo["repo_full_name"],
                        "branch": repo["branch"], "default": repo["is_default"],
                    })).collect();
                }
                Err(error) => entry["repos_error"] = json!(format!("{error:#}")),
            }
            workspaces.push(entry);
        }
        Ok(json!({
            "workspaces": workspaces, "total": all.len(),
            "truncated": all.len() > MAX_LISTED_WORKSPACES,
        }))
    }
    /// The read-only GitHub tools (`pull_requests`, `pull_request_read`, `issues`,
    /// `issue_read`, `ci_status`), answered by Buildr's installation-scoped routes with the
    /// GitHub App's installation token: no workspace, checkout or lease is involved.
    async fn github_read(&self, call: &ToolCall) -> Result<Value> {
        let failed = |what: String| {
            move |error: anyhow::Error| {
                let message = format!("could not read {what}: {error}");
                error.context(message)
            }
        };
        Ok(match call.name.as_str() {
            "pull_requests" => {
                let a: PullRequests = parse(call)?;
                let listing = self
                    .client
                    .pull_requests(&a.repo, a.state.as_deref(), a.head.as_deref(), a.base.as_deref(), a.page)
                    .await
                    .map_err(failed(format!("the pull requests of {}", a.repo)))?;
                github_listing(&a.repo, a.state.as_deref(), "pull_requests", &listing, |pr| {
                    json!({"number":pr["number"],"title":clip(&pr["title"], 300, &mut false),"state":pr["state"],"draft":pr["draft"],
                        "merged":pr["merged"],"author":pr["author"],"head":pr["head"]["ref"],"head_sha":pr["head"]["sha"],"base":pr["base"]["ref"],
                        "created_at":pr["created_at"],"updated_at":pr["updated_at"],"merged_at":pr["merged_at"],"url":pr["url"]})
                })?
            }
            "pull_request_read" => {
                let a: PullRequestRead = parse(call)?;
                let pr = self.client.pull_request(&a.repo, a.number).await.map_err(failed(format!("pull request {}#{}", a.repo, a.number)))?;
                pull_request_view(&a.repo, &pr)
            }
            "issues" => {
                let a: Issues = parse(call)?;
                let labels = a.labels.as_ref().map(|labels| labels.join(","));
                let listing = self
                    .client
                    .issues(&a.repo, a.state.as_deref(), labels.as_deref(), a.page)
                    .await
                    .map_err(failed(format!("the issues of {}", a.repo)))?;
                github_listing(&a.repo, a.state.as_deref(), "issues", &listing, |issue| {
                    json!({"number":issue["number"],"title":clip(&issue["title"], 300, &mut false),"state":issue["state"],"author":issue["author"],
                        "labels":issue["labels"],"comments":issue["comments"],"created_at":issue["created_at"],"updated_at":issue["updated_at"],"url":issue["url"]})
                })?
            }
            "issue_read" => {
                let a: PullRequestRead = parse(call)?;
                let issue = self.client.issue(&a.repo, a.number).await.map_err(failed(format!("issue {}#{}", a.repo, a.number)))?;
                issue_view(&a.repo, &issue)
            }
            "ci_status" => {
                let a: CiStatus = parse(call)?;
                let (git_ref, pull_request) = match (a.git_ref, a.pull_request) {
                    (Some(git_ref), None) => (git_ref, None),
                    (None, Some(number)) => {
                        // CI runs on the pull request's head commit.
                        let pr = self.client.pull_request(&a.repo, number).await.map_err(failed(format!("pull request {}#{number}", a.repo)))?;
                        let sha = pr["head"]["sha"]
                            .as_str()
                            .filter(|sha| !sha.is_empty())
                            .with_context(|| format!("Buildr returned pull request {}#{number} without a head SHA", a.repo))?
                            .to_owned();
                        let summary = json!({"number":number,"title":pr["title"],"state":pr["state"],"head_ref":pr["head"]["ref"],"head_sha":sha});
                        (sha, Some(summary))
                    }
                    _ => bail!("ci_status needs exactly one of ref (branch, tag or SHA) or pull_request (number)"),
                };
                let checks = self.client.checks(&a.repo, &git_ref).await.map_err(failed(format!("the CI status of {}@{git_ref}", a.repo)))?;
                ci_status_view(&a.repo, &checks, pull_request)?
            }
            name => bail!("{name} is not a GitHub read tool"),
        })
    }
    /// The permission `call` needs in its resolved `context`, used for the policy and
    /// exact-action approval decision. `workspace_create` attaching to the bot's existing
    /// workspace (decided by `context.bot_workspace`, never by arguments) provisions and
    /// wakes nothing, so it needs no more than a read; only creating one is Provision.
    /// A bot workspace Buildr reports deleted is only retired by the attach; the next
    /// `workspace_create` then sees none and needs Provision.
    pub fn permission_in(call: &ToolCall, context: &ToolContext) -> Result<Permission> {
        let permission = Self::permission(call)?;
        Ok(if call.name == "workspace_create" && context.bot_workspace.is_some() {
            Permission::Read
        } else {
            permission
        })
    }
    /// Validate the complete arguments *before* obtaining a policy decision.
    /// Shell is intentionally broad: code can use the workspace's network and secrets.
    pub fn permission(call: &ToolCall) -> Result<Permission> {
        Ok(match call.name.as_str() {
            "github_installations" | "repo_list" | "buildr_workspaces" => {
                let _: Empty = parse(call)?;
                Permission::Read
            }
            "publication_snapshot" => {
                let a: PublicationSnapshot = parse(call)?;
                repo_selector(Some(&a.repo))?;
                Permission::Read
            }
            "github_repos" => {
                let a: GithubRepos = parse(call)?;
                if let Some(query) = &a.query {
                    bounded(query, 200, "query")?;
                }
                Permission::Read
            }
            "repo_clone" => {
                let a: RepoClone = parse(call)?;
                if !valid_repo(&a.repo) {
                    bail!("repo must be a GitHub owner/name such as octocat/hello-world");
                }
                Permission::Write
            }
            "publish_repository" => {
                let a: PublishRepository = parse(call)?;
                repo_selector(Some(&a.repo))?;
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
            "read" => {
                let a: Read = parse(call)?;
                repo_selector(a.repo.as_deref())?;
                path(&a.path, true)?;
                if a.offset == 0 || a.offset > 10_000_000 || a.limit == 0 || a.limit > 1000 {
                    bail!("read offset/limit out of range");
                }
                Permission::Read
            }
            "glob" => {
                let a: Glob = parse(call)?;
                repo_selector(a.repo.as_deref())?;
                path(&a.pattern, false)?;
                if a.limit == 0 || a.limit > 1000 {
                    bail!("glob limit out of range");
                }
                Permission::Read
            }
            "grep" => {
                let a: Grep = parse(call)?;
                repo_selector(a.repo.as_deref())?;
                path(&a.path, true)?;
                bounded(&a.pattern, 1000, "pattern")?;
                if a.pattern.is_empty() || !a.literal || a.limit == 0 || a.limit > 200 {
                    bail!("grep requires a nonempty literal pattern and limit 1..200");
                }
                Permission::Read
            }
            "write" => {
                let a: Write = parse(call)?;
                repo_selector(a.repo.as_deref())?;
                path(&a.path, false)?;
                hash(&a.expected_sha256, true)?;
                bounded(&a.content, MAX_CONTENT, "content")?;
                Permission::Write
            }
            "edit" => {
                let a: Edit = parse(call)?;
                repo_selector(a.repo.as_deref())?;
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
                repo_selector(a.repo.as_deref())?;
                command(&a.cmd)?;
                crate::env::check_names(&a.secrets)?;
                Permission::Shell
            }
            "build" | "test" => {
                let a: BuildCommand = parse(call)?;
                repo_selector(a.repo.as_deref())?;
                command(&a.cmd)?;
                crate::env::check_names(&a.secrets)?;
                if a.timeout_secs
                    .is_some_and(|seconds| seconds == 0 || seconds > 86400)
                {
                    bail!("timeout_secs must be 1..86400 and within the Buildr plan limit");
                }
                Permission::Shell
            }
            "git" => {
                let a: Git = parse(call)?;
                repo_selector(a.repo.as_deref())?;
                if let Some(m) = &a.message {
                    bounded(m, 4000, "message")?;
                }
                if let Some(branch) = &a.branch {
                    bounded(branch, 255, "branch")?;
                    if branch.starts_with('-') || branch.chars().any(char::is_whitespace) {
                        bail!("unsafe git branch");
                    }
                }
                if a.limit.is_some() && a.op != "log" {
                    bail!("limit applies only to git log");
                }
                if a.rev.is_some() && a.op != "show" {
                    bail!("rev applies only to git show");
                }
                match a.op.as_str() {
                    "status" | "diff" | "log" | "show" => {
                        if a.message.is_some() || a.branch.is_some() {
                            bail!("read-only git operation does not accept message/branch");
                        }
                        if a.limit.is_some_and(|limit| limit == 0 || limit > 50) {
                            bail!("git log limit must be 1..50");
                        }
                        if a.rev.as_deref().is_some_and(|rev| {
                            rev.is_empty()
                                || rev.len() > 200
                                || rev.starts_with('-')
                                || !rev.bytes().all(|b| b.is_ascii_alphanumeric() || b"._/~^@-".contains(&b))
                        }) {
                            bail!("rev must be a commit, branch, tag or relative revision such as HEAD~1");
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
            "pull_request" => {
                let a: PullRequest = parse(call)?;
                repo_selector(Some(&a.repo))?;
                bounded(&a.title, 256, "title")?;
                if a.title.trim().is_empty() || a.title.contains(['\n', '\r']) {
                    bail!("pull_request needs a one-line title");
                }
                if let Some(body) = &a.body {
                    bounded(body, 65_536, "body")?;
                }
                if a.base.as_deref().is_some_and(|base| safe_branch(&json!(base)).is_none()) {
                    bail!("base must be a branch name");
                }
                // Creates a public artifact on GitHub, like push.
                Permission::Publish
            }
            // GitHub reads through Buildr's installation-scoped routes: no workspace,
            // checkout or lease.
            "pull_request_read" | "issue_read" => {
                let a: PullRequestRead = parse(call)?;
                pull_request_ref(&a.repo, a.number)?;
                Permission::Read
            }
            "pull_requests" => {
                let a: PullRequests = parse(call)?;
                github_repo(&a.repo)?;
                listing_filters(a.state.as_deref(), a.page)?;
                for (value, field) in [(&a.head, "head"), (&a.base, "base")] {
                    if let Some(value) = value {
                        github_ref(value, field)?;
                    }
                }
                Permission::Read
            }
            "issues" => {
                let a: Issues = parse(call)?;
                github_repo(&a.repo)?;
                listing_filters(a.state.as_deref(), a.page)?;
                let labels = a.labels.as_deref().unwrap_or_default();
                if labels.len() > 10 || labels.iter().any(|label| label.trim().is_empty() || label.len() > 100 || label.contains([',', '\0'])) {
                    bail!("labels must be at most 10 label names, each non-empty and without commas");
                }
                Permission::Read
            }
            "ci_status" => {
                let a: CiStatus = parse(call)?;
                github_repo(&a.repo)?;
                match (&a.git_ref, a.pull_request) {
                    (Some(git_ref), None) => github_ref(git_ref, "ref")?,
                    (None, Some(number)) => pull_request_ref(&a.repo, number)?,
                    _ => bail!("ci_status needs exactly one of ref (branch, tag or SHA) or pull_request (number)"),
                }
                Permission::Read
            }
            "pull_request_review" => {
                let a: PullRequestReview = parse(call)?;
                pull_request_ref(&a.repo, a.number)?;
                bounded(&a.body, 65_536, "body")?;
                if a.body.trim().is_empty() {
                    bail!("pull_request_review needs a body summarizing the review and what was verified");
                }
                let comments = a.comments.as_deref().unwrap_or_default();
                if comments.len() > 30 {
                    bail!("at most 30 inline review comments");
                }
                for comment in comments {
                    path(&comment.path, false)?;
                    if comment.line == 0 || comment.line > 10_000_000 {
                        bail!("inline comment line must be a line number of the file's new version");
                    }
                    bounded(&comment.body, 65_536, "comment body")?;
                    if comment.body.trim().is_empty() {
                        bail!("inline comment on {}:{} needs a body", comment.path, comment.line);
                    }
                }
                // Posts a public review on GitHub, like pull_request.
                Permission::Publish
            }
            "serve" => {
                let a: Serve = parse(call)?;
                repo_selector(a.repo.as_deref())?;
                command(&a.cmd)?;
                crate::env::check_names(&a.secrets)?;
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
                look(&a.preset, &a.selectors, &a.wait)?;
                if a.wait.as_ref().is_some_and(|w| w.get("ms").is_some()) {
                    bail!("render wait supports only load, idle, or selector");
                }
                Permission::Write
            }
            "browser" => {
                let a: Browser = parse(call)?;
                look(&a.preset, &a.selectors, &a.wait)?;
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

    /// Runs one tool call. `env` holds the decrypted secrets of a shell call's `secrets`
    /// (exactly those names, or empty); it reaches Buildr only in the request body.
    pub async fn execute(
        &self,
        call: &ToolCall,
        context: &ToolContext,
        env: &SecretEnv,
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
                let watched: Option<Vec<Watched>> = serde_json::from_value(saved["foreign"].clone())
                    .context("invalid watched checkouts in the detached checkpoint")?;
                return self.poll(call, id, job, &watched.unwrap_or_default(), cancel, sink).await;
            }
            if saved["phase"] == "reconciling" && matches!(call.name.as_str(), "write" | "edit") {
                let id = context
                    .workspace_id
                    .context("workspace binding missing on reconciliation recovery")?;
                if saved["workspace_id"] != json!(id) || saved["kind"] != call.name {
                    bail!("reconciliation checkpoint binding mismatch");
                }
                let mut state = saved.clone();
                let repo = call.arguments.get("repo").and_then(Value::as_str);
                return match self.target_dir(id, context, repo).await {
                    Ok((dir, checkout)) => {
                        // Only this session's working-tree lease permits the remaining retry.
                        if checkout.lease_session_id != Some(context.session_id) {
                            state["may_retry"] = json!(false);
                        }
                        self.reconcile_file(call, id, &dir, state, cancel, sink).await
                    }
                    Err(error) => {
                        let message = format!("{}, and its checkout could not be verified to read the file back ({error}). Its state is unknown: read the file again before any further change.", Self::unconfirmed(call, &state));
                        self.finish(call, Some(id), Self::unconfirmed_error(message, None), sink).await
                    }
                };
            }
            return Err(IndeterminateError(format!(
                "{} was dispatching when execution stopped",
                call.name
            ))
            .into());
        }
        // A fresh dispatch carries exactly the secrets the call names, resolved and
        // approved by the runtime; the recoveries above never need them.
        if !requested_secrets(call).iter().map(String::as_str).eq(env.names()) {
            bail!("the secrets supplied for this call differ from the ones it requests; nothing was dispatched");
        }
        if cancel.is_cancelled() {
            return Ok(cancelled(None));
        }
        if call.name == "github_installations" {
            let installations = self.client.request("GET", "/api/v1/github/installations", None).await?;
            return self.finish(call, context.workspace_id, ToolResult::success(installations), sink).await;
        }
        if call.name == "github_repos" {
            let a: GithubRepos = parse(call)?;
            let listing = self.client.request("GET", "/api/v1/github/repos", None).await?;
            let result = github_repos(&listing, a.query.as_deref())?;
            return self.finish(call, context.workspace_id, ToolResult::success(result), sink).await;
        }
        if call.name == "buildr_workspaces" {
            let result = self.buildr_workspaces(context).await?;
            return self.finish(call, context.workspace_id, ToolResult::success(result), sink).await;
        }
        if matches!(call.name.as_str(), "pull_requests" | "pull_request_read" | "issues" | "issue_read" | "ci_status") {
            let result = self.github_read(call).await?;
            return self.finish(call, context.workspace_id, ToolResult::success(result), sink).await;
        }
        if call.name == "repo_list" {
            let mut result = json!({
                "workspace_id":context.workspace_id,"session_id":context.session_id,
                "checkouts":context.checkouts,
            });
            if let Some(guidance) = lease_guidance(&context.checkouts) {
                result["message"] = guidance.into();
            }
            return self.finish(call, context.workspace_id, ToolResult::success(result), sink).await;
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
            if let Some(id) = context.bot_workspace {
                // Ownership by this run's pinned Buildr connection is verified first.
                let workspace = self.client.workspace_record(id).await?;
                if workspace["status"] != "deleted" {
                    return self.attach(call, id, workspace, context, cancel, sink).await;
                }
                sink.retire_bot_workspace(id).await?;
                // Retiring forgets a workspace Buildr already deleted; it provisions nothing.
                // The next workspace_create sees no bot workspace and needs Provision.
                bail!("the bot's workspace {id} was deleted in Buildr and is now retired; call workspace_create again to provision a new one (provisioning needs its own authorization or approval)");
            }
            // No reusable bot workspace (or only a stale one): create one; the binding
            // records it as the bot's workspace with its own `app` checkout.
            self.dispatching(call, None, cancel, sink).await?;
            let a: Create = parse(call)?;
            let request = json!({"name":a.name});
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
        let id = bound_workspace(context)?;
        let base = format!("/api/v1/workspaces/{id}");
        // Workspace IDs and repository selectors never come from model arguments.
        let mutating = permission != Permission::Read;
        if mutating {
            self.dispatching(call, Some(id), cancel, sink).await?;
        }
        // Idle holders' dirty checkouts a shell call may reach, compared after it ran.
        let mut watched = Vec::new();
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
            "repo_clone" => {
                let a: RepoClone = parse(call)?;
                if let Some(checkout) = context.checkouts.iter().find(|c| {
                    c.repo.as_deref().is_some_and(|repo| repo.eq_ignore_ascii_case(&a.repo))
                }) {
                    // Possibly cloned by another session of this workspace: nothing is recorded.
                    let inspected = self.client.checkout_binding(id, checkout, None).await?;
                    return self.finish(call, Some(id), ToolResult::success(json!({
                        "already_cloned":true,"workspace_id":id,"repo":checkout.repo,"dir":checkout.dir,
                        "branch":checkout.branch,"lease_session_id":checkout.lease_session_id,"head":inspected["head"],
                        "message":"Checkout origin verified; preserved the existing (workspace-shared) checkout and all uncommitted changes."
                    })), sink).await;
                }
                let workspace = self.client.owned_workspace(id).await?;
                if workspace["status"] != "ready" {
                    bail!(
                        "workspace is not ready (status: {}); call workspace_status or workspace_wake first",
                        workspace["status"].as_str().unwrap_or("unknown")
                    );
                }
                let entries = self.client.workspace_repos(id).await?;
                if entries.iter().any(|entry| {
                    entry["repo_full_name"]
                        .as_str()
                        .is_some_and(|name| name.eq_ignore_ascii_case(&a.repo))
                }) {
                    // Possibly an earlier clone whose outcome was never recorded.
                    bail!(
                        "{} is present in this workspace but was never recorded by a successful repo_clone; an earlier clone may be unresolved. Inspect it externally; it will not be cloned again.",
                        a.repo
                    );
                }
                if entries.len() >= 10 {
                    bail!("this workspace already holds 10 repositories, Buildr's maximum");
                }
                let dir = checkout_dir(&a.repo, &entries, &context.checkouts)?;
                self.dispatching(call, Some(id), cancel, sink).await?;
                let cloned = self
                    .client
                    .request(
                        "POST",
                        &format!("{base}/clone"),
                        Some(&json!({"repo_full_name":a.repo,"dir":dir,"replace":false})),
                    )
                    .await?;
                if cloned["exit_code"] != 0 {
                    let result = ToolResult {
                        content: bounded_value(cloned),
                        is_error: true,
                        remote_job_id: None,
                        disposition: None,
                    };
                    return self.finish(call, Some(id), result, sink).await;
                }
                // The clone, its origin verification and the authority record are one
                // journaled effect. Any interruption stays fenced; never reclone.
                let mut checkout = Checkout {
                    repo: Some(a.repo.clone()),
                    dir: dir.clone(),
                    branch: None,
                    default_branch: None,
                    lease_session_id: None,
                    lease: None,
                };
                let recorded = async {
                    let inspected = self.client.checkout_binding(id, &checkout, None).await?;
                    // The fresh clone's branch is the default branch for lease holders
                    // without their own session branch.
                    checkout.default_branch = safe_branch(&inspected["branch"]);
                    sink.record_checkout(id, &checkout).await?;
                    Ok::<Value, anyhow::Error>(inspected)
                }
                .await
                .map_err(|error| IndeterminateError(format!(
                    "workspace {id} cloned {} into {dir}, but the checkout was not verified and durably recorded: {error}; inspect this checkout, do not clone again",
                    a.repo
                )))?;
                return self.finish(call, Some(id), ToolResult::success(json!({
                    "workspace_id":id,"repo":checkout.repo,"dir":checkout.dir,"head":recorded["head"],
                    "message":"Cloned and verified. Pass repo to file, shell and git tools. Read-only work needs no branch; the first commit creates the session branch."
                })), sink).await;
            }
            "read" | "glob" | "grep" | "write" | "edit" | "publication_snapshot" => {
                let repo = call.arguments.get("repo").and_then(Value::as_str);
                let (dir, checkout) = if mutating {
                    self.leased_dir(id, context, repo, call, cancel, sink).await?
                } else {
                    self.target_dir(id, context, repo).await?
                };
                if call.name == "publication_snapshot" && checkout.repo.is_some() {
                    bail!(
                        "checkout {} already has a remote; publication_snapshot inspects only the workspace's unpublished app checkout",
                        checkout.label()
                    );
                }
                let cmd = helper_command(&dir, &call.name, &Self::file_arguments(call))?;
                if mutating {
                    self.dispatching_in(call, Some(id), Some(&dir), cancel, sink).await?;
                }
                let result = match self.file_helper(id, &dir, &cmd, mutating).await {
                    // A write/edit whose outcome Buildr did not confirm is verified by
                    // reading the file back instead of staying indeterminate.
                    Err(error) if matches!(call.name.as_str(), "write" | "edit") => {
                        let unknown = error.downcast::<IndeterminateError>()?;
                        let state = json!({"tool_call_id":call.id,"workspace_id":id,"dir":dir,"kind":call.name,"phase":"reconciling","may_retry":true,"cause":unknown.0});
                        return self.reconcile_file(call, id, &dir, state, cancel, sink).await;
                    }
                    result => result?,
                };
                return self.finish(call, Some(id), result, sink).await;
            }
            "bash" => {
                let a: Command = parse(call)?;
                watched = self.shell_guard(id, context, a.repo.as_deref(), call, sink).await?;
                let (dir, _) = self.leased_dir(id, context, a.repo.as_deref(), call, cancel, sink).await?;
                self.dispatching(call, Some(id), cancel, sink).await?;
                self.client
                    .request(
                        "POST",
                        &format!("{base}/exec"),
                        Some(&with_env(json!({"cmd":a.cmd,"repo":dir}), env)),
                    )
                    .await?
            }
            "build" | "test" => {
                let a: BuildCommand = parse(call)?;
                watched = self.shell_guard(id, context, a.repo.as_deref(), call, sink).await?;
                let (dir, _) = self.leased_dir(id, context, a.repo.as_deref(), call, cancel, sink).await?;
                self.dispatching(call, Some(id), cancel, sink).await?;
                let mut request = with_env(json!({"cmd":a.cmd,"repo":dir,"wait_secs":0}), env);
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
                sink.checkpoint(json!({"tool_call_id":call.id,"workspace_id":id,"job_id":job,"kind":call.name,"deadline_at":run["deadline_at"],"phase":"polling","foreign":watched})).await.map_err(|e| IndeterminateError(format!("job {job} launched but checkpoint failed: {e}")))?;
                sink.emit(
                    "remote_job",
                    json!({"workspace_id":id,"job_id":job,"kind":call.name}),
                )
                .await?;
                return self.poll(call, id, job, &watched, cancel, sink).await;
            }
            "git" => {
                let a: Git = parse(call)?;
                let target = resolve_checkout(a.repo.as_deref(), context)?;
                if target.repo.is_none() {
                    return self
                        .finish(
                            call,
                            Some(id),
                            ToolResult::error(format!(
                                "Checkout {} has no git history until it is published (publication_snapshot, then publish_repository); use file tools there, or pass repo for a cloned checkout.",
                                target.dir
                            )),
                            sink,
                        )
                        .await;
                }
                if matches!(a.op.as_str(), "status" | "diff" | "log" | "show") {
                    // Read operations never create or switch branches, nor take the lease.
                    let (dir, _) = self.target_dir(id, context, a.repo.as_deref()).await?;
                    let cmd = safe_git_read(&a.op, a.limit, a.rev.as_deref());
                    self.client
                        .request_with_effect(
                            "POST",
                            &format!("{base}/exec"),
                            Some(&json!({"cmd":cmd,"repo":dir})),
                            false,
                        )
                        .await?
                } else {
                    let branch = format!("starkbot/{}", context.session_id);
                    if a.branch.as_deref().is_some_and(|requested| requested != branch) {
                        bail!("git operation must use this session's branch {branch}");
                    }
                    if target.branch.is_none() && a.op != "commit" {
                        bail!(
                            "git {} needs this checkout's session branch, which its first commit creates; commit first",
                            a.op
                        );
                    }
                    // commit/pull change the shared tree; push runs in it too.
                    let (dir, checkout) = self.leased_dir(id, context, a.repo.as_deref(), call, cancel, sink).await?;
                    let mut created = false;
                    if checkout.branch.is_none() {
                        // Lazily create the session branch: the first commit is the
                        // first write to history. Already journaled as dispatching.
                        self.client
                            .inspect_project(id, &dir, checkout.repo.as_deref(), Some(&branch), true)
                            .await?;
                        let recorded = Checkout { branch: Some(branch.clone()), ..checkout.clone() };
                        sink.record_checkout_branch(id, &recorded).await.map_err(|error| {
                            IndeterminateError(format!(
                                "session branch {branch} was created in {dir} but not durably recorded: {error}; inspect the checkout, do not repeat this commit"
                            ))
                        })?;
                        created = true;
                    } else {
                        self.dispatching(call, Some(id), cancel, sink).await?;
                    }
                    let mut value = self.client.request("POST", &format!("{base}/git"), Some(&json!({"op":a.op,"message":a.message,"branch":branch,"repo":dir}))).await?;
                    if let Some(object) = value.as_object_mut() {
                        object.insert("branch".into(), json!(branch));
                        object.insert("branch_created".into(), json!(created));
                    }
                    value
                }
            }
            "pull_request" => {
                let a: PullRequest = parse(call)?;
                let target = resolve_checkout(Some(&a.repo), context)?;
                let label = target.label().to_owned();
                if target.repo.is_none() {
                    bail!("checkout {} has no GitHub remote; publish it (publication_snapshot, then publish_repository) before proposing changes", target.dir);
                }
                // `head` is never caller-supplied: only this session's own branch is proposed.
                let branch = format!("starkbot/{}", context.session_id);
                if target.branch.is_none() {
                    bail!("this session has no branch {branch} on {label} yet: commit and git push first, then call pull_request");
                }
                // The origin and push checks need a running workspace. A hibernated one
                // cannot have changed since its last push, its checkout record is
                // authoritative, and Buildr opens the pull request from the pushed branch
                // without the workspace (GitHub refuses an unpushed one), so both checks are
                // skipped rather than waking billed compute.
                let not_running = |error: &anyhow::Error| {
                    error.downcast_ref::<crate::RemoteError>().is_some_and(|refused| refused.status == 400 && refused.message.contains("not ready"))
                };
                let dir = match self.target_dir(id, context, Some(&a.repo)).await {
                    Ok((dir, _)) => Some(dir),
                    Err(error) if not_running(&error) => None,
                    Err(error) => return Err(error),
                };
                let checked = match &dir {
                    Some(dir) => match self
                        .client
                        .request_with_effect("POST", &format!("{base}/exec"), Some(&json!({"cmd":push_state(&branch),"repo":dir})), false)
                        .await
                    {
                        Ok(checked) => Some(checked),
                        Err(error) if not_running(&error) => None,
                        Err(error) => return Err(error),
                    },
                    None => None,
                };
                if let Some(checked) = &checked {
                    let state = checked["output"]
                        .as_str()
                        .and_then(|output| output.lines().rev().find_map(|line| line.trim().strip_prefix("__STARKBOT_UNPUSHED__")))
                        .map(str::to_owned);
                    match state.as_deref() {
                        Some("0") => {}
                        Some("never") => bail!("branch {branch} of {label} was never pushed: commit and git push first, then call pull_request"),
                        Some(count) if count.parse::<u64>().is_ok() => bail!(
                            "{count} commit(s) on {branch} of {label} are not pushed yet: git push first, then call pull_request"
                        ),
                        _ => bail!("could not verify that {branch} of {label} is pushed; inspect it with git status/log"),
                    }
                }
                // Journaled as dispatching above. Buildr returns the existing open pull request
                // for the same head and base (`created: false`), so an uncertain outcome is
                // settled by re-issuing the same request once, re-authorized first.
                let (request, sent_base) = pull_request_request(&a, target, &branch);
                let path = format!("{base}/pull-request");
                let (pr, uncertain) = match self.client.request_refusable("POST", &path, &request).await {
                    Err(error) if error.downcast_ref::<IndeterminateError>().is_some() => {
                        let first = error.downcast::<IndeterminateError>()?.0;
                        // The fence, authority and cancellation are checked again before
                        // the re-issue; if they no longer hold, the first outcome stays unknown.
                        if let Err(error) = self.dispatching(call, Some(id), cancel, sink).await {
                            return Err(IndeterminateError(format!("{first}; the request was not re-issued: {error}")).into());
                        }
                        match self.client.request_refusable("POST", &path, &request).await {
                            Ok(pr) => (pr, Some(first)),
                            Err(second) => match second.downcast_ref::<crate::RemoteError>() {
                                Some(refused) => return self.finish(call, Some(id), pull_request_refused(refused, Some(&first)), sink).await,
                                None => return Err(IndeterminateError(match second.downcast_ref::<IndeterminateError>() {
                                    Some(again) => format!("{first}; re-issuing the same request was uncertain too: {}", again.0),
                                    None => format!("{first}; re-issuing the same request failed: {second}"),
                                }).into()),
                            },
                        }
                    }
                    Ok(pr) => (pr, None),
                    Err(error) => match error.downcast_ref::<crate::RemoteError>() {
                        Some(refused) => return self.finish(call, Some(id), pull_request_refused(refused, None), sink).await,
                        None => return Err(error),
                    },
                };
                let mut result = pull_request_result(&pr, &label, &branch, sent_base.as_deref(), uncertain.as_deref(), false);
                if checked.is_none() {
                    result["local_check"] = json!(format!("skipped: the workspace is not running (hibernated), so local commits were not inspected; the pull request proposes what is pushed to {branch}"));
                }
                result
            }
            "pull_request_review" => {
                let a: PullRequestReview = parse(call)?;
                let comments = a.comments.unwrap_or_default();
                // Journaled as dispatching above. A review is not idempotent upstream, so
                // an indeterminate outcome pauses the run instead of posting it twice.
                let request = json!({"repo":a.repo,"number":a.number,"body":a.body,"comments":comments});
                let review = match self.client.review_pull_request(id, &request).await {
                    Ok(review) => review,
                    Err(error) => match error.downcast_ref::<crate::RemoteError>() {
                        // Buildr's validation (e.g. a line outside the diff, named as
                        // path:line) or GitHub's refusal: nothing was posted.
                        Some(refused) => {
                            let result = ToolResult {
                                content: json!({"error":format!("Buildr/GitHub refused the review of {}#{} (HTTP {}): {}; nothing was posted", a.repo, a.number, refused.status, refused.message),"status":refused.status}),
                                is_error: true,
                                remote_job_id: None,
                                disposition: None,
                            };
                            return self.finish(call, Some(id), result, sink).await;
                        }
                        None => return Err(error),
                    },
                };
                json!({
                    "id":review["id"],"url":review["url"],"repo":a.repo,"number":a.number,"inline_comments":comments.len(),
                    "message":"Review posted as a comment (it neither approves nor requests changes).",
                })
            }
            "serve" => {
                let a: Serve = parse(call)?;
                watched = self.shell_guard(id, context, a.repo.as_deref(), call, sink).await?;
                let (dir, _) = self.leased_dir(id, context, a.repo.as_deref(), call, cancel, sink).await?;
                self.dispatching(call, Some(id), cancel, sink).await?;
                self.client.request("POST", &format!("{base}/serve"), Some(&with_env(json!({"cmd":a.cmd,"port":a.port,"ready_timeout_secs":a.ready_timeout_secs,"repo":dir}), env))).await?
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
        self.finish_shell(
            call,
            id,
            ToolResult {
                content: bounded_value(value),
                is_error,
                remote_job_id: None,
                disposition: None,
            },
            &watched,
            sink,
        )
        .await
    }

    /// Attach an Agent Chat session to its bot's existing workspace: no new compute and
    /// no wake, so it needs no provisioning authority. A hibernated workspace is reported
    /// as such; waking it stays `workspace_wake`'s own Provision decision.
    async fn attach(
        &self,
        call: &ToolCall,
        id: Uuid,
        workspace: Value,
        context: &ToolContext,
        cancel: &CancellationToken,
        sink: &dyn RemoteEvents,
    ) -> Result<ToolResult> {
        self.dispatching(call, Some(id), cancel, sink).await?;
        let next = if workspace["status"] == "hibernated" {
            "It is hibernated: call workspace_wake (provisioning authority) before using it, then poll workspace_status until ready"
        } else {
            "Poll workspace_status until ready"
        };
        let checkouts = if context.workspace_id == Some(id) {
            context.checkouts.clone()
        } else {
            sink.attach_workspace(id).await?
        };
        let result = json!({
            "attached":true,"workspace_id":id,"status":workspace["status"],
            "workspace":bounded_value(workspace),"checkouts":checkouts,
            "message":format!("Attached to this bot's persistent workspace; no new compute was provisioned. Its checkouts are shared with the bot's other sessions: read them freely (pass repo); mutating a checkout takes its working-tree lease (lease.holder shows whether another session holding one is active, unreconciled or idle). The app checkout is the workspace's own directory (no remote until publish_repository). {next}; repo_clone only repositories not listed here.{}", lease_guidance(&checkouts).map(|guidance| format!(" {guidance}")).unwrap_or_default())
        });
        self.finish(call, Some(id), ToolResult::success(result), sink).await
    }
    async fn dispatching(
        &self,
        call: &ToolCall,
        id: Option<Uuid>,
        cancel: &CancellationToken,
        sink: &dyn RemoteEvents,
    ) -> Result<()> {
        self.dispatching_in(call, id, None, cancel, sink).await
    }
    /// The `dispatching` checkpoint, naming the checkout `dir` a file tool acts in so an
    /// unresolved `write`/`edit` can later be read back in exactly that checkout.
    async fn dispatching_in(
        &self,
        call: &ToolCall,
        id: Option<Uuid>,
        dir: Option<&str>,
        cancel: &CancellationToken,
        sink: &dyn RemoteEvents,
    ) -> Result<()> {
        if cancel.is_cancelled() {
            bail!("cancelled before remote dispatch; no remote operation started");
        }
        let mut state = json!({"tool_call_id":call.id,"workspace_id":id,"kind":call.name,"phase":"dispatching"});
        if let Some(dir) = dir {
            state["dir"] = json!(dir);
        }
        sink.checkpoint(state).await?;
        if cancel.is_cancelled() {
            bail!("cancelled before remote dispatch; no remote operation started");
        }
        Ok(())
    }
    /// Settle a `pull_request` left unresolved by a paused or ended run of session
    /// `session_id` by re-issuing exactly its request once in `checkout` (the recorded
    /// checkout it named, verified against Buildr's records without a workspace exec, so
    /// a hibernated workspace is not woken) of workspace `id`: Buildr returns the open
    /// pull request for the same head and base instead of opening a duplicate. A
    /// definite refusal is an error result; an uncertain answer stays an
    /// [`IndeterminateError`]. It is a remote effect: the caller authorizes it.
    pub async fn reissue_pull_request(&self, id: Uuid, checkout: &Checkout, session_id: Uuid, call: &ToolCall) -> Result<ToolResult> {
        if call.name != "pull_request" {
            bail!("only pull_request is settled by re-issuing it");
        }
        Self::permission(call)?;
        let a: PullRequest = parse(call)?;
        let label = checkout.repo.as_deref().context("the checkout this pull_request named has no GitHub remote")?;
        let branch = format!("starkbot/{session_id}");
        self.client.checkout_present(id, checkout).await?;
        let (request, base) = pull_request_request(&a, checkout, &branch);
        let uncertain = "its run paused before Buildr confirmed it";
        match self.client.request_refusable("POST", &format!("/api/v1/workspaces/{id}/pull-request"), &request).await {
            Ok(pr) => Ok(ToolResult::success(pull_request_result(&pr, label, &branch, base.as_deref(), Some(uncertain), true))),
            Err(error) => match error.downcast_ref::<crate::RemoteError>() {
                Some(refused) => Ok(pull_request_refused(refused, Some(uncertain))),
                None => Err(error),
            },
        }
    }
    /// Read-only state of the file a `write`/`edit` `call` targets in `checkout` of
    /// workspace `id` (origin verified first): `state` is `applied`, `unapplied` (the
    /// original it expected) or `unknown`, with the file's `sha256`. Settles a mutation
    /// left unresolved by a run that has ended; nothing is dispatched.
    pub async fn file_state(&self, id: Uuid, checkout: &Checkout, call: &ToolCall) -> Result<Value> {
        if !matches!(call.name.as_str(), "write" | "edit") {
            bail!("only write and edit can be settled by reading the file back");
        }
        Self::permission(call)?;
        self.client.checkout_binding(id, checkout, None).await?;
        self.mutation_state(id, &checkout.dir, call).await
    }
    /// Owner-verified Buildr record of workspace `id`, status included (e.g. `hibernated`).
    pub async fn workspace_status(&self, id: Uuid) -> Result<Value> {
        self.client.workspace_status(id).await
    }
    async fn finish(
        &self,
        call: &ToolCall,
        id: Option<Uuid>,
        result: ToolResult,
        sink: &dyn RemoteEvents,
    ) -> Result<ToolResult> {
        let mut result = result;
        if let Some(synced) = sink.synced_note()
            && let Some(object) = result.content.as_object_mut()
        {
            object.insert("checkout_synced".into(), synced);
        }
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
    /// A file tool's helper arguments: the call's arguments without the `repo` selector.
    fn file_arguments(call: &ToolCall) -> Value {
        let mut arguments = call.arguments.clone();
        if let Some(object) = arguments.as_object_mut() {
            object.remove("repo");
        }
        arguments
    }
    /// Run one file-tool helper command in `dir` and map its framed result. A malformed
    /// response is indeterminate: a mutation may have run.
    async fn file_helper(&self, id: Uuid, dir: &str, cmd: &str, mutating: bool) -> Result<ToolResult> {
        let response = self
            .client
            .request_with_effect(
                "POST",
                &format!("/api/v1/workspaces/{id}/exec"),
                Some(&json!({"cmd":cmd,"repo":dir})),
                mutating,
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
            Err(_) if response["exit_code"] != 0 => return Ok(ToolResult::error(format!("remote Python helper failed; system /usr/bin/python3 is required: {}", output.chars().take(1000).collect::<String>()))),
            Err(_) => return Err(IndeterminateError("workspace helper output was invalid after execution".into()).into()),
        };
        let success = result["ok"] == true && response["exit_code"] == 0;
        Ok(ToolResult {
            content: if success {
                result["data"].clone()
            } else {
                result
            },
            is_error: !success,
            remote_job_id: None,
            disposition: None,
        })
    }
    /// Reconcile a `write`/`edit` whose dispatch outcome Buildr did not confirm (e.g. a
    /// 502 after the exec was sent) by reading the file back, never by pausing the run.
    /// The helper's compare-and-swap (`expected_sha256`) and file lock make the read-back
    /// decisive: the file holds the mutation's result (success, nothing repeated), still
    /// holds the original it expected (dispatched once more, then read back again), or
    /// neither (an error result telling the model to re-read the file). `state` is the
    /// durable `reconciling` checkpoint: an interruption resumes verification, never a
    /// blind replay; `may_retry` makes the single retry durable, and the retry's
    /// checkpoint re-checks dispatch authority like any effect. Only the session holding
    /// the checkout's working-tree lease gets here with `may_retry`, so no other writer races it.
    async fn reconcile_file(
        &self,
        call: &ToolCall,
        id: Uuid,
        dir: &str,
        mut state: Value,
        cancel: &CancellationToken,
        sink: &dyn RemoteEvents,
    ) -> Result<ToolResult> {
        let unconfirmed = Self::unconfirmed(call, &state);
        // The read-back is no effect, even when resuming after the retry's checkpoint.
        if let Some(object) = state.as_object_mut() {
            object.remove("effect");
        }
        sink.checkpoint(state.clone()).await.map_err(|e| {
            IndeterminateError(format!("{unconfirmed}, and its reconciliation checkpoint failed: {e}"))
        })?;
        let name = call.name.as_str();
        let mut retried = false;
        loop {
            let observed = match self.mutation_state(id, dir, call).await {
                Ok(observed) => observed,
                Err(error) => {
                    let message = format!("{unconfirmed}, and reading the file back failed ({error}). Its state is unknown: read the file again before any further change.");
                    return self.finish(call, Some(id), Self::unconfirmed_error(message, None), sink).await;
                }
            };
            let sha = observed["sha256"].as_str().unwrap_or("missing");
            let message = match observed["state"].as_str() {
                Some("applied") => {
                    let mut content = observed.clone();
                    content["message"] = json!(if retried {
                        format!("{unconfirmed}; the file still held the original it expected, so the {name} was dispatched once more, and reading the file back shows it applied.")
                    } else {
                        format!("{unconfirmed}; reading the file back shows it applied, so it was not repeated.")
                    });
                    return self.finish(call, Some(id), ToolResult::success(content), sink).await;
                }
                Some("unapplied") if state["may_retry"] == true => {
                    if cancel.is_cancelled() {
                        format!("{unconfirmed}; the file still holds the original it expected (sha256 {sha}), and the run was cancelled before a retry: the {name} is not applied.")
                    } else {
                        state["may_retry"] = json!(false);
                        state["effect"] = json!(true);
                        match sink.checkpoint(state.clone()).await {
                            Err(error) => format!("{unconfirmed}; the file still holds the original it expected (sha256 {sha}), but the retry was not dispatched ({error}): the {name} is not applied."),
                            Ok(()) => {
                                retried = true;
                                let cmd = helper_command(dir, name, &Self::file_arguments(call))?;
                                if let Ok(mut result) = self.file_helper(id, dir, &cmd, true).await
                                    && !result.is_error
                                {
                                    result.content["message"] = json!(format!("{unconfirmed}; the file still held the original it expected, so the {name} was dispatched once more and applied."));
                                    return self.finish(call, Some(id), result, sink).await;
                                }
                                // Refused or unconfirmed again: the file decides.
                                continue;
                            }
                        }
                    }
                }
                Some("unapplied") => format!(
                    "{unconfirmed}; {}the file still holds the original it expected (sha256 {sha}): the {name} is not applied. Read the file before trying again.",
                    if retried { "it was dispatched once more, but " } else { "" }
                ),
                _ => format!("{unconfirmed}, and the file now holds neither its result nor the original it expected (sha256 {sha}). Its state is unknown: read the file again before any further change."),
            };
            return self.finish(call, Some(id), Self::unconfirmed_error(message, Some(&observed)), sink).await;
        }
    }
    /// Read-only `mutation_state` of the file a `write`/`edit` targets: `state` is
    /// `applied`, `unapplied` (the original it expected) or `unknown`, with the file's
    /// `sha256` and `bytes`.
    async fn mutation_state(&self, id: Uuid, dir: &str, call: &ToolCall) -> Result<Value> {
        let mut arguments = Self::file_arguments(call);
        arguments["mutation"] = json!(call.name);
        let cmd = helper_command(dir, "mutation_state", &arguments)?;
        let response = self
            .client
            .request_with_effect(
                "POST",
                &format!("/api/v1/workspaces/{id}/exec"),
                Some(&json!({"cmd":cmd,"repo":dir})),
                false,
            )
            .await?;
        let output = response["output"]
            .as_str()
            .context("Buildr exec response omitted output")?;
        let result = parse_helper_output(output).context("invalid workspace helper output")?;
        if response["exit_code"] != 0 || result["ok"] != true {
            bail!("{}", result["error"].as_str().unwrap_or("workspace helper failed"));
        }
        let data = result["data"].clone();
        if data["path"] != call.arguments["path"]
            || !matches!(data["state"].as_str(), Some("applied" | "unapplied" | "unknown"))
        {
            bail!("workspace helper returned an invalid file state");
        }
        Ok(data)
    }
    /// How an unconfirmed `write`/`edit` began, for its reconciled result.
    fn unconfirmed(call: &ToolCall, state: &Value) -> String {
        format!(
            "Buildr did not confirm this {} ({})",
            call.name,
            state["cause"].as_str().unwrap_or("outcome unknown")
        )
    }
    /// The error result of a reconciliation that proved no success, with the observed
    /// file `path`, `sha256` and `state` (`unknown` when it could not be read back).
    fn unconfirmed_error(message: String, observed: Option<&Value>) -> ToolResult {
        let mut result = ToolResult::error(message);
        result.content["state"] = observed.map_or(json!("unknown"), |o| o["state"].clone());
        if let Some(observed) = observed {
            result.content["path"] = observed["path"].clone();
            result.content["sha256"] = observed["sha256"].clone();
        }
        result
    }
    /// Observe a detached build/test job until it ends. Whenever it may have run, the
    /// idle holders' checkouts in `watched` are compared before finishing.
    async fn poll(
        &self,
        call: &ToolCall,
        id: Uuid,
        job: Uuid,
        watched: &[Watched],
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
                return self.finish_shell(call, id, result, watched, sink).await;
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
                        return self.finish_shell(call, id, result, watched, sink).await;
                    }
                    let result = ToolResult {
                        is_error: status != "succeeded" || run["exit_code"].as_i64() != Some(0),
                        content: bounded_value(run),
                        remote_job_id: Some(job.to_string()),
                        disposition: Some("remote_finished".into()),
                    };
                    return self.finish_shell(call, id, result, watched, sink).await;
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
/// A shell request body with Buildr's `env` object when secrets are injected.
fn with_env(mut body: Value, env: &SecretEnv) -> Value {
    if !env.is_empty() {
        body["env"] = serde_json::to_value(env).expect("a string map serializes");
    }
    body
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
        /// `description` comes from `buildr/prompts.ron`.
        fn definition(name: &str, properties: Value, required: &[&str]) -> ToolDefinition {
            ToolDefinition {
                name: name.into(),
                description: PROMPTS.tools.get(name).unwrap_or_else(|| panic!("buildr/prompts.ron describes no tool {name}")).clone(),
                parameters: json!({"type":"object","properties":properties,"required":required,"additionalProperties":false}),
            }
        }
        let string = json!({"type":"string"});
        let hash = json!({"type":"string","description":"Full lowercase SHA256 returned by read; 'missing' only when creating a new file."});
        let path = json!({"type":"string","description":"Checkout-relative path; no absolute paths, parent traversal, symlinks, or .git."});
        let repo = json!({"type":"string","description":"Checkout to act in: owner/name or its dir from repo_clone/repo_list (app = the workspace's own directory). Optional when the workspace has exactly one cloned repository, or none (then app). Mutating a checkout (write, edit, bash, build, test, serve, git commit/pull/push) takes its working-tree lease, refused while another session holds it with uncommitted changes."});
        let github = json!({"type":"string","description":"GitHub owner/name, e.g. from github_repos; it need not be cloned."});
        let state = json!({"type":"string","enum":["open","closed","all"],"default":"open"});
        let page = json!({"type":"integer","minimum":1,"maximum":1000,"default":1,"description":"Page of 30, newest first; call again with the next page while has_more is true."});
        let secrets = json!({"type":"array","maxItems":crate::env::MAX_ENTRIES,"uniqueItems":true,
            "items":{"type":"string","pattern":"^[A-Z_][A-Z0-9_]{0,63}$"},
            "description":"Names from secrets_list to inject as environment variables of the same name. Any call with secrets waits for the user's exact approval; values never reach you and are redacted from output."});
        Vec::from([
            definition("github_installations", json!({}), &[]),
            definition("github_repos", json!({"query":string}), &[]),
            definition("buildr_workspaces", json!({}), &[]),
            definition("repo_clone", json!({"repo":{"type":"string","description":"GitHub owner/name, e.g. from github_repos."}}), &["repo"]),
            definition("repo_list", json!({}), &[]),
            definition("publication_snapshot", json!({"repo":{"type":"string","description":"The unpublished checkout to inspect: app."}}), &["repo"]),
            definition("publish_repository", json!({"repo":{"type":"string","description":"The unpublished checkout to publish: app."},
                "installation_id":{"type":"integer","minimum":1},"name":string,
                "visibility":{"type":"string","enum":["private","public"],"default":"private"},
                "description":string,"commit_message":string,
                "expected_snapshot":{"type":"string","description":"Exact snapshot SHA256 from publication_snapshot, bound into approval."}}), &["repo","installation_id","name","commit_message","expected_snapshot"]),
            definition("buildr_limits", json!({}), &[]),
            definition("workspace_create", json!({"name":string}), &[]),
            definition("workspace_status", json!({}), &[]),
            definition("workspace_wake", json!({}), &[]),
            definition("workspace_hibernate", json!({}), &[]),
            definition("read", json!({"path":path,"offset":{"type":"integer","minimum":1},"limit":{"type":"integer","minimum":1,"maximum":1000},"repo":repo}), &["path"]),
            definition("glob", json!({"pattern":string,"limit":{"type":"integer","minimum":1,"maximum":1000},"repo":repo}), &[]),
            definition("grep", json!({"pattern":string,"path":path,"literal":{"type":"boolean","enum":[true]},"limit":{"type":"integer","minimum":1,"maximum":200},"repo":repo}), &["pattern"]),
            definition("write", json!({"path":path,"content":string,"expected_sha256":hash,"repo":repo}), &["path", "content"]),
            definition("edit", json!({"path":path,"expected_sha256":hash,"old":string,"new":string,"repo":repo}), &["path", "expected_sha256", "old", "new"]),
            definition("bash", json!({"cmd":string,"repo":repo,"secrets":secrets}), &["cmd"]),
            definition("build", json!({"cmd":string,"timeout_secs":{"type":"integer","minimum":1,"maximum":86400},"repo":repo,"secrets":secrets}), &["cmd"]),
            definition("test", json!({"cmd":string,"timeout_secs":{"type":"integer","minimum":1,"maximum":86400},"repo":repo,"secrets":secrets}), &["cmd"]),
            definition("git", json!({"op":{"type":"string","enum":["status","diff","log","show","commit","pull","push"]},"message":string,"branch":string,
                "limit":{"type":"integer","minimum":1,"maximum":50},"rev":{"type":"string","description":"Revision for show, e.g. HEAD, HEAD~1 or a SHA."},"repo":repo}), &["op"]),
            definition("pull_request", json!({"repo":repo,"title":{"type":"string","description":"One-line title."},"body":{"type":"string","description":"Markdown description: what changed and why."},
                "base":{"type":"string","description":"Branch to merge into, only when the user names one; omitted, it is the checkout's recorded default branch."},"draft":{"type":"boolean"}}), &["repo", "title"]),
            definition("pull_requests", json!({"repo":github,"state":state,
                "head":{"type":"string","description":"Only pull requests from this branch (owner:branch for a fork)."},
                "base":{"type":"string","description":"Only pull requests into this branch."},"page":page}), &["repo"]),
            definition("pull_request_read", json!({"repo":github,"number":{"type":"integer","minimum":1}}), &["repo", "number"]),
            definition("issues", json!({"repo":github,"state":state,
                "labels":{"type":"array","maxItems":10,"items":{"type":"string"},"description":"Only issues carrying all of these labels."},"page":page}), &["repo"]),
            definition("issue_read", json!({"repo":github,"number":{"type":"integer","minimum":1}}), &["repo", "number"]),
            definition("ci_status", json!({"repo":github,
                "ref":{"type":"string","description":"Branch, tag or commit SHA. Give exactly one of ref or pull_request."},
                "pull_request":{"type":"integer","minimum":1,"description":"Pull request number: its head commit is checked."}}), &["repo"]),
            definition("pull_request_review", json!({"repo":{"type":"string","description":"GitHub owner/name of the pull request's repository."},"number":{"type":"integer","minimum":1},
                "body":{"type":"string","description":"Review summary in Markdown, including what was verified."},
                "comments":{"type":"array","maxItems":30,"items":{"type":"object","properties":{
                    "path":{"type":"string","description":"Repository-relative file path as listed in the pull request's files."},
                    "line":{"type":"integer","minimum":1,"description":"Line number in the head (new) version of the file, inside the diff."},
                    "body":{"type":"string","description":"Specific, actionable comment on that line."}},
                    "required":["path","line","body"],"additionalProperties":false}}}), &["repo", "number", "body"]),
            definition("serve", json!({"cmd":string,"port":{"type":"integer","minimum":1,"maximum":65535},"ready_timeout_secs":{"type":"integer","minimum":1,"maximum":90},"repo":repo,"secrets":secrets}), &["cmd"]),
            definition("serve_stop", json!({}), &[]),
            definition("serve_logs", json!({}), &[]),
            definition("preview", json!({}), &[]),
            definition("fetch", json!({"path":{"type":"string","description":"Absolute same-app path such as / or /api/health; not a URL."}}), &[]),
            definition("expose", json!({"public":{"type":"boolean"}}), &["public"]),
            definition("render", json!({"path":string,"preset":{"type":"string","enum":["phone","desktop"]},"selectors":{"type":"array","items":{"type":"string"},"maxItems":20},"full_page":{"type":"boolean"},"wait":{"oneOf":[{"type":"string","enum":["load","idle"]},{"type":"object","properties":{"selector":{"type":"string"}},"required":["selector"],"additionalProperties":false}]}}), &[]),
            definition("browser", json!({
                "op":{"type":"string","enum":["open","act","list","close"]},"session_id":{"type":"string","format":"uuid"},"path":string,
                "keep_alive_secs":{"type":"integer","minimum":1,"maximum":600},"preset":{"type":"string","enum":["phone","desktop"]},
                "selectors":{"type":"array","items":{"type":"string"},"maxItems":20},"full_page":{"type":"boolean"},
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
            }), &["op"]),
        ])
    }
}

/// Read-only git with hooks, fsmonitor, external diff/textconv and signature
/// programs disabled. `rev` is pre-validated to a strict revision charset.
fn safe_git_read(op: &str, limit: Option<usize>, rev: Option<&str>) -> String {
    let operation = match op {
        // The `## branch...origin/branch [ahead N, behind M]` header (or `## HEAD (no
        // branch)`) plus the exact HEAD: a checkout is not necessarily on its default branch.
        "status" => format!("status --porcelain=v1 --branch --untracked-files=normal && {SAFE_GIT} log -1 --no-decorate --no-show-signature --format='HEAD %H'"),
        "log" => format!(
            "log -n {} --no-decorate --no-show-signature --format=%H%x09%aI%x09%an%x09%s",
            limit.unwrap_or(10)
        ),
        "show" => format!(
            "show --stat --patch --no-ext-diff --no-textconv --no-show-signature --format=fuller '{}' --",
            rev.unwrap_or("HEAD")
        ),
        _ => "diff --no-ext-diff --no-textconv HEAD".to_owned(),
    };
    format!("{SAFE_GIT} {operation}")
}
/// git with hooks, fsmonitor, pagers and user/system configuration disabled.
const SAFE_GIT: &str = "env -i PATH=/usr/bin:/bin GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null GIT_OPTIONAL_LOCKS=0 git -c core.fsmonitor=false -c core.hooksPath=/dev/null --no-pager";
/// Read-only check whether `branch` was pushed: prints `__STARKBOT_UNPUSHED__never`
/// without a remote-tracking ref (set by `git push`), else the count of local commits
/// not on it. `branch` is the session branch `starkbot/<uuid>` (no shell metacharacters).
fn push_state(branch: &str) -> String {
    format!(
        "{SAFE_GIT} rev-parse --verify --quiet refs/remotes/origin/{branch} >/dev/null || {{ echo __STARKBOT_UNPUSHED__never; exit 0; }}; echo __STARKBOT_UNPUSHED__$({SAFE_GIT} rev-list --count refs/remotes/origin/{branch}..refs/heads/{branch})"
    )
}

/// Model view of Buildr's repository listing: name filter, ≤200 entries, and
/// per-installation errors (an unreachable installation is not "no repositories").
fn github_repos(listing: &Value, query: Option<&str>) -> Result<Value> {
    let all = listing["repos"]
        .as_array()
        .context("invalid Buildr GitHub repositories response")?;
    let query = query.map(str::trim).filter(|q| !q.is_empty()).map(str::to_lowercase);
    let matching: Vec<Value> = all
        .iter()
        .filter(|repo| {
            repo["full_name"].as_str().is_some_and(|name| {
                valid_repo(name)
                    && query.as_deref().is_none_or(|q| name.to_lowercase().contains(q))
            })
        })
        .map(|repo| {
            json!({"full_name":repo["full_name"],"private":repo["private"],"installation_id":repo["installation_id"],
                "account_login":repo["account_login"],"default_branch":repo["default_branch"]})
        })
        .collect();
    let errors: Vec<Value> = listing["installations"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|installation| installation["error"].as_str().is_some_and(|e| !e.is_empty()))
        .map(|installation| {
            json!({"installation_id":installation["installation_id"],"account_login":installation["account_login"],
                "error":installation["error"].as_str().map(|e| e.chars().take(500).collect::<String>())})
        })
        .collect();
    let total = matching.len();
    Ok(json!({
        "repos":matching.into_iter().take(200).collect::<Vec<_>>(),"total_matches":total,
        "truncated":total > 200,"errors":errors
    }))
}

/// Size bound of a `pull_request_read` result, under the 128 KiB tool-result bound.
const PULL_REQUEST_VIEW_BYTES: usize = 112 * 1024;
/// `value` clipped to `max` bytes (on a char boundary); sets `clipped` when it was.
fn clip(value: &Value, max: usize, clipped: &mut bool) -> Value {
    match value.as_str() {
        Some(text) if text.len() > max => {
            *clipped = true;
            let mut end = max;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            json!(format!("{}…[clipped]", &text[..end]))
        }
        _ => value.clone(),
    }
}
/// Model view of Buildr's pull request: metadata, every listed file, and the newest
/// comments. Long bodies are clipped, then patches are included in file order while the
/// view fits [`PULL_REQUEST_VIEW_BYTES`]; a file whose patch does not fit keeps its entry
/// with `patch_omitted`. Any cap (Buildr's 100 files / 20000 characters per patch, or
/// these) sets `truncated` and says what was capped in `note`.
fn pull_request_view(repo: &str, pr: &Value) -> Value {
    let mut clipped = false;
    let comments: Vec<Value> = pr["comments"]
        .as_array()
        .into_iter()
        .flatten()
        .take(50)
        .map(|c| json!({"author":c["author"],"path":c["path"],"line":c["line"],"created_at":c["created_at"],"body":clip(&c["body"], 600, &mut clipped)}))
        .collect();
    let files = pr["files"].as_array().map(Vec::as_slice).unwrap_or_default();
    let mut view = json!({
        "repo":repo,"number":pr["number"],"title":clip(&pr["title"], 512, &mut clipped),"state":pr["state"],"draft":pr["draft"],
        "merged":pr["merged"],"author":pr["author"],"url":pr["url"],"head":pr["head"],"base":pr["base"],
        "body":clip(&pr["body"], 6000, &mut clipped),
        "files":files.iter().map(|f| json!({"filename":f["filename"],"status":f["status"],"additions":f["additions"],"deletions":f["deletions"],"patch":null})).collect::<Vec<_>>(),
        "comments":comments,
    });
    let mut size = serde_json::to_vec(&view).map_or(usize::MAX, |bytes| bytes.len());
    let mut omitted = 0;
    for (index, file) in files.iter().enumerate() {
        let Some(patch) = file["patch"].as_str() else { continue };
        // The encoded patch replaces `null` (4 bytes).
        let cost = serde_json::to_string(patch).map_or(usize::MAX, |encoded| encoded.len().saturating_sub(4));
        if size.saturating_add(cost) <= PULL_REQUEST_VIEW_BYTES {
            view["files"][index]["patch"] = json!(patch);
            size += cost;
        } else {
            view["files"][index]["patch_omitted"] = json!(true);
            omitted += 1;
        }
    }
    let mut capped = Vec::new();
    if pr["truncated"] == true {
        capped.push("Buildr capped the pull request at 100 files and 20000 characters per patch".to_owned());
    }
    if omitted > 0 {
        capped.push(format!("{omitted} patch(es) did not fit this result (patch_omitted)"));
    }
    if clipped {
        capped.push("long title/body/comment text was clipped".to_owned());
    }
    view["truncated"] = json!(!capped.is_empty());
    if !capped.is_empty() {
        view["note"] = json!(format!("{}; read the full change from a checkout (repo_clone, then git show/diff or read).", capped.join("; ")));
    }
    view
}
/// Model view of one page of Buildr's pull request or issue listing (`{items, page,
/// has_more}`, newest first): each item mapped by `item` under `key`, with `has_more`
/// and a note naming the next page, or what an empty page means.
fn github_listing(repo: &str, state: Option<&str>, key: &str, listing: &Value, item: impl Fn(&Value) -> Value) -> Result<Value> {
    let items = listing["items"].as_array().with_context(|| format!("invalid Buildr {key} listing"))?;
    let state = state.unwrap_or("open");
    let page = listing["page"].as_u64().unwrap_or(1);
    let has_more = listing["has_more"] == true;
    let mut view = json!({"repo":repo,"state":state,"page":page,"count":items.len(),"has_more":has_more,
        key:items.iter().map(item).collect::<Vec<_>>()});
    let kind = key.replace('_', " ");
    if has_more {
        view["note"] = json!(format!("more {state} {kind} exist: call again with page {}", page + 1));
    } else if items.is_empty() && page == 1 {
        let hint = if state == "all" { "" } else { " (state \"all\" includes the others)" };
        view["note"] = json!(format!("{repo} has no {state} {kind}{hint}"));
    }
    Ok(view)
}

/// Bytes kept of each `issue_read` comment, keeping 50 comments and a 20000-byte body
/// under the 128 KiB tool-result bound.
const ISSUE_COMMENT_BYTES: usize = 1500;
/// Model view of Buildr's issue: metadata, the body (Buildr caps 20000 characters,
/// clipped here to 20000 bytes) and the newest 50 comments (each clipped to
/// [`ISSUE_COMMENT_BYTES`]); any cap sets `truncated` with a `note`.
fn issue_view(repo: &str, issue: &Value) -> Value {
    let mut clipped = false;
    let comments: Vec<Value> = issue["comments"]
        .as_array()
        .into_iter()
        .flatten()
        .take(50)
        .map(|c| json!({"author":c["author"],"created_at":c["created_at"],"body":clip(&c["body"], ISSUE_COMMENT_BYTES, &mut clipped)}))
        .collect();
    let mut view = json!({
        "repo":repo,"number":issue["number"],"title":clip(&issue["title"], 512, &mut clipped),"state":issue["state"],
        "author":issue["author"],"labels":issue["labels"],"url":issue["url"],"created_at":issue["created_at"],
        "updated_at":issue["updated_at"],"closed_at":issue["closed_at"],"body":clip(&issue["body"], 20_000, &mut clipped),
        "comments":comments,
    });
    let mut capped = Vec::new();
    if issue["truncated"] == true {
        capped.push("Buildr capped the body at 20000 characters and kept the newest 50 comments");
    }
    if clipped {
        capped.push("long title/body/comment text was clipped");
    }
    view["truncated"] = json!(!capped.is_empty());
    if !capped.is_empty() {
        view["note"] = json!(format!("{}; the full text is at url.", capped.join("; ")));
    }
    view
}

/// Check runs and commit statuses listed in a `ci_status` result.
const MAX_CI_ENTRIES: usize = 100;
/// Model view of Buildr's CI summary of a commit: the overall `state`, the failing and
/// pending check/status names first, then the check runs and statuses (each list at
/// most [`MAX_CI_ENTRIES`], setting `truncated`). `pull_request` names the pull request
/// whose head commit was checked.
fn ci_status_view(repo: &str, ci: &Value, pull_request: Option<Value>) -> Result<Value> {
    let state = ci["state"].as_str().context("invalid Buildr CI status response")?;
    let checks = ci["checks"].as_array().map(Vec::as_slice).unwrap_or_default();
    let statuses = ci["statuses"].as_array().map(Vec::as_slice).unwrap_or_default();
    let failing: Vec<&Value> = checks
        .iter()
        .filter(|c| matches!(c["conclusion"].as_str(), Some("failure" | "timed_out" | "cancelled" | "action_required" | "startup_failure")))
        .map(|c| &c["name"])
        .chain(statuses.iter().filter(|s| matches!(s["state"].as_str(), Some("failure" | "error"))).map(|s| &s["context"]))
        .collect();
    let pending: Vec<&Value> = checks
        .iter()
        .filter(|c| c["status"].as_str().is_some_and(|status| status != "completed"))
        .map(|c| &c["name"])
        .chain(statuses.iter().filter(|s| s["state"] == "pending").map(|s| &s["context"]))
        .collect();
    let mut view = json!({
        "repo":repo,"ref":ci["ref"],"sha":ci["sha"],"state":state,"failing":failing,"pending":pending,
        "checks":checks.iter().take(MAX_CI_ENTRIES).map(|c| json!({"name":c["name"],"status":c["status"],"conclusion":c["conclusion"],
            "url":c["url"],"started_at":c["started_at"],"completed_at":c["completed_at"]})).collect::<Vec<_>>(),
        "statuses":statuses.iter().take(MAX_CI_ENTRIES).map(|s| json!({"context":s["context"],"state":s["state"],"url":s["url"]})).collect::<Vec<_>>(),
        "truncated":checks.len() > MAX_CI_ENTRIES || statuses.len() > MAX_CI_ENTRIES,
    });
    if let Some(pull_request) = pull_request {
        view["pull_request"] = pull_request;
    }
    if state == "none" {
        view["note"] = json!("no check runs or commit statuses are reported for this commit");
    }
    Ok(view)
}
