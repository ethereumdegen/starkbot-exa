use crate::config::Config;
use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Postgres, Row, Transaction, postgres::PgRow};
use starkbot_core::{Event, Message, Run, Session, ToolCall, ToolResult};
use uuid::Uuid;

pub const EVENT_BUDGET: i64 = 16 * 1024 * 1024;
pub fn session(row: &PgRow) -> Result<Session, sqlx::Error> {
    Ok(Session {
        id: row.try_get("id")?,
        repo: row.try_get("repo")?,
        provider: row.try_get("provider")?,
        model: row.try_get("model")?,
        workspace_id: row.try_get("workspace_id")?,
        branch: row.try_get("branch")?,
        policy: serde_json::from_value(row.try_get("policy")?)
            .map_err(|e| sqlx::Error::Decode(Box::new(e)))?,
        created_at: row.try_get("created_at")?,
    })
}
pub fn run(row: &PgRow) -> Result<Run, sqlx::Error> {
    let status: String = row.try_get("status")?;
    Ok(Run {
        id: row.try_get("id")?,
        session_id: row.try_get("session_id")?,
        status: serde_json::from_value(json!(status))
            .map_err(|e| sqlx::Error::Decode(Box::new(e)))?,
        final_text: row.try_get("final_text")?,
        error: row.try_get("error")?,
        usage: serde_json::from_value(row.try_get("usage")?)
            .map_err(|e| sqlx::Error::Decode(Box::new(e)))?,
        remote_job: row.try_get("remote_job")?,
        created_at: row.try_get("created_at")?,
    })
}
pub fn event(row: &PgRow) -> Result<Event, sqlx::Error> {
    Ok(Event {
        id: row.try_get("id")?,
        run_id: row.try_get("run_id")?,
        kind: row.try_get("kind")?,
        data: row.try_get("data")?,
        created_at: row.try_get("created_at")?,
    })
}
pub fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.into();
    }
    let mut end = max.min(s.len());
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n[output truncated]", &s[..end])
}
pub fn redact_text(text: &str, config: &Config) -> String {
    let mut out = text.to_owned();
    for secret in &config.secrets {
        if !secret.is_empty() {
            out = out.replace(secret, "[REDACTED]");
        }
    }
    // Control/Buildr keys and common provider keys must not survive traces even when not server-held.
    for prefix in ["sbe_", "bsk_", "sk-", "sk-ant-"] {
        let mut offset = 0;
        while let Some(found) = out[offset..].find(prefix) {
            let start = offset + found;
            let end = out[start..]
                .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '-')))
                .map(|n| start + n)
                .unwrap_or(out.len());
            if end - start > prefix.len() + 7 {
                out.replace_range(start..end, "[REDACTED]");
                offset = start + 10;
            } else {
                offset = end;
            }
        }
    }
    out
}
pub fn sanitize(value: &Value, config: &Config) -> Value {
    fn inner(value: &Value, config: &Config, depth: usize) -> Value {
        if depth > 16 {
            return json!("[depth bounded]");
        }
        match value {
            Value::String(s) => json!(truncate(&redact_text(s, config), 32_768)),
            Value::Array(v) => Value::Array(
                v.iter()
                    .take(256)
                    .map(|v| inner(v, config, depth + 1))
                    .collect(),
            ),
            Value::Object(v) => Value::Object(
                v.iter()
                    .take(256)
                    .map(|(k, v)| {
                        let lower = k.to_ascii_lowercase();
                        let secret = matches!(
                            lower.as_str(),
                            "authorization"
                                | "api_key"
                                | "apikey"
                                | "access_token"
                                | "refresh_token"
                                | "password"
                                | "secret"
                        );
                        (
                            k.clone(),
                            if secret {
                                json!("[REDACTED]")
                            } else {
                                inner(v, config, depth + 1)
                            },
                        )
                    })
                    .collect(),
            ),
            _ => value.clone(),
        }
    }
    let value = inner(value, config, 0);
    let encoded = serde_json::to_string(&value).unwrap_or_default();
    if encoded.len() > 196_608 {
        json!({"truncated":true,"excerpt":truncate(&encoded,131_072)})
    } else {
        value
    }
}
pub fn sanitize_call(call: &ToolCall, config: &Config) -> ToolCall {
    ToolCall {
        id: redact_text(&call.id, config),
        name: redact_text(&call.name, config),
        arguments: sanitize(&call.arguments, config),
    }
}
pub fn sanitize_message(message: &Message, config: &Config) -> Message {
    let mut message = message.clone();
    message.text = truncate(&redact_text(&message.text, config), 196_608);
    message.tool_calls = message
        .tool_calls
        .iter()
        .map(|call| sanitize_call(call, config))
        .collect();
    message.tool_call_id = message
        .tool_call_id
        .as_ref()
        .map(|id| redact_text(id, config));
    message.provider_data = message
        .provider_data
        .as_ref()
        .map(|data| sanitize(data, config));
    message
}
pub fn unresolved_disposition(disposition: Option<&str>) -> bool {
    !matches!(
        disposition,
        None | Some(
            "remote_finished"
                | "remote_not_started"
                | "cancelled_before_dispatch"
                | "blocked_dependency"
        )
    )
}
pub fn unresolved_result(result: &ToolResult) -> bool {
    unresolved_disposition(result.disposition.as_deref())
        || (result.remote_job_id.is_some()
            && !matches!(
                result.disposition.as_deref(),
                Some("remote_finished" | "remote_not_started")
            ))
}
/// Queries only indexed session/run journals and returns one boolean, regardless of history size.
pub async fn has_unresolved(
    connection: &mut sqlx::PgConnection,
    session_id: Uuid,
    exclude_run: Option<Uuid>,
    exclude_call: Option<&str>,
) -> Result<bool> {
    Ok(sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM tool_invocations i JOIN runs r ON r.id=i.run_id WHERE r.session_id=$1 AND ($2::uuid IS NULL OR i.run_id<>$2 OR i.call_id<>$3) AND (COALESCE(i.result->>'disposition','') NOT IN ('','remote_finished','remote_not_started','cancelled_before_dispatch','blocked_dependency') OR COALESCE(i.checkpoint#>>'{result,disposition}','') NOT IN ('','remote_finished','remote_not_started','cancelled_before_dispatch','blocked_dependency') OR (i.result->>'remote_job_id' IS NOT NULL AND COALESCE(i.result->>'disposition','') NOT IN ('remote_finished','remote_not_started')) OR (i.checkpoint#>>'{result,remote_job_id}' IS NOT NULL AND COALESCE(i.checkpoint#>>'{result,disposition}','') NOT IN ('remote_finished','remote_not_started')) OR ((i.state='indeterminate' OR (i.state='started' AND i.permission<>'read')) AND NOT (COALESCE(i.checkpoint->>'phase','')='completed' AND COALESCE(jsonb_typeof(i.checkpoint->'result'),'')='object' AND COALESCE(i.checkpoint#>>'{result,disposition}','') IN ('','remote_finished','remote_not_started','cancelled_before_dispatch','blocked_dependency')))))")
        .bind(session_id).bind(exclude_run).bind(exclude_call).fetch_one(connection).await?)
}
pub fn digest(value: &Value) -> Result<String> {
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(value)?)))
}
pub async fn append_event(
    tx: &mut Transaction<'_, Postgres>,
    run_id: Uuid,
    kind: &str,
    data: Value,
) -> Result<()> {
    let bytes = serde_json::to_vec(&data)?.len() as i64;
    let row=sqlx::query("UPDATE runs SET event_bytes=event_bytes+$2 WHERE id=$1 AND event_bytes+$2 <= $3 RETURNING id").bind(run_id).bind(bytes).bind(EVENT_BUDGET).fetch_optional(&mut **tx).await?;
    if row.is_some() {
        sqlx::query("INSERT INTO events(run_id,kind,data) VALUES($1,$2,$3)")
            .bind(run_id)
            .bind(kind)
            .bind(data)
            .execute(&mut **tx)
            .await?;
    } else {
        let first = sqlx::query(
            "UPDATE runs SET output_limited=true WHERE id=$1 AND NOT output_limited RETURNING id",
        )
        .bind(run_id)
        .fetch_optional(&mut **tx)
        .await?;
        if first.is_some() {
            sqlx::query("INSERT INTO events(run_id,kind,data) VALUES($1,'output_limit',$2)").bind(run_id).bind(json!({"message":"event output limit reached; finalized messages remain available"})).execute(&mut **tx).await?;
        }
        if matches!(kind, "run_end" | "approval_requested" | "error") {
            sqlx::query("INSERT INTO events(run_id,kind,data) VALUES($1,$2,$3)")
                .bind(run_id)
                .bind(kind)
                .bind(data)
                .execute(&mut **tx)
                .await?;
        }
    }
    Ok(())
}
#[derive(Clone)]
pub struct Fence {
    pub pool: PgPool,
    pub run_id: Uuid,
    pub holder: Uuid,
    pub token: i64,
}
impl Fence {
    pub async fn transaction(&self) -> Result<Transaction<'_, Postgres>> {
        tokio::time::timeout(std::time::Duration::from_secs(5), self.transaction_inner())
            .await
            .context("execution fence check timed out")?
    }
    async fn transaction_inner(&self) -> Result<Transaction<'_, Postgres>> {
        let mut tx = self.pool.begin().await?;
        let valid:bool=sqlx::query_scalar("SELECT holder=$1 AND token=$2 AND run_id=$3 AND expires_at>clock_timestamp()+interval '3 seconds' FROM scheduler_lease WHERE singleton FOR UPDATE")
            .bind(self.holder).bind(self.token).bind(self.run_id).fetch_one(&mut *tx).await?;
        if !valid {
            bail!("execution lease lost");
        }
        let row = sqlx::query("SELECT fence,status FROM runs WHERE id=$1 FOR UPDATE")
            .bind(self.run_id)
            .fetch_one(&mut *tx)
            .await?;
        if row.try_get::<i64, _>("fence")? != self.token
            || row.try_get::<String, _>("status")? != "running"
        {
            bail!("execution fenced");
        }
        Ok(tx)
    }
    pub async fn check(&self) -> Result<()> {
        self.transaction()
            .await?
            .commit()
            .await
            .context("checking execution fence")
    }
}
pub async fn events(
    pool: &PgPool,
    run_id: Uuid,
    after: i64,
    limit: i64,
) -> Result<Vec<Event>, sqlx::Error> {
    sqlx::query("SELECT id,run_id,kind,data,created_at FROM events WHERE run_id=$1 AND id>$2 ORDER BY id LIMIT $3").bind(run_id).bind(after).bind(limit).fetch_all(pool).await?.iter().map(event).collect()
}

