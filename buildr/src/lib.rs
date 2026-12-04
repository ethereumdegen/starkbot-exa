//! Buildr-only execution. Shell approval grants arbitrary code execution **on the remote
//! workspace**, including its filesystem and network; it is not a shell sandbox.
//! File tools never follow symlinks. No tool accepts a workspace or control-plane URL.
//! Detached cancellation stops observing, not the remote process (Buildr has no kill API).
//!
//! Filesystem tools require system `/usr/bin/python3` on the remote sprite and run
//! from the resolved session checkout `/workspace/<dir>` (a recorded `repo_clone`
//! checkout, or the project's uniquely matched repository/empty `app` directory). Text reads cap files at 8 MiB and
//! visible output at 24K characters. Writes cap input at 128 KiB and require an
//! existing parent directory; use an approved remote shell to create directories.
//! Existing files require a current SHA256. Atomic replacement and a stable flock
//! serialize cooperating edits; arbitrary approved shell writers must cooperate
//! with the lock to provide a strict cross-process compare-and-swap guarantee.
//!
//! The durable sink must fence checkpoint writes against the current run lease.
//! Checkpoints carry `tool_call_id`, `workspace_id`, and `phase`: `dispatching`
//! must never replay, `polling` resumes a known `job_id`, `created` resumes binding,
//! and `completed` returns a persisted `ToolResult`, not proof the remote process
//! ended. A `remote_job_still_running` result blocks further tools until external
//! reconciliation; `remote_finished` proves an observed exit and `remote_not_started`
//! proves the command never launched. Every mutating dispatch is
//! preceded by a checkpoint. HTTP requests have no redirects/retries/proxies,
//! a 150-second deadline, and a 1 MiB response cap. No external URL fetch tool is
//! exposed; approved remote shell may use its own network authority explicitly.
mod tools;
pub use tools::{RemoteEvents, ToolExecutor, approval_target, repo_scoped, resolve_checkout, targeted_checkout, valid_repo};
#[cfg(any(test, feature = "testing"))]
pub mod testing;

use anyhow::{Context, Result, bail};
use reqwest::{Client, Method, Url};
use serde_json::Value;
use std::time::Duration;
use uuid::Uuid;

