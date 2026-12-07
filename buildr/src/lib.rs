//! Buildr-only execution. Shell approval grants arbitrary code execution **on the remote
//! workspace**, including its filesystem and network; it is not a shell sandbox.
//! File tools never follow symlinks. No tool accepts a workspace or control-plane URL.
//! Detached cancellation stops observing, not the remote process (Buildr has no kill API).
//!
//! Filesystem tools require system `/usr/bin/python3` on the remote sprite and run
//! from the resolved checkout `/workspace/<dir>` of the bot's shared workspace (a
//! recorded `repo_clone` checkout, or the workspace's own `app` directory). Text reads cap files at 8 MiB and
//! visible output at 24K characters. Writes cap input at 128 KiB and require an
//! existing parent directory; use an approved remote shell to create directories.
//! Existing files require a current SHA256. Atomic replacement and a stable flock
//! serialize cooperating edits; arbitrary approved shell writers must cooperate
//! with the lock to provide a strict cross-process compare-and-swap guarantee.
//!
//! The durable sink must fence checkpoint writes against the current run lease.
//! Checkpoints carry `tool_call_id`, `workspace_id`, and `phase`: `dispatching`
//! must never replay, `polling` resumes a known `job_id`, `created` resumes binding,
//! `reconciling` resumes reading back a `write`/`edit` whose outcome Buildr did not
//! confirm (re-dispatching it at most once, under its compare-and-swap),
//! and `completed` returns a persisted `ToolResult`, not proof the remote process
//! ended. A `remote_job_still_running` result blocks further tools until external
//! reconciliation; `remote_finished` proves an observed exit and `remote_not_started`
//! proves the command never launched. Every mutating dispatch is
//! preceded by a checkpoint. HTTP requests have no redirects/proxies, a 150-second
//! deadline, and a 1 MiB response cap; only effect-free requests answered 502/503/504
//! are retried (twice, after 1 s and 4 s), never a mutation. A 504 HTML page that
//! App Platform substituted for a 5xx is judged by its `x-do-orig-status`. No external URL fetch tool is
//! exposed; approved remote shell may use its own network authority explicitly.
pub mod env;
mod tools;
pub use env::SecretEnv;
pub use tools::{RemoteEvents, ToolExecutor, approval_target, repo_scoped, requested_secrets, resolve_checkout, targeted_checkout, valid_repo};
#[cfg(any(test, feature = "testing"))]
pub mod testing;

use anyhow::{Context, Result, bail};
use reqwest::{Client, Method, Url};
use serde_json::Value;
use std::time::Duration;
use uuid::Uuid;

const MAX_RESPONSE: usize = 1024 * 1024;
/// Delays before retrying an effect-free request that Buildr answered 502/503/504 (a
/// transient gateway or workspace exec failure). Mutations are never retried here.
/// Spans ~5 s: live 502 bursts from the workspace exec path lasted ~3 s.
const READ_RETRY_DELAYS: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(4)];

#[derive(Debug, thiserror::Error)]
#[error("remote outcome is indeterminate: {0}; do not replay this mutation without reconciliation")]
pub struct IndeterminateError(pub String);

#[derive(Debug, thiserror::Error)]
#[error("Buildr HTTP {status} ({code:?}): {message}")]
pub struct RemoteError {
    pub status: u16,
    pub code: Option<String>,
    pub message: String,
}

/// Only explicit provider-observed completion may clear a remote-effect fence.
/// A legacy terminal row or a tracker timeout is not process-exit evidence.
pub fn observed_exit_code(run: &Value) -> Option<i64> {
    if run["tracking_state"] == "stopped"
        || run["disposition"] != "process_exited"
        || !matches!(run["status"].as_str(), Some("succeeded" | "failed"))
    {
        return None;
    }
    run["exit_code"]
        .as_i64()
        .filter(|code| (0..=255).contains(code))
}

/// Positive no-launch evidence is safe to resolve, but never invents an exit code.
pub fn confirmed_not_started(run: &Value) -> bool {
    run["disposition"] == "not_started"
        && run["tracking_state"] == "complete"
        && run["status"] == "failed"
        && run.get("exit_code").is_some_and(Value::is_null)
}