/// Complete only orphaned calls belonging to terminal runs. This never invokes a tool.
/// A new run must not adopt old call IDs into its own effect journal.
pub async fn repair_terminal_tools(
    tx: &mut Transaction<'_, Postgres>,
    session_id: Uuid,
) -> Result<()> {
    let context: Option<Value> =
        sqlx::query_scalar("SELECT context FROM sessions WHERE id=$1 FOR UPDATE")
            .bind(session_id)
            .fetch_one(&mut **tx)
            .await?;
    let Some(context) = context else {
        return Ok(());
    };
    let mut messages: Vec<Message> = serde_json::from_value(context)?;
    let mut pending = std::collections::BTreeSet::new();
    for message in &messages {
        for call in &message.tool_calls {
            pending.insert(call.id.clone());
        }
        if let Some(id) = &message.tool_call_id {
            pending.remove(id);
        }
    }
    let mut repaired = false;
    for call_id in pending {
        let origin=sqlx::query("SELECT m.run_id,r.status,r.remote_job,i.state,i.permission,i.result,i.checkpoint FROM messages m JOIN runs r ON r.id=m.run_id LEFT JOIN tool_invocations i ON i.run_id=m.run_id AND i.call_id=$2 WHERE m.session_id=$1 AND m.message->>'role'='assistant' AND m.message->'tool_calls' @> jsonb_build_array(jsonb_build_object('id',$2::text)) ORDER BY m.id DESC LIMIT 1")
            .bind(session_id).bind(&call_id).fetch_optional(&mut **tx).await?;
        let Some(origin) = origin else {
            bail!("pending assistant tool call has no durable originating message");
        };
        let status: String = origin.try_get("status")?;
        if !matches!(status.as_str(), "succeeded" | "failed" | "cancelled") {
            continue;
        }
        let run_id: Uuid = origin.try_get("run_id")?;
        let state: Option<String> = origin.try_get("state")?;
        let checkpoint: Option<Value> = origin.try_get("checkpoint")?;
        let saved:Option<Value>=origin.try_get::<Option<Value>,_>("result")?
            .or_else(||checkpoint.as_ref().filter(|v|v["phase"]=="completed").and_then(|v|v.get("result")).filter(|v|v.is_object()).cloned())
            .or_else(||checkpoint.as_ref().filter(|v|v["phase"]=="created").map(|v|json!({"content":{"workspace_id":v["workspace_id"],"workspace":v["workspace"],"binding_status":"not_bound_on_interruption","message":"The remote workspace was created and retained; ownership/repository binding was not completed. Inspect or bind this exact resource explicitly; it was not deleted or reprovisioned."},"is_error":true,"remote_job_id":null,"disposition":null})));
        let known = saved.is_some();
        let result = if known {
            serde_json::from_value(saved.unwrap_or(Value::Null))?
        } else {
            let remote: Option<Value> = origin
                .try_get::<Option<Value>, _>("remote_job")?
                .filter(|v| v["tool_call_id"].as_str() == Some(call_id.as_str()));
            let remote_job_id = checkpoint
                .as_ref()
                .and_then(|v| {
                    v["job_id"]
                        .as_str()
                        .or_else(|| v["result"]["remote_job_id"].as_str())
                })
                .or_else(|| remote.as_ref().and_then(|v| v["job_id"].as_str()))
                .map(str::to_owned);
            let dispatched = matches!(state.as_deref(), Some("started" | "indeterminate"));
            let permission: Option<String> = origin.try_get("permission")?;
            let disposition = if dispatched
                && permission.as_deref() == Some("read")
                && state.as_deref() != Some("indeterminate")
            {
                None
            } else {
                Some(
                    if dispatched {
                        "interrupted_remote_unknown"
                    } else {
                        "cancelled_before_dispatch"
                    }
                    .into(),
                )
            };
            ToolResult {
                content: json!({"error":format!("The originating run ended ({status}) before this tool result was recorded. This call will not be replayed. A dispatched remote operation may still be running or may have completed; inspect remote evidence before attempting it again."),"originating_run_id":run_id,"dispatched_or_indeterminate":dispatched,"remote_job":remote}),
                is_error: true,
                remote_job_id,
                disposition,
            }
        };
        let value = serde_json::to_value(&result)?;
        if known {
            sqlx::query(
                "UPDATE tool_invocations SET state=$3,result=$4 WHERE run_id=$1 AND call_id=$2",
            )
            .bind(run_id)
            .bind(&call_id)
            .bind(if unresolved_result(&result) {
                "indeterminate"
            } else {
                "completed"
            })
            .bind(&value)
            .execute(&mut **tx)
            .await?;
        }
        let mut message = Message::text("tool", serde_json::to_string(&result)?);
        message.tool_call_id = Some(call_id.clone());
        message.is_error = result.is_error;
        let encoded = serde_json::to_value(&message)?;
        let inserted=sqlx::query("INSERT INTO messages(session_id,run_id,message) VALUES($1,$2,$3) ON CONFLICT DO NOTHING RETURNING id").bind(session_id).bind(run_id).bind(&encoded).fetch_optional(&mut **tx).await?;
        if inserted.is_some() {
            if !known {
                append_event(
                    tx,
                    run_id,
                    "tool_result",
                    json!({"tool_call_id":call_id,"result":value,"recovered_terminal":true}),
                )
                .await?;
            }
            append_event(
                tx,
                run_id,
                "message",
                json!({"message":encoded,"recovered_terminal":true}),
            )
            .await?;
            messages.push(message);
            repaired = true;
        }
        sqlx::query("UPDATE approvals SET status='denied' WHERE run_id=$1 AND call_id=$2 AND status IN ('pending','approved')").bind(run_id).bind(&call_id).execute(&mut **tx).await?;
    }
    if repaired {
        sqlx::query("UPDATE sessions SET context=$2 WHERE id=$1")
            .bind(session_id)
            .bind(serde_json::to_value(messages)?)
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}
