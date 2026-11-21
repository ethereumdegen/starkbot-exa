use crate::{
    AppState,
    store::{self, Fence},
};
use anyhow::{Result, bail};
use async_trait::async_trait;
use serde_json::{Value, json};
use sqlx::Row;
use starkbot_agent::{Runtime, ToolAction};
use starkbot_buildr::{IndeterminateError, RemoteError, RemoteEvents, ToolExecutor};
use starkbot_core::{Message, Permission, Session, ToolCall, ToolContext, ToolResult};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub struct RunRuntime {
    pub state: AppState,
    pub session: Session,
    pub fence: Fence,
    text: tokio::sync::Mutex<TextBatch>,
}
struct TextBatch {
    buffer: String,
    last_flush: Instant,
}
impl RunRuntime {
    pub fn new(state: AppState, session: Session, fence: Fence) -> Self {
        Self {
            state,
            session,
            fence,
            text: tokio::sync::Mutex::new(TextBatch {
                buffer: String::new(),
                last_flush: Instant::now() - Duration::from_millis(100),
            }),
        }
    }
    pub async fn flush_text(&self) -> Result<()> {
        let text = {
            let mut batch = self.text.lock().await;
            batch.last_flush = Instant::now();
            std::mem::take(&mut batch.buffer)
        };
        if !text.is_empty() {
            self.persist_event("text_delta", json!({"text":text}))
                .await?;
        }
        Ok(())
    }
    async fn persist_event(&self, kind: &str, data: Value) -> Result<()> {
        let data = if matches!(kind, "message" | "task_message")
            && data.get("message").is_some_and(Value::is_object)
        {
            let message: Message = serde_json::from_value(data["message"].clone())?;
            let mut data = data;
            data["message"] =
                serde_json::to_value(store::sanitize_message(&message, &self.state.config))?;
            data
        } else {
            store::sanitize(&data, &self.state.config)
        };
        let mut tx = self.fence.transaction().await?;
        if kind == "usage" {
            sqlx::query("UPDATE runs SET usage=jsonb_build_object('input_tokens',COALESCE((usage->>'input_tokens')::bigint,0)+$2,'output_tokens',COALESCE((usage->>'output_tokens')::bigint,0)+$3,'cache_read_tokens',COALESCE((usage->>'cache_read_tokens')::bigint,0)+$4,'cache_write_tokens',COALESCE((usage->>'cache_write_tokens')::bigint,0)+$5) WHERE id=$1")
                .bind(self.fence.run_id).bind(data["input_tokens"].as_u64().unwrap_or(0) as i64).bind(data["output_tokens"].as_u64().unwrap_or(0) as i64).bind(data["cache_read_tokens"].as_u64().unwrap_or(0) as i64).bind(data["cache_write_tokens"].as_u64().unwrap_or(0) as i64).execute(&mut *tx).await?;
        }
        store::append_event(&mut tx, self.fence.run_id, kind, data).await?;
        tx.commit().await?;
        Ok(())
    }
    async fn binding(&self) -> Result<ToolContext> {
        let mut tx = self.fence.transaction().await?;
        let workspace_id =
            sqlx::query_scalar("SELECT workspace_id FROM sessions WHERE id=$1 AND project_id=$2")
                .bind(self.session.id)
                .bind(self.session.project_id)
                .fetch_one(&mut *tx)
                .await?;
        Ok(ToolContext {
            session_id: self.session.id,
            run_id: self.fence.run_id,
            repo: self.session.repo.clone(),
            workspace_id,
            branch: self.session.branch.clone(),
        })
    }
    async fn complete(&self, call: &ToolCall, mut result: ToolResult) -> Result<ToolAction> {
        if self.state.shutdown.is_cancelled() {
            bail!("server shutdown leaves this tool pending for durable recovery");
        }
        result.content = store::sanitize(&result.content, &self.state.config);
        let value = serde_json::to_value(&result)?;
        let mut tx = self.fence.transaction().await?;
        let unresolved = store::unresolved_result(&result);
        sqlx::query(
            "UPDATE tool_invocations SET state=$4,result=$3 WHERE run_id=$1 AND call_id=$2",
        )
        .bind(self.fence.run_id)
        .bind(&call.id)
        .bind(&value)
        .bind(if unresolved {
            "indeterminate"
        } else {
            "completed"
        })
        .execute(&mut *tx)
        .await?;
        if let Some(job_id) = &result.remote_job_id {
            let remote = json!({"job_id":job_id,"tool_call_id":call.id,"phase":if unresolved {"unknown"}else{"completed"},"result":value});
            sqlx::query("UPDATE runs SET remote_job=COALESCE(remote_job,'{}'::jsonb)||$2::jsonb WHERE id=$1").bind(self.fence.run_id).bind(remote).execute(&mut *tx).await?;
        }
        let kind = if call.id.contains(":child:") {
            "task_tool_result"
        } else {
            "tool_result"
        };
        store::append_event(
            &mut tx,
            self.fence.run_id,
            kind,
            json!({"tool_call_id":call.id,"result":value}),
        )
        .await?;
        tx.commit().await?;
        Ok(ToolAction::Completed(result))
    }
    async fn pause(
        &self,
        call: &ToolCall,
        message: &str,
        indeterminate: bool,
    ) -> Result<ToolAction> {
        let mut tx = self.fence.transaction().await?;
        if indeterminate {
            sqlx::query(
                "UPDATE tool_invocations SET state='indeterminate' WHERE run_id=$1 AND call_id=$2",
            )
            .bind(self.fence.run_id)
            .bind(&call.id)
            .execute(&mut *tx)
            .await?;
        }
        store::append_event(&mut tx,self.fence.run_id,"error",json!({"tool_call_id":call.id,"code":if indeterminate {"indeterminate_mutation"}else{"dependency_blocked"},"message":message})).await?;
        tx.commit().await?;
        Ok(ToolAction::AwaitingInput(message.into()))
    }
}
#[async_trait]
impl Runtime for RunRuntime {
    async fn authorize_effect(&self) -> Result<()> {
        self.fence.effect_check().await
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
                if batch.buffer.len() < 512
                    && batch.last_flush.elapsed() < Duration::from_millis(100)
                {
                    return Ok(());
                }
                if let Some(cut) = batch.buffer.rfind(char::is_whitespace) {
                    let cut = cut
                        + batch.buffer[cut..]
                            .chars()
                            .next()
                            .map(char::len_utf8)
                            .unwrap_or(0);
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
            if let Some(text) = ready {
                if !text.is_empty() {
                    self.persist_event(kind, json!({"text":text})).await?;
                }
            }
            return Ok(());
        }
        self.flush_text().await?;
        self.persist_event(kind, data).await
    }
    async fn load_messages(&self) -> Result<Vec<Message>> {
        let mut tx = self.fence.transaction().await?;
        let context: Option<Value> = sqlx::query_scalar("SELECT context FROM sessions WHERE id=$1")
            .bind(self.session.id)
            .fetch_one(&mut *tx)
            .await?;
        if let Some(context) = context {
            return Ok(serde_json::from_value(context)?);
        }
        let values:Vec<Value>=sqlx::query_scalar("SELECT message FROM (SELECT id,message FROM messages WHERE session_id=$1 ORDER BY id DESC LIMIT 200) m ORDER BY id").bind(self.session.id).fetch_all(&mut *tx).await?;
        values
            .into_iter()
            .map(|v| Ok(serde_json::from_value(v)?))
            .collect()
    }
    async fn save_message(&self, message: &Message) -> Result<()> {
        if self.state.shutdown.is_cancelled() {
            bail!("server shutdown leaves the interrupted provider turn recoverable");
        }
        let mut message = message.clone();
        message.text = store::truncate(
            &store::redact_text(&message.text, &self.state.config),
            196_608,
        );
        let value = serde_json::to_value(message)?;
        if serde_json::to_vec(&value)?.len() > 524_288 {
            bail!("message exceeds storage bound");
        }
        let mut tx = self.fence.transaction().await?;
        let inserted=sqlx::query("INSERT INTO messages(session_id,run_id,message) VALUES($1,$2,$3) ON CONFLICT DO NOTHING RETURNING id").bind(self.session.id).bind(self.fence.run_id).bind(&value).fetch_optional(&mut *tx).await?;
        if inserted.is_some() {
            sqlx::query(
                "UPDATE sessions SET context=COALESCE(context,'[]'::jsonb)||$2::jsonb WHERE id=$1",
            )
            .bind(self.session.id)
            .bind(json!([value]))
            .execute(&mut *tx)
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }
    async fn replace_context(&self, messages: Vec<Message>) -> Result<()> {
        let value = serde_json::to_value(messages)?;
        if serde_json::to_vec(&value)?.len() > 1_048_576 {
            bail!("context exceeds storage bound");
        }
        let mut tx = self.fence.transaction().await?;
        sqlx::query("UPDATE sessions SET context=$2 WHERE id=$1")
            .bind(self.session.id)
            .bind(value)
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }
    async fn cancelled(&self) -> Result<bool> {
        let mut tx = self.fence.transaction().await?;
        if !store::run_authorized(&mut tx, self.fence.run_id).await? {
            return Ok(true);
        }
        Ok(
            sqlx::query_scalar("SELECT cancel_requested FROM runs WHERE id=$1")
                .bind(self.fence.run_id)
                .fetch_one(&mut *tx)
                .await?,
        )
    }
    async fn steering(&self) -> Result<Vec<Message>> {
        let mut tx = self.fence.transaction().await?;
        let rows=sqlx::query("SELECT * FROM steering WHERE run_id=$1 AND NOT consumed ORDER BY id LIMIT 32 FOR UPDATE").bind(self.fence.run_id).fetch_all(&mut *tx).await?;
        let mut messages = Vec::with_capacity(rows.len());
        for row in rows {
            let authorized = store::actor_authorized(
                &mut tx,
                self.session.project_id,
                row.try_get("user_id")?,
                row.try_get("membership_id")?,
                row.try_get("membership_version")?,
                row.try_get("credential_id")?,
                row.try_get::<Option<String>, _>("credential_kind")?
                    .as_deref(),
            )
            .await?;
            if !authorized {
                sqlx::query("UPDATE steering SET consumed=true WHERE id=$1")
                    .bind(row.try_get::<i64, _>("id")?)
                    .execute(&mut *tx)
                    .await?;
                store::append_event(&mut tx,self.fence.run_id,"steering_rejected",json!({"user_id":row.try_get::<Option<Uuid>,_>("user_id")?,"reason":"contributor authority revoked"})).await?;
                continue;
            }
            let text: String = row.try_get("message")?;
            let mut message = Message::text("user", &text);
            message.user_id = row.try_get("user_id")?;
            message.provider_data =
                Some(json!({"steering":true,"user_id":row.try_get::<Option<Uuid>,_>("user_id")?}));
            let value = serde_json::to_value(&message)?;
            sqlx::query("UPDATE steering SET consumed=true,accepted=true WHERE id=$1")
                .bind(row.try_get::<i64, _>("id")?)
                .execute(&mut *tx)
                .await?;
            messages.push(message);
            sqlx::query(
                "INSERT INTO messages(session_id,run_id,user_id,message) VALUES($1,$2,$3,$4)",
            )
            .bind(self.session.id)
            .bind(self.fence.run_id)
            .bind(row.try_get::<Option<Uuid>, _>("user_id")?)
            .bind(&value)
            .execute(&mut *tx)
            .await?;
            sqlx::query(
                "UPDATE sessions SET context=COALESCE(context,'[]'::jsonb)||$2::jsonb WHERE id=$1",
            )
            .bind(self.session.id)
            .bind(json!([value]))
            .execute(&mut *tx)
            .await?;
            store::append_event(
                &mut tx,
                self.fence.run_id,
                "message",
                json!({"message":value}),
            )
            .await?;
        }
        tx.commit().await?;
        Ok(messages)
    }
    async fn tool(&self, call: &ToolCall, cancel: &CancellationToken) -> Result<ToolAction> {
        if call.id.is_empty()
            || call.id.len() > 256
            || serde_json::to_vec(&call.arguments)?.len() > 65_536
        {
            return Ok(ToolAction::Completed(ToolResult::error(
                "tool call exceeds input bound",
            )));
        }
        let arguments = serde_json::to_string(&call.arguments)?;
        if store::redact_text(&arguments, &self.state.config) != arguments {
            return Ok(ToolAction::Completed(ToolResult::error(
                "Protected credential data in tool arguments was refused before approval or dispatch",
            )));
        }
        let permission = match ToolExecutor::permission(call) {
            Ok(p) => p,
            Err(e) => return Ok(ToolAction::Completed(ToolResult::error(e.to_string()))),
        };
        let context = self.binding().await?;
        let digest = store::digest(&serde_json::to_value(call)?)?;
        let mut tx = self.fence.transaction().await?;
        if store::has_unresolved(
            &mut *tx,
            self.session.id,
            Some(self.fence.run_id),
            Some(&call.id),
        )
        .await?
        {
            tx.commit().await?;
            return Ok(ToolAction::AwaitingInput("An earlier remote process/mutation has not been reconciled. No new tools will execute; reconcile its known job or inspect externally.".into()));
        }
        let existing=sqlx::query("SELECT digest,state,checkpoint,result FROM tool_invocations WHERE run_id=$1 AND call_id=$2").bind(self.fence.run_id).bind(&call.id).fetch_optional(&mut *tx).await?;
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
                return Ok(ToolAction::AwaitingInput("Remote mutation has an indeterminate outcome. Inspect the workspace/job externally and cancel this run; it will never be automatically repeated.".into()));
            }
            if state == "started" {
                let checkpoint: Option<Value> = row.try_get("checkpoint")?;
                recovering = checkpoint.as_ref().is_some_and(|v| {
                    v.get("job_id").and_then(Value::as_str).is_some()
                        || matches!(
                            v.get("phase").and_then(Value::as_str),
                            Some("completed" | "created")
                        )
                });
                if permission != Permission::Read && !recovering {
                    sqlx::query("UPDATE tool_invocations SET state='indeterminate' WHERE run_id=$1 AND call_id=$2").bind(self.fence.run_id).bind(&call.id).execute(&mut *tx).await?;
                    tx.commit().await?;
                    return self.pause(call,"A prior mutating request may have executed before interruption, but no recoverable job ID was saved. Inspect remotely; cancel this run rather than repeating it.",true).await;
                }
            }
        } else {
            sqlx::query("INSERT INTO tool_invocations(run_id,call_id,call,digest,permission,state,fence) VALUES($1,$2,$3,$4,$5,'prepared',$6)").bind(self.fence.run_id).bind(&call.id).bind(serde_json::to_value(call)?).bind(&digest).bind(format!("{permission:?}").to_lowercase()).bind(self.fence.token).execute(&mut *tx).await?;
        }
        if !recovering && !store::run_authorized(&mut tx, self.fence.run_id).await? {
            bail!("initiating authority or integration was revoked before tool dispatch");
        }
        if self.state.executor.is_none() {
            tx.commit().await?;
            return self.pause(call, "Remote coding tools require an active project Buildr connection. Connect Buildr in project settings, then start a new run; this run has no remote funding and no host command was executed.", false).await;
        }
        if !recovering {
            crate::integrations::execution_allowed(&mut tx, self.session.project_id)
                .await
                .map_err(|e| anyhow::anyhow!("{}", e.2))?;
        }
        let project_policy = crate::integrations::policy_in_tx(&mut tx, self.session.project_id)
            .await
            .map_err(|e| anyhow::anyhow!("{}", e.2))?;
        let policy = store::intersect_policy(&self.session.policy, &project_policy);
        if !policy.allows(&permission) && !recovering {
            let binding = store::approval_binding(&mut tx, self.fence.run_id, &context).await?;
            let approval_digest = store::digest(&json!({"call":call,"binding":binding}))?;
            let approval =
                sqlx::query("SELECT * FROM approvals WHERE run_id=$1 AND call_id=$2 FOR UPDATE")
                    .bind(self.fence.run_id)
                    .bind(&call.id)
                    .fetch_optional(&mut *tx)
                    .await?;
            if let Some(row) = approval {
                let status: String = row.try_get("status")?;
                let expires: chrono::DateTime<chrono::Utc> = row.try_get("expires_at")?;
                let approver = store::actor_authorized(
                    &mut tx,
                    self.session.project_id,
                    row.try_get("resolved_by")?,
                    row.try_get("approver_membership_id")?,
                    row.try_get("approver_membership_version")?,
                    row.try_get("approver_credential_id")?,
                    row.try_get::<Option<String>, _>("approver_credential_kind")?
                        .as_deref(),
                )
                .await?;
                let valid = row.try_get::<String, _>("digest")? == approval_digest
                    && expires > chrono::Utc::now()
                    && (status != "approved" || approver);
                if status == "denied" || status == "expired" || !valid {
                    if status != "denied" {
                        sqlx::query("UPDATE approvals SET status='expired' WHERE id=$1")
                            .bind(row.try_get::<Uuid, _>("id")?)
                            .execute(&mut *tx)
                            .await?;
                    }
                    tx.commit().await?;
                    return self.complete(call,ToolResult::error("Action was denied or its exact-action approval expired. Do not repeat this action without new owner input.")).await;
                }
                if status != "approved" {
                    tx.commit().await?;
                    return Ok(ToolAction::AwaitingInput(
                        "Awaiting exact-action approval".into(),
                    ));
                }
                sqlx::query("UPDATE approvals SET status='consumed' WHERE id=$1")
                    .bind(row.try_get::<Uuid, _>("id")?)
                    .execute(&mut *tx)
                    .await?;
            } else {
                let id = Uuid::new_v4();
                sqlx::query("INSERT INTO approvals(id,run_id,call_id,tool_call,digest,binding,status,expires_at) VALUES($1,$2,$3,$4,$5,$6,'pending',clock_timestamp()+interval '30 minutes')").bind(id).bind(self.fence.run_id).bind(&call.id).bind(serde_json::to_value(call)?).bind(approval_digest).bind(binding).execute(&mut *tx).await?;
                store::append_event(&mut tx,self.fence.run_id,"approval_requested",store::sanitize(&json!({"approval_id":id,"tool_call":call,"permission":format!("{permission:?}").to_lowercase()}),&self.state.config)).await?;
                tx.commit().await?;
                return Ok(ToolAction::AwaitingInput("Awaiting exact-action approval; shell permission includes arbitrary code and repository network access.".into()));
            }
        }
        if self.state.shutdown.is_cancelled() {
            bail!("server shutdown leaves pending calls recoverable");
        }
        if (cancel.is_cancelled()
            || sqlx::query_scalar::<_, bool>("SELECT cancel_requested FROM runs WHERE id=$1")
                .bind(self.fence.run_id)
                .fetch_one(&mut *tx)
                .await?)
            && !recovering
        {
            tx.commit().await?;
            let mut result = ToolResult::error("cancelled before remote dispatch");
            result.disposition = Some("cancelled_before_dispatch".into());
            return self.complete(call, result).await;
        }
        sqlx::query(
            "UPDATE tool_invocations SET state='started',fence=$3 WHERE run_id=$1 AND call_id=$2",
        )
        .bind(self.fence.run_id)
        .bind(&call.id)
        .bind(self.fence.token)
        .execute(&mut *tx)
        .await?;
        let kind = if call.id.contains(":child:") {
            "task_tool_start"
        } else {
            "tool_start"
        };
        store::append_event(
            &mut tx,
            self.fence.run_id,
            kind,
            store::sanitize(
                &json!({"call":call,"tool_call_id":call.id,"recovering":recovering}),
                &self.state.config,
            ),
        )
        .await?;
        tx.commit().await?;
        if recovering {
            self.fence.check().await?;
        } else {
            self.fence.effect_check().await?;
        }
        let executor = self
            .state
            .executor
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Buildr is not configured"))?;
        let sink = ToolSink {
            runtime: self,
            call_id: call.id.clone(),
            cancel: cancel.clone(),
        };
        match executor.execute(call, &context, cancel, &sink).await {
            Ok(result) => self.complete(call, result).await,
            Err(error) => {
                let saved = sink.checkpoint_state().await?;
                let created = saved.as_ref().is_some_and(|v| v["phase"] == "created");
                let polling = saved
                    .as_ref()
                    .is_some_and(|v| v["phase"] == "polling" && v["job_id"].is_string());
                let message = store::redact_text(&error.to_string(), &self.state.config);
                if created || polling {
                    return self.pause(call, &message, false).await;
                }
                if error.downcast_ref::<IndeterminateError>().is_some() {
                    return self.pause(call, &message, true).await;
                }
                let mut result = ToolResult::error(message);
                if error.downcast_ref::<RemoteError>().is_some_and(|e| {
                    matches!(e.status, 401 | 402 | 403 | 409 | 429 | 503)
                        || e.code.as_deref().is_some_and(|c| {
                            matches!(
                                c,
                                "not_linked"
                                    | "token_expired"
                                    | "upgrade_required"
                                    | "compute_exhausted"
                                    | "billing_suspended"
                            )
                        })
                }) {
                    result.disposition = Some("blocked_dependency".into());
                }
                self.complete(call, result).await
            }
        }
    }
}
struct ToolSink<'a> {
    runtime: &'a RunRuntime,
    call_id: String,
    cancel: CancellationToken,
}
#[async_trait]
impl RemoteEvents for ToolSink<'_> {
    async fn emit(&self, kind: &str, data: Value) -> Result<()> {
        Runtime::emit(self.runtime, kind, data).await
    }
    async fn bind_workspace(&self, id: Uuid) -> Result<()> {
        let runtime = self.runtime;
        runtime.fence.check().await?;
        runtime
            .state
            .buildr
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Buildr is not configured"))?
            .verify_workspace_reservation(id, &runtime.session.repo)
            .await?;
        let mut tx = runtime.fence.transaction().await?;
        let changed=sqlx::query("UPDATE sessions SET workspace_id=$2 WHERE id=$1 AND (workspace_id IS NULL OR workspace_id=$2)").bind(runtime.session.id).bind(id).execute(&mut *tx).await?.rows_affected();
        if changed != 1 {
            bail!("session is already bound to a different workspace");
        }
        store::append_event(
            &mut tx,
            runtime.fence.run_id,
            "workspace_bound",
            json!({"workspace_id":id,"binding":"reserved","repository_verified":false}),
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }
    async fn checkpoint(&self, state: Value) -> Result<()> {
        let mut tx = self.runtime.fence.transaction().await?;
        if state["phase"] == "dispatching" {
            if !store::run_authorized(&mut tx, self.runtime.fence.run_id).await? {
                bail!("initiating authority or connection revoked before remote effect");
            }
            crate::integrations::execution_allowed(&mut tx, self.runtime.session.project_id)
                .await
                .map_err(|e| anyhow::anyhow!("{}", e.2))?;
            let call: Value = sqlx::query_scalar(
                "SELECT call FROM tool_invocations WHERE run_id=$1 AND call_id=$2",
            )
            .bind(self.runtime.fence.run_id)
            .bind(&self.call_id)
            .fetch_one(&mut *tx)
            .await?;
            let call: ToolCall = serde_json::from_value(call)?;
            let permission = ToolExecutor::permission(&call)?;
            let allowed =
                crate::integrations::policy_in_tx(&mut tx, self.runtime.session.project_id)
                    .await
                    .map_err(|e| anyhow::anyhow!("{}", e.2))?;
            if !store::intersect_policy(&self.runtime.session.policy, &allowed).allows(&permission)
            {
                let approval = sqlx::query(
                    "SELECT digest,status,expires_at FROM approvals WHERE run_id=$1 AND call_id=$2",
                )
                .bind(self.runtime.fence.run_id)
                .bind(&self.call_id)
                .fetch_optional(&mut *tx)
                .await?;
                let Some(approval) = approval else {
                    bail!("project policy changed; exact-action approval is now required");
                };
                let workspace_id =
                    sqlx::query_scalar("SELECT workspace_id FROM sessions WHERE id=$1")
                        .bind(self.runtime.session.id)
                        .fetch_one(&mut *tx)
                        .await?;
                let context = ToolContext {
                    session_id: self.runtime.session.id,
                    run_id: self.runtime.fence.run_id,
                    repo: self.runtime.session.repo.clone(),
                    workspace_id,
                    branch: self.runtime.session.branch.clone(),
                };
                let binding =
                    store::approval_binding(&mut tx, self.runtime.fence.run_id, &context).await?;
                let digest = store::digest(&json!({"call":call,"binding":binding}))?;
                if approval.try_get::<String, _>("status")? != "consumed"
                    || approval.try_get::<chrono::DateTime<chrono::Utc>, _>("expires_at")?
                        <= chrono::Utc::now()
                    || approval.try_get::<String, _>("digest")? != digest
                {
                    bail!("exact-action approval expired or binding changed before dispatch");
                }
            }
            let requested: bool =
                sqlx::query_scalar("SELECT cancel_requested FROM runs WHERE id=$1")
                    .bind(self.runtime.fence.run_id)
                    .fetch_one(&mut *tx)
                    .await?;
            if requested || self.cancel.is_cancelled() {
                bail!("cancelled before new remote effect");
            }
        }
        sqlx::query("UPDATE tool_invocations SET checkpoint=$3 WHERE run_id=$1 AND call_id=$2")
            .bind(self.runtime.fence.run_id)
            .bind(&self.call_id)
            .bind(&state)
            .execute(&mut *tx)
            .await?;
        if state["phase"] == "created" {
            store::append_event(&mut tx,self.runtime.fence.run_id,"workspace_created",json!({"tool_call_id":self.call_id,"workspace_id":state["workspace_id"],"binding":"pending_verification"})).await?;
        }
        if state["job_id"].is_string() || state["result"]["remote_job_id"].is_string() {
            let mut remote = store::sanitize(&state, &self.runtime.state.config);
            if let Some(job_id) = state["result"]["remote_job_id"].as_str() {
                remote["job_id"] = json!(job_id);
            }
            sqlx::query("UPDATE runs SET remote_job=$2 WHERE id=$1")
                .bind(self.runtime.fence.run_id)
                .bind(remote)
                .execute(&mut *tx)
                .await?;
        }
        tx.commit().await?;
        Ok(())
    }
    async fn checkpoint_state(&self) -> Result<Option<Value>> {
        let mut tx = self.runtime.fence.transaction().await?;
        Ok(sqlx::query_scalar(
            "SELECT checkpoint FROM tool_invocations WHERE run_id=$1 AND call_id=$2",
        )
        .bind(self.runtime.fence.run_id)
        .bind(&self.call_id)
        .fetch_one(&mut *tx)
        .await?)
    }
}

pub fn configured_runtime(state: AppState, session: Session, fence: Fence) -> Arc<RunRuntime> {
    Arc::new(RunRuntime::new(state, session, fence))
}