/// The remote of a checkout with git history; the unpublished `app` checkout has none.
fn git_repo(checkout: &starkbot_core::Checkout) -> Result<&str> {
    checkout.repo.as_deref().with_context(|| {
        format!(
            "checkout {} has no git repository until publish_repository publishes it",
            checkout.dir
        )
    })
}

#[derive(Clone)]
pub struct BuildrClient {
    http: Client,
    base: Url,
    token: String,
}
impl BuildrClient {
    pub fn new(base_url: &str, token: &str) -> Result<Self> {
        let base = Url::parse(base_url).context("invalid Buildr base URL")?;
        let local = matches!(
            base.host_str(),
            Some("127.0.0.1" | "localhost" | "[::1]" | "::1")
        );
        if !(base.scheme() == "https" || (base.scheme() == "http" && local))
            || !base.username().is_empty()
            || base.password().is_some()
            || base.query().is_some()
            || base.fragment().is_some()
            || base.path() != "/"
        {
            bail!(
                "Buildr URL must be an HTTPS origin (HTTP loopback allowed for isolated testing)"
            );
        }
        if token.trim().is_empty() {
            bail!("Buildr API key is missing");
        }
        let http = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .no_proxy()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(150))
            .pool_max_idle_per_host(2)
            .build()?;
        Ok(Self {
            http,
            base,
            token: token.into(),
        })
    }
    pub async fn request(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value> {
        let mutation = !matches!(method, "GET" | "HEAD");
        self.request_with_effect(method, path, body, mutation).await
    }
    /// The caller declares whether the request can have an effect: some application
    /// GETs mutate, while a POST exec of a read-only helper operation does not. Failures
    /// of effect-free requests are definite (and 502/503/504 are retried); uncertain
    /// outcomes of effects are [`IndeterminateError`]s.
    pub(crate) async fn request_with_effect(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        mutation: bool,
    ) -> Result<Value> {
        self.request_keyed(method, path, body, mutation, None, false).await
    }
    pub async fn request_idempotent(
        &self, method: &str, path: &str, body: &Value, key: Uuid,
    ) -> Result<Value> {
        self.request_keyed(method, path, Some(body), true, Some(key), false).await
    }
    /// A mutation whose upstream refusal Buildr reports as HTTP 502 with a JSON `error`
    /// (e.g. GitHub rejecting a pull request). That 502 is a definite refusal
    /// ([`RemoteError`]); transport failures and other 5xx stay indeterminate.
    pub(crate) async fn request_refusable(&self, method: &str, path: &str, body: &Value) -> Result<Value> {
        self.request_keyed(method, path, Some(body), true, None, true).await
    }
    async fn request_keyed(
        &self, method: &str, path: &str, body: Option<&Value>,
        mutation: bool, key: Option<Uuid>, upstream_refusal: bool,
    ) -> Result<Value> {
        let method = Method::from_bytes(method.as_bytes())?;
        // Paths come only from typed adapter code; reject URL parser escapes here
        // as defense in depth. There is deliberately no model-facing proxy tool.
        if !path.starts_with("/api/v1/")
            || path.contains('\\')
            || path.contains('#')
            || path.split('?').next().unwrap_or("").contains('%')
            || path
                .split('?')
                .next()
                .unwrap_or("")
                .split('/')
                .any(|s| s == ".." || s == ".")
        {
            bail!("expected an absolute /api/v1/ API path");
        }
        let url = self.base.join(path)?;
        if url.origin() != self.base.origin() {
            bail!("Buildr request crossed origin");
        }
        let mut delays = READ_RETRY_DELAYS.iter();
        loop {
            let result = self
                .send(method.clone(), url.clone(), body, mutation, key, upstream_refusal)
                .await;
            match (result, delays.next()) {
                (Err(error), Some(delay))
                    if !mutation
                        && error
                            .downcast_ref::<RemoteError>()
                            .is_some_and(|e| matches!(e.status, 502..=504)) =>
                {
                    tokio::time::sleep(*delay).await;
                }
                (result, _) => return result,
            }
        }
    }
    async fn send(
        &self, method: Method, url: Url, body: Option<&Value>,
        mutation: bool, key: Option<Uuid>, upstream_refusal: bool,
    ) -> Result<Value> {
        let mut request = self.http.request(method, url).bearer_auth(&self.token);
        if let Some(key) = key {
            request = request.header("Idempotency-Key", key.to_string());
        }
        if let Some(body) = body {
            request = request.json(body);
        }
        let response = request.send().await.map_err(|e| {
            self.failure(
                mutation,
                format!("request transport failed: {}", e.without_url()),
            )
        })?;
        // DigitalOcean App Platform replaces any 5xx response of an app with its own HTML
        // page and status 504, dropping the body; only `x-do-orig-status` keeps the status.
        // The original status classifies the failure (and effect-free retries).
        let replaced = (response.status() == reqwest::StatusCode::GATEWAY_TIMEOUT
            && response
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| value.trim_start().starts_with("text/html")))
        .then(|| response.headers().get("x-do-orig-status")?.to_str().ok()?.trim().parse::<u16>().ok())
        .flatten()
        .and_then(|code| reqwest::StatusCode::from_u16(code).ok());
        let status = replaced.unwrap_or(response.status());
        let mut response = response;
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|e| {
            self.failure(
                mutation,
                format!("response interrupted: {}", e.without_url()),
            )
        })? {
            if bytes.len() + chunk.len() > MAX_RESPONSE {
                return Err(self.failure(mutation, "response exceeded 1 MiB bound".into()));
            }
            bytes.extend_from_slice(&chunk);
        }
        if !status.is_success() {
            let value: Value = if replaced.is_some() {
                Value::Null
            } else {
                serde_json::from_slice(&bytes).unwrap_or(Value::Null)
            };
            let message = value["error"]
                .as_str()
                .unwrap_or(if replaced.is_some() {
                    "App Platform replaced the response body"
                } else {
                    "Buildr rejected request"
                })
                .replace(&self.token, "[REDACTED]");
            // Current Buildr workspace_ops::run encodes an upstream execution
            // timeout as HTTP 400 without a machine code. That is not a refusal:
            // the process may have run, so this legacy response is ambiguous too.
            let execution_timeout =
                status.as_u16() == 400 && message == "timed out talking to the workspace";
            let refused = upstream_refusal && status.as_u16() == 502 && value["error"].is_string();
            if mutation && !refused && (status.is_server_error() || status.as_u16() == 408 || execution_timeout)
            {
                return Err(self.failure(true, format!("HTTP {}: {}", status.as_u16(), message)));
            }
            return Err(RemoteError {
                status: status.as_u16(),
                code: value["code"].as_str().map(str::to_owned),
                message,
            }
            .into());
        }
        serde_json::from_slice(&bytes)
            .map_err(|_| self.failure(mutation, "successful response was not valid JSON".into()))
    }
    fn failure(&self, mutation: bool, message: String) -> anyhow::Error {
        let message = message.replace(&self.token, "[REDACTED]");
        if mutation {
            IndeterminateError(message).into()
        } else {
            anyhow::anyhow!(message)
        }
    }
    pub async fn whoami(&self) -> Result<Value> {
        self.request("GET", "/api/v1/whoami", None).await
    }
    pub async fn plan(&self) -> Result<Value> {
        self.request("GET", "/api/v1/billing/plan", None).await
    }
    /// Read the upgraded execution contract without exposing billing identifiers
    /// to model tools. Reject unsupported deployments before starting paid work.
    pub async fn execution_limits(&self) -> Result<Value> {
        let mut plan = self.plan().await?;
        let execution = &plan["execution"];
        if ["async_builds", "per_run_timeouts", "restart_tracking"]
            .iter()
            .any(|field| execution[*field] != true)
        {
            bail!("Buildr API upgrade required: durable bounded execution is not advertised");
        }
        let entitlement = &plan["entitlement"];
        if entitlement["build_timeout_secs"]
            .as_u64()
            .is_none_or(|seconds| seconds == 0 || seconds > 86400)
            || entitlement["exec_timeout_secs"]
                .as_u64()
                .is_none_or(|seconds| seconds == 0 || seconds > 120)
        {
            bail!("Buildr returned invalid authenticated execution limits");
        }
        plan.as_object_mut()
            .context("Buildr plan response must be an object")?
            .retain(|key, _| {
                matches!(
                    key.as_str(),
                    "execution" | "entitlement" | "free_limits" | "premium_limits"
                )
            });
        Ok(plan)
    }
    /// Owner-verified, not deleted workspace record: actual credential ownership is
    /// checked before durable binding and before any observation of a bound workspace.
    pub async fn verify_workspace(&self, id: Uuid) -> Result<Value> {
        self.owned_workspace(id).await
    }
    pub(crate) async fn owned_workspace(&self, id: Uuid) -> Result<Value> {
        let ws = self.workspace_record(id).await?;
        if ws["status"] == "deleted" {
            bail!("Buildr workspace is deleted");
        }
        Ok(ws)
    }
    /// The workspace record, verified to be owned by this connection's account; may be deleted.
    pub(crate) async fn workspace_record(&self, id: Uuid) -> Result<Value> {
        let identity = self.whoami().await?;
        let ws = self
            .request("GET", &format!("/api/v1/workspaces/{id}"), None)
            .await?;
        if ws["id"].as_str().and_then(|s| Uuid::parse_str(s).ok()) != Some(id)
            || ws["user_id"] != identity["sub"]
            || identity["sub"].as_str().is_none()
        {
            bail!("Buildr workspace ownership could not be verified");
        }
        Ok(ws)
    }
    pub(crate) async fn workspace_repos(&self, id: Uuid) -> Result<Vec<Value>> {
        let repos = self
            .request("GET", &format!("/api/v1/workspaces/{id}/repos"), None)
            .await?;
        match repos {
            Value::Array(entries) => Ok(entries),
            _ => bail!("invalid Buildr repos response"),
        }
    }
    /// Owner-verified workspace record for observation (status included, even `deleted`).
    pub async fn workspace_status(&self, id: Uuid) -> Result<Value> {
        self.workspace_record(id).await
    }
    /// Whether a checkout's shared working tree is verified clean (origin checked;
    /// staged, unstaged and untracked changes all count as dirty). The unpublished
    /// `app` checkout has no git history, so it has no clean state.
    pub async fn checkout_clean(&self, id: Uuid, checkout: &starkbot_core::Checkout) -> Result<bool> {
        Ok(self.checkout_tree(id, checkout).await?["clean"] == true)
    }
    /// Verify a recorded checkout against Buildr's records and the actual git origin
    /// (and `branch` when given); the unpublished `app` checkout must be a plain
    /// directory without git metadata or a Buildr repository record. Returns the helper
    /// data, including the current branch and HEAD. Read-only: never creates or
    /// switches a branch.
    pub async fn checkout_binding(
        &self,
        id: Uuid,
        checkout: &starkbot_core::Checkout,
        branch: Option<&str>,
    ) -> Result<Value> {
        self.checkout_present(id, checkout).await?;
        self.inspect_project(id, &checkout.dir, checkout.repo.as_deref(), branch, false)
            .await
    }
    /// Read-only state of a checkout's shared working tree: verified origin, current
    /// branch, whether it is clean (no staged, unstaged or untracked changes) and the
    /// single local non-session branch as a default-branch guess.
    pub(crate) async fn checkout_tree(
        &self,
        id: Uuid,
        checkout: &starkbot_core::Checkout,
    ) -> Result<Value> {
        let repo = git_repo(checkout)?;
        self.checkout_present(id, checkout).await?;
        let data = self
            .checkout_helper(id, &checkout.dir, "tree", serde_json::json!({"repo":repo}), false)
            .await?;
        if data["repo"] != repo || !data["clean"].is_boolean() {
            bail!("remote project verification binding mismatch");
        }
        Ok(data)
    }
    /// Read-only inventory of a checkout's uncommitted changes for an adoption
    /// approval: `clean`, up to 200 `files` (`status`, `path`), `files_total`, and a
    /// `fingerprint` over HEAD, the full status, the tracked diff and untracked contents.
    pub async fn checkout_changes(
        &self,
        id: Uuid,
        checkout: &starkbot_core::Checkout,
    ) -> Result<Value> {
        let repo = git_repo(checkout)?;
        self.checkout_present(id, checkout).await?;
        let data = self
            .checkout_helper(id, &checkout.dir, "changes", serde_json::json!({"repo":repo,"default_branch":checkout.default_branch}), false)
            .await?;
        let fingerprint = data["fingerprint"].as_str().unwrap_or_default();
        if data["repo"] != repo
            || !data["clean"].is_boolean()
            || !data["files"].is_array()
            || fingerprint.len() != 64
            || !fingerprint.bytes().all(|b| b.is_ascii_hexdigit())
        {
            bail!("remote project verification binding mismatch");
        }
        Ok(data)
    }
    /// Detach a clean checkout at `origin/<branch>` (fetched by the caller): the fresh
    /// base for a session without its own branch there. Returns the helper data with
    /// HEAD. Never discards anything; refuses a dirty tree or an unknown base.
    pub(crate) async fn sync_checkout_base(
        &self,
        id: Uuid,
        checkout: &starkbot_core::Checkout,
        branch: &str,
    ) -> Result<Value> {
        let repo = git_repo(checkout)?;
        let data = self
            .checkout_helper(id, &checkout.dir, "sync_base", serde_json::json!({"repo":repo,"branch":branch}), true)
            .await?;
        if data["repo"] != repo || data["branch"] != Value::Null || !data["head"]["sha"].is_string() {
            bail!("remote project verification binding mismatch");
        }
        Ok(data)
    }
    /// Switch a clean checkout to an existing local `branch`; the helper re-verifies
    /// origin and cleanliness first and never creates, resets or discards anything.
    pub(crate) async fn switch_checkout(
        &self,
        id: Uuid,
        checkout: &starkbot_core::Checkout,
        branch: &str,
    ) -> Result<Value> {
        let repo = git_repo(checkout)?;
        let data = self
            .checkout_helper(id, &checkout.dir, "switch", serde_json::json!({"repo":repo,"branch":branch}), true)
            .await?;
        if data["repo"] != repo || data["branch"] != branch {
            bail!("remote project verification binding mismatch");
        }
        Ok(data)
    }
    /// `GET /api/v1/github/<route>` with `params` as the query string: Buildr's
    /// installation-scoped GitHub reads (no workspace). The repository must be reachable
    /// through one of the caller's installations (HTTP 403 otherwise). Read-only.
    async fn github_read(&self, route: &str, params: &[(&str, &str)]) -> Result<Value> {
        let mut query = Url::parse("https://unused.invalid/")?;
        query.query_pairs_mut().extend_pairs(params);
        let path = format!("/api/v1/github/{route}?{}", query.query().unwrap_or_default());
        self.request("GET", &path, None).await
    }
    /// Pull requests of `repo` (`owner/name`), newest first: `{items, page, has_more}`.
    /// `state` is `open` (Buildr's default), `closed` or `all`; `head`/`base` filter by branch.
    pub async fn pull_requests(
        &self, repo: &str, state: Option<&str>, head: Option<&str>, base: Option<&str>, page: Option<u32>,
    ) -> Result<Value> {
        let page = page.map(|page| page.to_string());
        let params: Vec<(&str, &str)> = [("repo", Some(repo)), ("state", state), ("head", head), ("base", base), ("page", page.as_deref())]
            .into_iter()
            .filter_map(|(key, value)| Some((key, value?)))
            .collect();
        self.github_read("pulls", &params).await
    }
    /// Pull request `number` of `repo` (`owner/name`; it need not be cloned): metadata,
    /// `files` with patches (Buildr caps 100 files and 20000 characters per patch, setting
    /// `truncated`) and the newest 50 issue and review `comments`. HTTP 404 when it does
    /// not exist.
    pub async fn pull_request(&self, repo: &str, number: u64) -> Result<Value> {
        self.github_read("pull", &[("repo", repo), ("number", &number.to_string())]).await
    }
    /// Issues (never pull requests) of `repo`, newest first: `{items, page, has_more}`.
    /// `labels` is a comma-separated list every returned issue carries.
    pub async fn issues(&self, repo: &str, state: Option<&str>, labels: Option<&str>, page: Option<u32>) -> Result<Value> {
        let page = page.map(|page| page.to_string());
        let params: Vec<(&str, &str)> = [("repo", Some(repo)), ("state", state), ("labels", labels), ("page", page.as_deref())]
            .into_iter()
            .filter_map(|(key, value)| Some((key, value?)))
            .collect();
        self.github_read("issues", &params).await
    }
    /// Issue `number` of `repo`: metadata, body (Buildr caps 20000 characters) and the
    /// newest 50 comments, with `truncated`.
    pub async fn issue(&self, repo: &str, number: u64) -> Result<Value> {
        self.github_read("issue", &[("repo", repo), ("number", &number.to_string())]).await
    }
    /// CI of `git_ref` (branch, tag or SHA) in `repo`: its `sha`, the summarized `state`
    /// (`success`, `failure`, `pending` or `none`), check runs and commit statuses.
    pub async fn checks(&self, repo: &str, git_ref: &str) -> Result<Value> {
        self.github_read("checks", &[("repo", repo), ("ref", git_ref)]).await
    }
    /// Post a `COMMENT` review (never an approval or change request) of `review`
    /// (`repo`, `number`, `body`, optional inline `comments` of `path`, head-side
    /// `line`, `body`) and return its `id` and `url`. Not idempotent. Buildr's
    /// validation (400/422, e.g. a line outside the diff) and GitHub's refusal (502)
    /// are definite [`RemoteError`]s; transport failures stay indeterminate.
    pub async fn review_pull_request(&self, id: Uuid, review: &Value) -> Result<Value> {
        self.request_refusable("POST", &format!("/api/v1/workspaces/{id}/pull-request/review"), review)
            .await
    }
    async fn checkout_present(&self, id: Uuid, checkout: &starkbot_core::Checkout) -> Result<()> {
        self.owned_workspace(id).await?;
        let entries = self.workspace_repos(id).await?;
        let present = match &checkout.repo {
            Some(repo) => entries.iter().any(|entry| {
                entry["dir"] == checkout.dir.as_str()
                    && entry["repo_full_name"]
                        .as_str()
                        .is_some_and(|name| name.eq_ignore_ascii_case(repo))
            }),
            // Buildr records no repository in the unpublished app directory.
            None => !entries.iter().any(|entry| entry["dir"] == checkout.dir.as_str()),
        };
        if !present {
            bail!(
                "checkout {} is no longer present in the workspace at {}",
                checkout.label(),
                checkout.dir
            );
        }
        Ok(())
    }
    /// Verify `/workspace/<dir>`: a checkout of `repo` (on `branch` when given), or for
    /// `None` a plain directory without git metadata. `create_branch` creates and
    /// switches to `branch` first (a clean checkout only).
    pub(crate) async fn inspect_project(
        &self,
        id: Uuid,
        dir: &str,
        repo: Option<&str>,
        branch: Option<&str>,
        create_branch: bool,
    ) -> Result<Value> {
        let data = self
            .checkout_helper(
                id,
                dir,
                if create_branch { "bind_branch" } else { "verify" },
                serde_json::json!({"repo":repo,"branch":branch}),
                create_branch,
            )
            .await?;
        if data["repo"] != serde_json::json!(repo)
            || branch.is_some_and(|expected| data["branch"] != expected)
        {
            bail!("remote project verification binding mismatch");
        }
        Ok(data)
    }
    /// Run one trust-boundary helper operation in `/workspace/<dir>`. Refusals never
    /// return arbitrary remote output.
    async fn checkout_helper(
        &self,
        id: Uuid,
        dir: &str,
        operation: &str,
        args: Value,
        effect: bool,
    ) -> Result<Value> {
        let command = tools::helper_command(dir, operation, &args)?;
        let response = self
            .request_with_effect(
                "POST",
                &format!("/api/v1/workspaces/{id}/exec"),
                Some(&serde_json::json!({"cmd":command,"repo":dir})),
                effect,
            )
            .await?;
        let result = tools::parse_helper_output(
            response["output"]
                .as_str()
                .context("workspace verification output missing")?,
        )
        .context("invalid workspace verification output")?;
        if response["exit_code"] != 0 || result["ok"] != true {
            // Do not return arbitrary remote output from this trust-boundary check.
            bail!(
                "actual remote project verification failed ({})",
                result["code"].as_str().unwrap_or("remote_error")
            );
        }
        if result["data"]["root"] != format!("/workspace/{dir}") {
            bail!("remote project verification binding mismatch");
        }
        Ok(result["data"].clone())
    }
}

#[cfg(test)]
mod tests;