const MAX_RESPONSE: usize = 1024 * 1024;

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
    /// Some application GETs can mutate even though the control-plane transport
    /// method is GET. Their uncertain outcomes must not be treated as safe reads.
    pub(crate) async fn request_with_effect(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        mutation: bool,
    ) -> Result<Value> {
        self.request_keyed(method, path, body, mutation, None).await
    }
    pub async fn request_idempotent(
        &self, method: &str, path: &str, body: &Value, key: Uuid,
    ) -> Result<Value> {
        self.request_keyed(method, path, Some(body), true, Some(key)).await
    }
    async fn request_keyed(
        &self, method: &str, path: &str, body: Option<&Value>,
        mutation: bool, key: Option<Uuid>,
    ) -> Result<Value> {
        let method = Method::from_bytes(method.as_bytes())?;
        let mutation = mutation || (method != Method::GET && method != Method::HEAD);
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
        let status = response.status();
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
            let value: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
            let message = value["error"]
                .as_str()
                .unwrap_or("Buildr rejected request")
                .replace(&self.token, "[REDACTED]");
            // Current Buildr workspace_ops::run encodes an upstream execution
            // timeout as HTTP 400 without a machine code. That is not a refusal:
            // the process may have run, so this legacy response is ambiguous too.
            let execution_timeout =
                status.as_u16() == 400 && message == "timed out talking to the workspace";
            if mutation && (status.is_server_error() || status.as_u16() == 408 || execution_timeout)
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
    /// Check actual credential ownership and checkout origin before durable binding.
    /// `repo == ""` means an explicitly selected empty project, never a fallback.
    /// Create-time repository intent alone is not evidence of a cloned repository.
    pub async fn verify_workspace(&self, id: Uuid, repo: &str) -> Result<Value> {
        let (workspace, _) = self.workspace_binding(id, repo, None).await?;
        Ok(workspace)
    }
    /// Read-only verification of the dedicated session branch as well as origin.
    pub async fn verify_workspace_branch(
        &self,
        id: Uuid,
        repo: &str,
        branch: &str,
    ) -> Result<Value> {
        if repo.is_empty() || branch.is_empty() {
            bail!("a repository and dedicated session branch are required");
        }
        let (workspace, _) = self.workspace_binding(id, repo, Some(branch)).await?;
        Ok(workspace)
    }
    /// Verify a provisioning reservation, not a usable checkout. The freshly
    /// created workspace may still be queued and have no filesystem yet.
    /// Call strict workspace/branch verification before project file effects.
    pub async fn verify_workspace_reservation(&self, id: Uuid, repo: &str) -> Result<Value> {
        let workspace = self.owned_workspace(id).await?;
        let repos = self
            .request("GET", &format!("/api/v1/workspaces/{id}/repos"), None)
            .await?;
        let entries = repos.as_array().context("invalid Buildr repos response")?;
        Self::check_reservation_intent(&workspace, repo, entries)?;
        if !entries.is_empty() {
            // Existing records are not enough to bless a contradictory checkout.
            self.workspace_binding(id, repo, None).await?;
        }
        Ok(workspace)
    }
    /// Buildr mirrors its default checkout into `workspace.repo_full_name`, so an
    /// empty-project workspace that later received session checkouts (`repo_clone`)
    /// may name one of those checkouts there; any other intent is a mismatch.
    pub(crate) fn check_reservation_intent(workspace: &Value, repo: &str, entries: &[Value]) -> Result<()> {
        let intent = workspace["repo_full_name"].as_str().unwrap_or("");
        let mirrored = repo.is_empty()
            && entries.iter().any(|entry| {
                entry["dir"] != "app"
                    && entry["repo_full_name"]
                        .as_str()
                        .is_some_and(|name| name.eq_ignore_ascii_case(intent))
            });
        if !intent.eq_ignore_ascii_case(repo) && !mirrored {
            bail!("workspace reservation does not match the bound project intent");
        }
        Ok(())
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
    pub(crate) async fn workspace_binding(
        &self,
        id: Uuid,
        repo: &str,
        branch: Option<&str>,
    ) -> Result<(Value, String)> {
        let ws = self.owned_workspace(id).await?;
        let entries = self.workspace_repos(id).await?;
        let dir = if repo.is_empty() {
            // Session checkouts (repo_clone) live beside the empty project's own
            // directory; the project directory itself must never be a repository.
            if entries.iter().any(|entry| entry["dir"] == "app")
                || Self::check_reservation_intent(&ws, repo, &entries).is_err()
                || branch.is_some()
            {
                bail!("empty project requires a workspace without a repository binding");
            }
            // This is the real empty directory provisioned by Buildr's worker,
            // not a fabricated workspace_repos row or git origin.
            "app"
        } else {
            let mut matching = entries.iter().filter(|entry| {
                entry["repo_full_name"]
                    .as_str()
                    .is_some_and(|name| name.eq_ignore_ascii_case(repo))
            });
            match (matching.next(), matching.next()) {
                (Some(entry), None) => entry["dir"].as_str().context("repo dir missing")?,
                _ => bail!("session repository must be uniquely cloned in a dedicated workspace"),
            }
        };
        self.inspect_project(id, dir, repo, branch, false).await?;
        Ok((ws, dir.to_owned()))
    }
    /// Owner-verified workspace record for observation (status included, even `deleted`).
    pub async fn workspace_status(&self, id: Uuid) -> Result<Value> {
        self.workspace_record(id).await
    }
    /// Whether a recorded checkout's shared working tree is verified clean (origin
    /// checked; staged, unstaged and untracked changes all count as dirty).
    pub async fn checkout_clean(&self, id: Uuid, checkout: &starkbot_core::Checkout) -> Result<bool> {
        Ok(self.checkout_tree(id, checkout).await?["clean"] == true)
    }
    /// Verify a recorded checkout against Buildr's records and the actual git origin
    /// (and `branch` when given). Returns the helper data, including the current
    /// branch and HEAD. Read-only: never creates or switches a branch.
    pub(crate) async fn checkout_binding(
        &self,
        id: Uuid,
        checkout: &starkbot_core::Checkout,
        branch: Option<&str>,
    ) -> Result<Value> {
        self.checkout_present(id, checkout).await?;
        self.inspect_project(id, &checkout.dir, &checkout.repo, branch, false)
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
        self.checkout_present(id, checkout).await?;
        let data = self
            .checkout_helper(id, &checkout.dir, "tree", serde_json::json!({"repo":checkout.repo}), false)
            .await?;
        if data["repo"] != checkout.repo.as_str() || !data["clean"].is_boolean() {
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
        let data = self
            .checkout_helper(id, &checkout.dir, "switch", serde_json::json!({"repo":checkout.repo,"branch":branch}), true)
            .await?;
        if data["repo"] != checkout.repo.as_str() || data["branch"] != branch {
            bail!("remote project verification binding mismatch");
        }
        Ok(data)
    }
    async fn checkout_present(&self, id: Uuid, checkout: &starkbot_core::Checkout) -> Result<()> {
        self.owned_workspace(id).await?;
        let entries = self.workspace_repos(id).await?;
        if !entries.iter().any(|entry| {
            entry["dir"] == checkout.dir.as_str()
                && entry["repo_full_name"]
                    .as_str()
                    .is_some_and(|name| name.eq_ignore_ascii_case(&checkout.repo))
        }) {
            bail!(
                "checkout {} is no longer present in the workspace at {}",
                checkout.repo,
                checkout.dir
            );
        }
        Ok(())
    }
    pub(crate) async fn inspect_project(
        &self,
        id: Uuid,
        dir: &str,
        repo: &str,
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
        if (repo.is_empty() && !data["repo"].is_null())
            || (!repo.is_empty() && data["repo"] != repo)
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
