use super::*;
use sha2::{Digest, Sha256};

fn operation_id(context: &ToolContext, arguments: &Value) -> Result<Uuid> {
    let digest = Sha256::digest(serde_json::to_vec(&json!({
        "protocol":"starkbot-checkout-publication-v1","session_id":context.session_id,
        "workspace_id":context.workspace_id,"arguments":arguments
    }))?);
    let mut bytes = [0u8;16];
    bytes.copy_from_slice(&digest[..16]);
    // RFC 9562 UUIDv8: deterministic SHA256-derived operation identity.
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    Ok(Uuid::from_bytes(bytes))
}

#[derive(Debug, thiserror::Error)]
#[error("source changed before Git preparation; obtain approval for a new snapshot")]
struct StaleSource;

fn valid_git_sha(sha: &str) -> bool {
    matches!(sha.len(), 40 | 64) && sha.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}
fn verify_identity(publication: &Value, name: &str, branch: &str, sha: &str) -> Result<()> {
    let full_name = publication["repo_full_name"].as_str().context("publication omitted repository name")?;
    let (owner, repository) = full_name.split_once('/')
        .context("publication repository name is not owner/name")?;
    if owner.is_empty() || repository.contains('/') || !repository.eq_ignore_ascii_case(name)
        || publication["repository_id"].as_i64().is_none_or(|id| id <= 0)
        || publication["html_url"] != format!("https://github.com/{full_name}")
        || publication["branch"] != branch || publication["expected_head"] != sha
        || publication["observed_remote_sha"] != sha || !valid_git_sha(sha) {
        bail!("publication success did not prove the exact approved repository and remote SHA");
    }
    Ok(())
}
impl ToolExecutor {
    async fn publication_helper(&self, id: Uuid, dir: &str, operation: &str, args: &Value) -> Result<Value> {
        let cmd = helper_command(dir, operation, args)?;
        let response = self.client.request_with_effect("POST",
            &format!("/api/v1/workspaces/{id}/exec"),
            Some(&json!({"cmd":cmd,"repo":dir})), operation == "publication_prepare").await?;
        let result = crate::tools::parse_helper_output(response["output"].as_str()
            .context("publication helper omitted output")?)?;
        if response["exit_code"] != 0 || result["ok"] != true {
            if result["code"] == "stale_snapshot" { return Err(StaleSource.into()); }
            bail!("publication preparation refused ({}): {}",
                result["code"].as_str().unwrap_or("remote_error"),
                result["error"].as_str().unwrap_or("inspect the workspace; do not initialize or commit manually"));
        }
        Ok(result["data"].clone())
    }
    /// Publish the workspace's unpublished `app` checkout to a new GitHub repository
    /// under its working-tree lease. The durable journal, exact approval and stable
    /// idempotency key make every interruption resumable with identical arguments; on
    /// verified success the new remote is recorded on the checkout.
    pub(super) async fn publish_repository(
        &self, call: &ToolCall, context: &ToolContext,
        cancel: &CancellationToken, sink: &dyn RemoteEvents,
    ) -> Result<ToolResult> {
        let a: PublishRepository = parse(call)?;
        let arguments = serde_json::to_value(&a)?;
        let id = context.workspace_id.context("publication requires the bot's ready workspace; call workspace_create first")?;
        let checkout = resolve_checkout(Some(&a.repo), context)?;
        let dir = checkout.dir.clone();
        let branch = format!("starkbot/{}", context.session_id);
        let saved = sink.publication_state(id).await?;
        let mut state = if let Some(state) = saved {
            if state["workspace_id"] != json!(id) || state["dir"] != dir || state["branch"] != branch {
                bail!("durable publication workspace, checkout or owned branch binding changed");
            }
            if state["stage"] != "succeeded" && checkout.lease_session_id != Some(context.session_id) {
                bail!("the working-tree lease of checkout {dir} moved during this publication; reconcile the original operation");
            }
            if state["arguments"] == arguments {
                state
            } else if state["publication"]["status"] == "failed"
                && state["publication"]["phase"] == "preflight"
                && state["publication"].get("repository_id").is_some_and(Value::is_null)
                && state["expected_head"].as_str().is_some_and(valid_git_sha)
                && state["arguments"]["repo"] == arguments["repo"]
                && state["arguments"]["expected_snapshot"] == arguments["expected_snapshot"]
                && state["arguments"]["commit_message"] == arguments["commit_message"] {
                // Only authoritative terminal no-create evidence permits a new
                // approved destination. Keep the exact prepared commit/history.
                json!({"phase":"publication","stage":"prepared","operation_id":operation_id(context,&arguments)?,
                    "previous_operation_id":state["operation_id"],"previous_publication":state["publication"],
                    "workspace_id":id,"dir":dir,"branch":branch,"arguments":arguments,"expected_head":state["expected_head"]})
            } else {
                bail!("publication already owns this source; resume its exact saved arguments. A different destination is allowed only after authoritative failed/preflight/no-created-repository evidence, with the same prepared source and commit message");
            }
        } else {
            if let Some(remote) = &checkout.repo {
                bail!("checkout {dir} already has remote {remote}; publish_repository publishes only the workspace's unpublished app checkout");
            }
            // Verifies the plain directory and takes its working-tree lease.
            self.leased_dir(id, context, Some(&dir), call, cancel, sink).await?;
            let snapshot = self.publication_helper(id, &dir, "publication_snapshot", &json!({})).await?;
            if snapshot["snapshot"] != a.expected_snapshot {
                return Ok(ToolResult::error("Source changed since approval. Run publication_snapshot and request approval for the new digest; nothing was prepared or published."));
            }
            json!({"phase":"publication","stage":"preparing","operation_id":operation_id(context, &arguments)?,
                "workspace_id":id,"dir":dir,"branch":branch,"arguments":arguments})
        };
        if state["stage"] == "succeeded" {
            let publication = state["publication"].clone();
            verify_identity(&publication, &a.name, &branch,
                state["expected_head"].as_str().context("prepared SHA missing")?)?;
            sink.publish_checkout(id, &dir, &publication).await?;
            return Ok(ToolResult::success(publication));
        }
        state["tool_call_id"] = json!(call.id);
        state["effect"] = json!(true);
        // Persist the operation before remote effects. The helper independently
        // journals deterministic preparation, so a lost exec response is recoverable.
        sink.checkpoint(state.clone()).await?;
        if cancel.is_cancelled() { bail!("publication paused before preparation; resume exact arguments"); }
        if state["expected_head"].is_null() {
            let prepared = match self.publication_helper(id, &dir, "publication_prepare", &json!({
                "operation_id":state["operation_id"],"branch":branch,
                "expected_snapshot":a.expected_snapshot,"commit_message":a.commit_message
            })).await {
                Ok(prepared) => prepared,
                Err(error) if error.downcast_ref::<StaleSource>().is_some() => {
                    state["stage"] = json!("abandoned");
                    state["effect"] = json!(false);
                    sink.checkpoint(state).await?;
                    return Ok(ToolResult::error(error.to_string()));
                }
                Err(error) => return Err(error),
            };
            let sha = prepared["expected_head"].as_str().context("prepared commit omitted SHA")?;
            if !valid_git_sha(sha) || prepared["branch"] != branch {
                bail!("prepared commit identity was invalid; reconcile this publication");
            }
            state["expected_head"] = json!(sha);
            state["stage"] = json!("prepared");
            state["effect"] = json!(false);
            sink.checkpoint(state.clone()).await?;
        }
        let operation: Uuid = serde_json::from_value(state["operation_id"].clone())?;
        let base = format!("/api/v1/workspaces/{id}");
        let mut publication = if let Some(publication_id) = state["publication"]["id"].as_str() {
            let publication_id = Uuid::parse_str(publication_id)?;
            state["effect"] = json!(true);
            sink.checkpoint(state.clone()).await?;
            self.client.request("GET", &format!("{base}/publications/{publication_id}"), None).await?
        } else {
            state["effect"] = json!(true);
            sink.checkpoint(state.clone()).await?;
            self.client.request_idempotent("POST", &format!("{base}/repos/{dir}/publish"),
                &json!({"installation_id":a.installation_id,"name":a.name,"visibility":a.visibility,
                    "description":a.description,"branch":branch,"expected_head":state["expected_head"]}),
                operation).await?
        };
        let deadline = tokio::time::Instant::now() + Duration::from_secs(120);
        loop {
            let publication_id: Uuid = serde_json::from_value(publication["id"].clone())
                .context("publication omitted its durable ID; replay only the same idempotency key")?;
            if publication["workspace_id"] != json!(id) || publication["dir"] != dir
                || publication["branch"] != branch || publication["expected_head"] != state["expected_head"] {
                bail!("authoritative publication source binding mismatch");
            }
            state["publication"] = publication.clone();
            state["stage"] = json!("observing");
            state["effect"] = json!(false);
            sink.checkpoint(state.clone()).await?;
            sink.emit("publication", publication.clone()).await?;
            match publication["status"].as_str() {
                Some("succeeded") => {
                    verify_identity(&publication, &a.name, &branch,
                        state["expected_head"].as_str().context("prepared SHA missing")?)?;
                    sink.publish_checkout(id, &dir, &publication).await?;
                    state["stage"] = json!("succeeded");
                    sink.checkpoint(state).await?;
                    return Ok(ToolResult::success(publication));
                }
                Some("queued" | "running") if !cancel.is_cancelled()
                    && tokio::time::Instant::now() < deadline => {}
                Some("queued" | "running" | "blocked" | "failed" | "needs_reconciliation") => {
                    return Ok(ToolResult::success(json!({"publication":publication,
                        "continuation":"Publication is not verified. Ordinary source effects remain fenced. Resolve the reported dependency and repeat exactly the same arguments. Only failed + phase=preflight + repository_id=null proves no creation and allows a newly approved destination while preserving expected_snapshot and commit_message. Unknown creation never permits a new destination. Do not clone, initialize, commit manually, or force push."})));
                }
                _ => bail!("unknown publication status; preserve and reconcile this operation"),
            }
            tokio::select! {
                _ = cancel.cancelled() => return Ok(ToolResult::success(json!({
                    "publication":publication,"continuation":"Observation stopped, not publication. Resume publish_repository with identical arguments."}))),
                _ = tokio::time::sleep(Duration::from_secs(2)) => {}
            }
            state["effect"] = json!(true);
            sink.checkpoint(state.clone()).await?;
            publication = self.client.request("GET", &format!("{base}/publications/{publication_id}"), None).await?;
        }
    }
}
