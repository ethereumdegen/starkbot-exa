//! Durable run state shared by the API, the runtime and the scheduler. Every write runs in
//! a `BEGIN IMMEDIATE` transaction on the single writer (`Db::write`), so there are no row
//! locks: invariants (fence token, status, version) are re-checked inside the transaction.
use crate::{
    config::Config,
    db::{self, Db, RowExt, Tx},
};
use anyhow::{Context, Result, bail};
use chrono::{Datelike, TimeZone, Utc};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use sqlx::{Row, SqliteConnection, sqlite::SqliteRow};
use starkbot_core::{Event, Message, Run, Session, ToolCall, ToolResult};
use uuid::Uuid;

pub const EVENT_BUDGET: i64 = 16 * 1024 * 1024;
fn decode<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, sqlx::Error> {
    serde_json::from_value(value).map_err(|e| sqlx::Error::Decode(Box::new(e)))
}
pub fn session(row: &SqliteRow) -> Result<Session, sqlx::Error> {
    Ok(Session {
        id: row.uuid("id")?,
        bot_id: row.uuid("bot_id")?,
        user_id: row.opt_uuid("user_id")?,
        title: row.try_get("title")?,
        task_id: row.opt_uuid("task_id")?,
        archived: row.try_get("archived")?,
        run_status: row
            .try_get::<Option<String>, _>("run_status")?
            .map(|status| decode(json!(status)))
            .transpose()?,
        updated_at: row.time("updated_at")?,
        provider: row.try_get("provider")?,
        model: row.try_get("model")?,
        workspace_id: row.opt_uuid("workspace_id")?,
        policy: decode(row.try_get("policy")?)?,
        created_at: row.time("created_at")?,
        mode: starkbot_core::SessionMode::parse(row.try_get("mode")?)
            .ok_or_else(|| sqlx::Error::Decode("invalid session mode".into()))?,
        auto_approve: row.try_get("auto_approve")?,
    })
}
/// Live todo list from process memory: `(revision, phases)`; `(0, [])` when none.
pub fn todo(state: &crate::AppState, session: Uuid) -> (u64, Vec<starkbot_core::TodoPhase>) {
    let todos = state.todos.lock().unwrap_or_else(|e| e.into_inner());
    todos.get(&session).cloned().unwrap_or_default()
}
/// Replaces a session's live todo list and returns its new revision.
pub fn set_todo(state: &crate::AppState, session: Uuid, phases: Vec<starkbot_core::TodoPhase>) -> u64 {
    let mut todos = state.todos.lock().unwrap_or_else(|e| e.into_inner());
    let entry = todos.entry(session).or_default();
    entry.0 += 1;
    entry.1 = phases;
    entry.0
}
/// Replaces the list only if its revision is still `expected`; returns the new revision.
pub fn compare_set_todo(
    state: &crate::AppState,
    session: Uuid,
    expected: u64,
    phases: Vec<starkbot_core::TodoPhase>,
) -> Option<u64> {
    let mut todos = state.todos.lock().unwrap_or_else(|e| e.into_inner());
    let entry = todos.entry(session).or_default();
    if entry.0 != expected {
        return None;
    }
    entry.0 += 1;
    entry.1 = phases;
    Some(entry.0)
}
pub fn run(row: &SqliteRow) -> Result<Run, sqlx::Error> {
    let status: String = row.try_get("status")?;
    Ok(Run {
        id: row.uuid("id")?,
        session_id: row.uuid("session_id")?,
        user_id: row.opt_uuid("user_id")?,
        cancelled_by: row.opt_uuid("cancelled_by")?,
        status: decode(json!(status))?,
        final_text: row.try_get("final_text")?,
        error: row.try_get("error")?,
        usage: decode(row.try_get("usage")?)?,
        remote_job: row.try_get("remote_job")?,
        created_at: row.time("created_at")?,
    })
}
pub fn event(row: &SqliteRow) -> Result<Event, sqlx::Error> {
    Ok(Event {
        id: row.try_get("id")?,
        run_id: row.uuid("run_id")?,
        kind: row.try_get("kind")?,
        data: public_value(&row.try_get::<Value, _>("data")?),
        created_at: row.time("created_at")?,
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
/// Replaces each Secrets Store value in `config.named_secrets` (longest first) with
/// `[redacted:NAME]`, and each other `config.secrets` value with `[REDACTED]`.
fn redact_values(text: &str, config: &Config) -> String {
    let mut out = text.to_owned();
    let mut named: Vec<&(String, String)> = config.named_secrets.iter().filter(|(_, value)| !value.is_empty()).collect();
    named.sort_by_key(|(_, value)| std::cmp::Reverse(value.len()));
    for (name, value) in named {
        if out.contains(value.as_str()) {
            out = out.replace(value.as_str(), &format!("[redacted:{name}]"));
        }
    }
    for secret in &config.secrets {
        if !secret.is_empty() && out.contains(secret.as_str()) {
            out = out.replace(secret, "[REDACTED]");
        }
    }
    out
}
pub fn redact_text(text: &str, config: &Config) -> String {
    let mut out = redact_values(text, config);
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
    // JWTs (`eyJ<header>.<payload>.<signature>`), such as the ChatGPT plan's access token,
    // which rotates during a run and so cannot all be listed in `config.secrets`.
    let mut offset = 0;
    while let Some(found) = out[offset..].find("eyJ") {
        let start = offset + found;
        let token_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.');
        let end = out[start..].find(|c: char| !token_char(c)).map(|n| start + n).unwrap_or(out.len());
        let candidate = out[start..end].trim_end_matches('.');
        let parts: Vec<&str> = candidate.split('.').collect();
        if parts.len() == 3 && parts[..2].iter().all(|part| part.len() >= 8) && candidate.len() >= 40 {
            let end = start + candidate.len();
            out.replace_range(start..end, "[REDACTED]");
            offset = start + 10;
        } else {
            offset = start + 3;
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
            Value::Array(v) => Value::Array(v.iter().take(256).map(|v| inner(v, config, depth + 1)).collect()),
            Value::Object(v) => Value::Object(
                v.iter()
                    .take(256)
                    .map(|(k, v)| {
                        let lower = k.to_ascii_lowercase();
                        let secret = matches!(
                            lower.as_str(),
                            "authorization" | "api_key" | "apikey" | "access_token" | "refresh_token" | "password" | "secret"
                        );
                        (k.clone(), if secret { json!("[REDACTED]") } else { inner(v, config, depth + 1) })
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
/// `value` with every exact occurrence of a redaction-set value in its strings replaced
/// (`[redacted:NAME]` for Secrets Store values, `[REDACTED]` otherwise); nothing is
/// truncated or reshaped, so durable recovery state (tool checkpoints) stays replayable
/// while never holding a secret value.
pub fn mask_secrets(value: &Value, config: &Config) -> Value {
    match value {
        Value::String(s) => Value::String(redact_values(s, config)),
        Value::Array(items) => Value::Array(items.iter().map(|item| mask_secrets(item, config)).collect()),
        Value::Object(map) => Value::Object(map.iter().map(|(key, item)| (key.clone(), mask_secrets(item, config))).collect()),
        other => other.clone(),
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
    message.tool_calls = message.tool_calls.iter().map(|call| sanitize_call(call, config)).collect();
    message.tool_call_id = message.tool_call_id.as_ref().map(|id| redact_text(id, config));
    message.provider_data = None;
    message
}
pub fn unresolved_disposition(disposition: Option<&str>) -> bool {
    !matches!(
        disposition,
        None | Some(
            "remote_finished" | "remote_not_started" | "cancelled_before_dispatch" | "blocked_dependency" | "remote_unknown_settled"
        )
    )
}
pub fn unresolved_result(result: &ToolResult) -> bool {
    unresolved_disposition(result.disposition.as_deref())
        || (result.remote_job_id.is_some()
            && !matches!(result.disposition.as_deref(), Some("remote_finished" | "remote_not_started")))
}
/// The newest run of `session_id` with an unresolved remote effect (the run to reconcile),
/// ignoring one call. The predicate is the `unresolved_invocations` view (migration
/// `0003`); a write/edit settled by reading its file back (`remote_unknown_settled`) is
/// resolved like `remote_finished`/`remote_not_started`.
pub async fn unresolved_run(
    connection: &mut SqliteConnection,
    session_id: Uuid,
    exclude_run: Option<Uuid>,
    exclude_call: Option<&str>,
) -> Result<Option<Uuid>> {
    Ok(sqlx::query(
        "SELECT run_id FROM unresolved_invocations WHERE session_id=$1 AND ($2 IS NULL OR run_id<>$2 OR call_id<>$3)
          ORDER BY run_created_at DESC,run_id LIMIT 1",
    )
    .bind(db::id(session_id))
    .bind(db::opt_id(exclude_run))
    .bind(exclude_call)
    .fetch_optional(&mut *connection)
    .await?
    .map(|row| row.uuid("run_id"))
    .transpose()?)
}
/// Whether `session_id` has an unresolved remote effect; one indexed query regardless of
/// history size.
pub async fn has_unresolved(
    connection: &mut SqliteConnection,
    session_id: Uuid,
    exclude_run: Option<Uuid>,
    exclude_call: Option<&str>,
) -> Result<bool> {
    Ok(unresolved_run(connection, session_id, exclude_run, exclude_call).await?.is_some())
}
pub fn digest(value: &Value) -> Result<String> {
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(value)?)))
}
/// Copies a run's status into its session (`run_status`) and touches the session; every
/// writer of `runs.status` calls this (it replaces the Postgres trigger).
pub async fn sync_run_status(tx: &mut SqliteConnection, run_id: Uuid) -> Result<()> {
    sqlx::query("UPDATE sessions SET run_status=(SELECT status FROM runs WHERE id=$1),updated_at=$2 WHERE id=(SELECT session_id FROM runs WHERE id=$1)")
        .bind(db::id(run_id))
        .bind(db::ts(db::now()))
        .execute(&mut *tx)
        .await?;
    Ok(())
}
pub async fn append_event(tx: &mut SqliteConnection, run_id: Uuid, kind: &str, data: Value) -> Result<()> {
    let data = public_value(&data);
    let binding = sqlx::query("SELECT s.bot_id,r.session_id,r.status FROM runs r JOIN sessions s ON s.id=r.session_id WHERE r.id=$1")
        .bind(db::id(run_id))
        .fetch_one(&mut *tx)
        .await?;
    let bot_id = binding.uuid("bot_id")?;
    let session_id = binding.uuid("session_id")?;
    // The bot head always precedes the session head; notifications carry bounded metadata,
    // while full transcripts remain in their original durable journals.
    crate::outbox::emit(tx, "bot", bot_id, "session.activity",
        json!({"session_id":session_id,"run_id":run_id,"kind":kind,"status":binding.try_get::<String,_>("status")?})).await?;
    crate::outbox::emit(tx, "session", session_id, "session.activity", json!({"run_id":run_id,"kind":kind})).await?;
    let stamp = db::ts(db::now());
    let bytes = serde_json::to_vec(&data)?.len() as i64;
    let row = sqlx::query("UPDATE runs SET event_bytes=event_bytes+$2 WHERE id=$1 AND event_bytes+$2<=$3 RETURNING id")
        .bind(db::id(run_id))
        .bind(bytes)
        .bind(EVENT_BUDGET)
        .fetch_optional(&mut *tx)
        .await?;
    let insert = "INSERT INTO events(run_id,kind,data,created_at) VALUES($1,$2,$3,$4)";
    if row.is_some() {
        sqlx::query(insert).bind(db::id(run_id)).bind(kind).bind(&data).bind(&stamp).execute(&mut *tx).await?;
    } else {
        let first = sqlx::query("UPDATE runs SET output_limited=1 WHERE id=$1 AND NOT output_limited RETURNING id")
            .bind(db::id(run_id))
            .fetch_optional(&mut *tx)
            .await?;
        if first.is_some() {
            sqlx::query(insert)
                .bind(db::id(run_id))
                .bind("output_limit")
                .bind(json!({"message":"event output limit reached; finalized messages remain available"}))
                .bind(&stamp)
                .execute(&mut *tx)
                .await?;
        }
        if matches!(kind, "run_end" | "approval_requested" | "error") {
            sqlx::query(insert).bind(db::id(run_id)).bind(kind).bind(&data).bind(&stamp).execute(&mut *tx).await?;
        }
    }
    Ok(())
}
/// The lease remaining when a fenced transaction starts must exceed this margin.
pub const LEASE_MARGIN: chrono::Duration = chrono::Duration::seconds(3);
/// The executing run's claim on the scheduler lease. Every runtime write goes through
/// [`Fence::transaction`], which re-checks the lease (holder, token, run, unexpired with
/// margin) and the run's fence and status inside the write transaction.
#[derive(Clone, Debug)]
pub struct Fence {
    pub db: Db,
    pub run_id: Uuid,
    pub holder: Uuid,
    pub token: i64,
}
impl Fence {
    pub async fn transaction(&self) -> Result<Tx> {
        tokio::time::timeout(std::time::Duration::from_secs(5), self.transaction_inner())
            .await
            .context("execution fence check timed out")?
    }
    async fn transaction_inner(&self) -> Result<Tx> {
        let mut tx = self.db.write().await?;
        let valid: bool = sqlx::query_scalar(
            "SELECT COALESCE(holder=$1 AND token=$2 AND run_id=$3 AND expires_at>$4,0) FROM scheduler_lease WHERE singleton=1",
        )
        .bind(db::id(self.holder))
        .bind(self.token)
        .bind(db::id(self.run_id))
        .bind(db::ts(db::now() + LEASE_MARGIN))
        .fetch_one(&mut *tx)
        .await?;
        if !valid {
            bail!("execution lease lost");
        }
        let row = sqlx::query("SELECT fence,status FROM runs WHERE id=$1")
            .bind(db::id(self.run_id))
            .fetch_one(&mut *tx)
            .await?;
        if row.try_get::<i64, _>("fence")? != self.token || row.try_get::<String, _>("status")? != "running" {
            bail!("execution fenced");
        }
        Ok(tx)
    }
    pub async fn check(&self) -> Result<()> {
        self.transaction().await?.commit().await.context("checking execution fence")
    }
    /// New effects require current actor, credential and connection authority, and an
    /// unexhausted token budget. Ordinary fence transactions stay usable for truthful cleanup.
    pub async fn effect_transaction(&self) -> Result<Tx> {
        let mut tx = self.transaction().await?;
        let cancelled: bool = sqlx::query_scalar("SELECT cancel_requested FROM runs WHERE id=$1")
            .bind(db::id(self.run_id))
            .fetch_one(&mut *tx)
            .await?;
        if cancelled {
            bail!("run cancelled before new effect");
        }
        if !run_authorized(&mut tx, self.run_id).await? {
            bail!("initiating authority or integration was revoked");
        }
        execution_allowed(&mut tx).await?;
        Ok(tx)
    }
    pub async fn effect_check(&self) -> Result<()> {
        self.effect_transaction().await?.commit().await?;
        Ok(())
    }
}
/// The start of the current UTC calendar month (the token budget's period).
pub fn month_start() -> chrono::DateTime<Utc> {
    let now = db::now();
    Utc.with_ymd_and_hms(now.year(), now.month(), 1, 0, 0, 0).single().unwrap_or(now)
}
/// Tokens reported this UTC calendar month: `(input, output)`.
pub async fn month_usage(tx: &mut SqliteConnection) -> Result<(i64, i64)> {
    let row = sqlx::query(
        "SELECT COALESCE(SUM(CAST(json_extract(usage,'$.input_tokens') AS INTEGER)),0) AS input_tokens,
                COALESCE(SUM(CAST(json_extract(usage,'$.output_tokens') AS INTEGER)),0) AS output_tokens
           FROM runs WHERE created_at>=$1",
    )
    .bind(db::ts(month_start()))
    .fetch_one(&mut *tx)
    .await?;
    Ok((row.try_get("input_tokens")?, row.try_get("output_tokens")?))
}
/// Checked before every new model effect: fails once this month's reported input plus
/// output tokens reach the instance's `monthly_token_limit`. In-flight calls may finish
/// above the budget.
pub async fn execution_allowed(tx: &mut SqliteConnection) -> Result<()> {
    let limit: Option<i64> = sqlx::query_scalar("SELECT CAST(json_extract(budget,'$.monthly_token_limit') AS INTEGER) FROM settings WHERE singleton=1")
        .fetch_one(&mut *tx)
        .await?;
    if let Some(limit) = limit {
        let (input, output) = month_usage(tx).await?;
        if input.saturating_add(output).max(0) >= limit {
            bail!("instance monthly token budget is exhausted");
        }
    }
    Ok(())
}
pub async fn events(db: &Db, run_id: Uuid, after: i64, limit: i64) -> Result<Vec<Event>, sqlx::Error> {
    sqlx::query("SELECT id,run_id,kind,data,created_at FROM events WHERE run_id=$1 AND id>$2 ORDER BY id LIMIT $3")
        .bind(db::id(run_id))
        .bind(after)
        .bind(limit)
        .fetch_all(&db.reader)
        .await?
        .iter()
        .map(event)
        .collect()
}
pub fn intersect_policy(requested: &starkbot_core::Policy, allowed: &starkbot_core::Policy) -> starkbot_core::Policy {
    starkbot_core::Policy {
        allow_provision: requested.allow_provision && allowed.allow_provision,
        allow_write: requested.allow_write && allowed.allow_write,
        allow_shell: requested.allow_shell && allowed.allow_shell,
        allow_publish: requested.allow_publish && allowed.allow_publish,
        allow_public_preview: requested.allow_public_preview && allowed.allow_public_preview,
    }
}
/// Auto mode's standing approver: the member who enabled it, while their version,
/// credential and control scope are still current. `None` when auto mode is off or revoked.
pub async fn auto_approver(tx: &mut SqliteConnection, session_id: Uuid) -> Result<Option<Uuid>> {
    let row = sqlx::query("SELECT auto_approve,auto_approved_by,auto_approver_user_version,auto_approver_credential_id,auto_approver_credential_kind FROM sessions WHERE id=$1")
        .bind(db::id(session_id))
        .fetch_one(&mut *tx)
        .await?;
    if !row.try_get::<bool, _>("auto_approve")? {
        return Ok(None);
    }
    let user = row.opt_uuid("auto_approved_by")?;
    let authorized = actor_authorized(
        tx,
        user,
        row.try_get("auto_approver_user_version")?,
        row.opt_uuid("auto_approver_credential_id")?,
        row.try_get::<Option<String>, _>("auto_approver_credential_kind")?.as_deref(),
    )
    .await?;
    Ok(user.filter(|_| authorized))
}
/// Publishes a session change to its bot's stream and its own stream.
pub async fn session_update(tx: &mut SqliteConnection, session: &Session, kind: &str) -> Result<()> {
    crate::outbox::emit(tx, "bot", session.bot_id, kind, serde_json::to_value(session)?).await?;
    crate::outbox::emit(tx, "session", session.id, kind, json!({"session":session})).await?;
    Ok(())
}
/// Whether a pinned actor still holds control authority: the same user at the same
/// version, an unrevoked credential with control or admin scope, and a member or admin role.
pub async fn actor_authorized(
    tx: &mut SqliteConnection,
    user_id: Option<Uuid>,
    user_version: Option<i64>,
    credential_id: Option<Uuid>,
    credential_kind: Option<&str>,
) -> Result<bool> {
    let (Some(user), Some(version), Some(credential), Some(kind)) = (user_id, user_version, credential_id, credential_kind) else {
        return Ok(false);
    };
    let Some(current) = crate::auth::Principal::resolve(tx, credential, kind).await? else {
        return Ok(false);
    };
    Ok(current.user_id == user
        && current.user_version == version
        && matches!(current.scope.as_str(), "control" | "admin")
        && matches!(current.role.as_str(), "admin" | "member"))
}
/// Whether a run may still act: its pinned connections are live at their pinned versions,
/// and its initiator, every accepted steering contributor and every consumed approval's
/// approver still hold control authority.
pub async fn run_authorized(tx: &mut SqliteConnection, run_id: Uuid) -> Result<bool> {
    let row = sqlx::query("SELECT * FROM runs WHERE id=$1").bind(db::id(run_id)).fetch_one(&mut *tx).await?;
    let buildr = row.opt_uuid("integration_id")?;
    let buildr_version: Option<i64> = row.try_get("integration_version")?;
    let Some(provider) = row.opt_uuid("provider_integration_id")? else {
        return Ok(false);
    };
    if buildr.is_some() != buildr_version.is_some() {
        return Ok(false);
    }
    let connections = sqlx::query("SELECT id,version,revoked_at FROM integrations WHERE id IN ($1,$2) ORDER BY id")
        .bind(db::id(provider))
        .bind(db::id(buildr.unwrap_or(provider)))
        .fetch_all(&mut *tx)
        .await?;
    if connections.len() != 1 + usize::from(buildr.is_some()) {
        return Ok(false);
    }
    for connection in connections {
        let expected: Option<i64> = if Some(connection.uuid("id")?) == buildr {
            buildr_version
        } else {
            row.try_get("provider_integration_version")?
        };
        if Some(connection.try_get::<i64, _>("version")?) != expected || connection.opt_time("revoked_at")?.is_some() {
            return Ok(false);
        }
    }
    if !actor_authorized(
        tx,
        row.opt_uuid("user_id")?,
        row.try_get("user_version")?,
        row.opt_uuid("credential_id")?,
        row.try_get::<Option<String>, _>("credential_kind")?.as_deref(),
    )
    .await?
    {
        return Ok(false);
    }
    let contributors = sqlx::query("SELECT DISTINCT user_id,user_version,credential_id,credential_kind FROM steering WHERE run_id=$1 AND accepted ORDER BY user_id,credential_id")
        .bind(db::id(run_id))
        .fetch_all(&mut *tx)
        .await?;
    for contributor in contributors {
        if !actor_authorized(
            tx,
            contributor.opt_uuid("user_id")?,
            contributor.try_get("user_version")?,
            contributor.opt_uuid("credential_id")?,
            contributor.try_get::<Option<String>, _>("credential_kind")?.as_deref(),
        )
        .await?
        {
            return Ok(false);
        }
    }
    let approvers = sqlx::query("SELECT DISTINCT resolved_by,approver_user_version,approver_credential_id,approver_credential_kind FROM approvals WHERE run_id=$1 AND status='consumed' ORDER BY resolved_by,approver_credential_id")
        .bind(db::id(run_id))
        .fetch_all(&mut *tx)
        .await?;
    for approver in approvers {
        if !actor_authorized(
            tx,
            approver.opt_uuid("resolved_by")?,
            approver.try_get("approver_user_version")?,
            approver.opt_uuid("approver_credential_id")?,
            approver.try_get::<Option<String>, _>("approver_credential_kind")?.as_deref(),
        )
        .await?
        {
            return Ok(false);
        }
    }
    Ok(true)
}
/// Queues a run for `session`, pinning the initiating principal and the live provider
/// (and Buildr, when connected) connections at their current versions.
pub async fn insert_run(
    tx: &mut SqliteConnection,
    session: &Session,
    principal: &crate::auth::Principal,
    command_id: Option<Uuid>,
) -> Result<Uuid> {
    let provider = session
        .provider
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("select a provider and model before sending"))?;
    anyhow::ensure!(session.model.is_some(), "select a provider and model before sending");
    let buildr = sqlx::query("SELECT id,version FROM integrations WHERE kind='buildr' AND revoked_at IS NULL")
        .fetch_optional(&mut *tx)
        .await?;
    let buildr_id = buildr.as_ref().map(|r| r.uuid("id")).transpose()?;
    let buildr_version = buildr.as_ref().map(|r| r.try_get::<i64, _>("version")).transpose()?;
    let connection = sqlx::query("SELECT id,version FROM integrations WHERE kind=$1 AND revoked_at IS NULL")
        .bind(provider)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| anyhow::anyhow!("selected provider connection unavailable; connect it in instance settings"))?;
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO runs(id,session_id,user_id,user_version,credential_id,credential_kind,integration_id,integration_version,provider_integration_id,provider_integration_version,command_id,status,created_at) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,'queued',$12)")
        .bind(db::id(id))
        .bind(db::id(session.id))
        .bind(db::id(principal.user_id))
        .bind(principal.user_version)
        .bind(db::id(principal.credential_id))
        .bind(&principal.credential_kind)
        .bind(db::opt_id(buildr_id))
        .bind(buildr_version)
        .bind(db::id(connection.uuid("id")?))
        .bind(connection.try_get::<i64, _>("version")?)
        .bind(db::opt_id(command_id))
        .bind(db::ts(db::now()))
        .execute(&mut *tx)
        .await?;
    sync_run_status(tx, id).await?;
    Ok(id)
}

/// Durable tool binding of a session: the bot workspace it is attached to and that
/// workspace's authoritative checkouts, plus the bot workspace this run's pinned
/// Buildr connection may attach it to.
pub async fn tool_context(tx: &mut SqliteConnection, session_id: Uuid, run_id: Uuid) -> Result<starkbot_core::ToolContext> {
    let row = sqlx::query("SELECT bot_id,workspace_id FROM sessions WHERE id=$1")
        .bind(db::id(session_id))
        .fetch_one(&mut *tx)
        .await?;
    let mut workspace_id = row.opt_uuid("workspace_id")?;
    let bot_workspace = reusable_bot_workspace(tx, row.uuid("bot_id")?, run_id).await?;
    // A run never uses a workspace its pinned Buildr connection may not reuse (created
    // by a revoked or replaced connection, or retired): tools see no binding, and
    // workspace_create re-attaches or provisions. Read-only API views (nil run) keep it.
    if !run_id.is_nil() && workspace_id != bot_workspace {
        workspace_id = None;
    }
    Ok(starkbot_core::ToolContext {
        session_id,
        run_id,
        workspace_id,
        checkouts: workspace_checkouts(tx, session_id, workspace_id).await?,
        bot_workspace,
    })
}
/// The bot's workspace, only when it was created by the exact live Buildr connection
/// `run_id` (a run of this bot) is pinned to; other runs create a new one.
pub async fn reusable_bot_workspace(tx: &mut SqliteConnection, bot_id: Uuid, run_id: Uuid) -> Result<Option<Uuid>> {
    Ok(sqlx::query(
        "SELECT b.workspace_id FROM bot_workspaces b
          JOIN runs r ON r.id=$2 AND r.integration_id=b.integration_id AND r.integration_version=b.integration_version
          JOIN sessions s ON s.id=r.session_id AND s.bot_id=b.bot_id
          JOIN integrations k ON k.id=b.integration_id AND k.version=b.integration_version AND k.kind='buildr' AND k.revoked_at IS NULL
          WHERE b.bot_id=$1",
    )
    .bind(db::id(bot_id))
    .bind(db::id(run_id))
    .fetch_optional(&mut *tx)
    .await?
    .map(|row| row.uuid("workspace_id"))
    .transpose()?)
}
/// The state of the lease holder `holder`, judged like `session_idle`: `active` with a
/// run queued or running; else `unreconciled` with unresolved remote effects (a run
/// paused awaiting their reconciliation, or ended with them), naming its newest such run;
/// else `active` with a run awaiting input (an approval); else `idle`.
pub async fn lease_holder(tx: &mut SqliteConnection, holder: Uuid) -> Result<starkbot_core::LeaseHolder> {
    let row = sqlx::query(
        "SELECT EXISTS(SELECT 1 FROM runs WHERE session_id=$1 AND status IN ('queued','running')) AS working,
          EXISTS(SELECT 1 FROM runs WHERE session_id=$1 AND status='awaiting_input') AS awaiting",
    )
    .bind(db::id(holder))
    .fetch_one(&mut *tx)
    .await?;
    let (state, run_id) = if row.try_get::<bool, _>("working")? {
        ("active", None)
    } else if let Some(run) = unresolved_run(tx, holder, None, None).await? {
        ("unreconciled", Some(run))
    } else if row.try_get::<bool, _>("awaiting")? {
        ("active", None)
    } else {
        ("idle", None)
    };
    Ok(starkbot_core::LeaseHolder { run_id, session_id: holder, holder: state.into() })
}
/// Checkouts of `workspace_id`, oldest first, seen by `session_id`: its own branch in
/// each and who holds each working-tree lease.
pub async fn workspace_checkouts(
    tx: &mut SqliteConnection,
    session_id: Uuid,
    workspace_id: Option<Uuid>,
) -> Result<Vec<starkbot_core::Checkout>> {
    let Some(workspace_id) = workspace_id else { return Ok(Vec::new()) };
    let rows = sqlx::query(
        "SELECT w.repo,w.dir,b.branch,w.default_branch,w.lease_session_id
          FROM workspace_checkouts w
          LEFT JOIN checkout_branches b ON b.workspace_id=w.workspace_id AND b.dir=w.dir AND b.session_id=$1
          WHERE w.workspace_id=$2 ORDER BY w.created_at,w.dir",
    )
    .bind(db::id(session_id))
    .bind(db::id(workspace_id))
    .fetch_all(&mut *tx)
    .await?;
    let mut checkouts = Vec::with_capacity(rows.len());
    for row in rows {
        let holder_session = row.opt_uuid("lease_session_id")?;
        // Another session's lease carries that holder's state (`lease_holder`).
        let lease = match holder_session.filter(|holder| *holder != session_id) {
            None => None,
            Some(holder) => Some(lease_holder(tx, holder).await?),
        };
        checkouts.push(starkbot_core::Checkout {
            repo: row.try_get("repo")?,
            dir: row.try_get("dir")?,
            branch: row.try_get("branch")?,
            default_branch: row.try_get("default_branch")?,
            lease_session_id: holder_session,
            lease,
        });
    }
    Ok(checkouts)
}
/// Explicit per-workspace run guard: whether a run other than `run_id` is running in a
/// session bound to `workspace_id`. The global scheduler lease already admits one root
/// run; this keeps shared workspaces serialized if that changes.
pub async fn workspace_busy(tx: &mut SqliteConnection, workspace_id: Uuid, run_id: Uuid) -> Result<bool> {
    Ok(sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sessions s JOIN runs r ON r.session_id=s.id WHERE s.workspace_id=$1 AND r.status='running' AND r.id<>$2)")
        .bind(db::id(workspace_id))
        .bind(db::id(run_id))
        .fetch_one(&mut *tx)
        .await?)
}
/// Records `workspace_id` as `bot_id`'s workspace, owned by the Buildr connection `run_id`
/// is pinned to and created by `session_id` (replacing any previous one). Replaces the
/// former `bot_workspaces_guard` and history triggers: a workspace that was ever a bot
/// workspace (replaced or retired) is never recorded again, and every recorded workspace
/// enters `bot_workspace_history`. Call inside the write transaction that needs it.
pub async fn record_bot_workspace(
    tx: &mut SqliteConnection,
    bot_id: Uuid,
    workspace_id: Uuid,
    session_id: Uuid,
    run_id: Uuid,
) -> Result<()> {
    let current = sqlx::query("SELECT workspace_id FROM bot_workspaces WHERE bot_id=$1")
        .bind(db::id(bot_id))
        .fetch_optional(&mut *tx)
        .await?
        .map(|row| row.uuid("workspace_id"))
        .transpose()?;
    if current == Some(workspace_id) {
        return Ok(());
    }
    let historical: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM bot_workspace_history WHERE workspace_id=$1)")
        .bind(db::id(workspace_id))
        .fetch_one(&mut *tx)
        .await?;
    if historical {
        bail!("a workspace that was ever a bot workspace is never recorded again");
    }
    let now = db::ts(db::now());
    let recorded = sqlx::query(
        "INSERT INTO bot_workspaces(bot_id,workspace_id,integration_id,integration_version,created_by_session,created_at)
          SELECT $1,$2,r.integration_id,r.integration_version,$3,$5 FROM runs r WHERE r.id=$4
          ON CONFLICT(bot_id) DO UPDATE SET workspace_id=excluded.workspace_id,integration_id=excluded.integration_id,
           integration_version=excluded.integration_version,created_by_session=excluded.created_by_session,created_at=excluded.created_at",
    )
    .bind(db::id(bot_id))
    .bind(db::id(workspace_id))
    .bind(db::id(session_id))
    .bind(db::id(run_id))
    .bind(&now)
    .execute(&mut *tx)
    .await?
    .rows_affected();
    anyhow::ensure!(recorded == 1, "the run recording the bot workspace does not exist");
    sqlx::query("INSERT INTO bot_workspace_history(workspace_id,bot_id,recorded_at) VALUES($1,$2,$3)")
        .bind(db::id(workspace_id))
        .bind(db::id(bot_id))
        .bind(&now)
        .execute(&mut *tx)
        .await?;
    Ok(())
}
/// Attaches `session_id` to `workspace_id`. Replaces the former `sessions_workspace_guard`
/// trigger: the workspace must be the session's bot's current workspace. A session still
/// bound to another live bot workspace is not moved. Returns whether it is now bound.
pub async fn attach_session_workspace(tx: &mut SqliteConnection, session_id: Uuid, workspace_id: Uuid) -> Result<bool> {
    let bots: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM sessions s JOIN bot_workspaces b ON b.bot_id=s.bot_id AND b.workspace_id=$2 WHERE s.id=$1)",
    )
    .bind(db::id(session_id))
    .bind(db::id(workspace_id))
    .fetch_one(&mut *tx)
    .await?;
    if !bots {
        bail!("a session workspace must be its bot's workspace");
    }
    let changed = sqlx::query(
        "UPDATE sessions SET workspace_id=$2,updated_at=$3 WHERE id=$1
          AND (workspace_id IS NULL OR workspace_id=$2 OR NOT EXISTS(SELECT 1 FROM bot_workspaces b WHERE b.workspace_id=sessions.workspace_id))",
    )
    .bind(db::id(session_id))
    .bind(db::id(workspace_id))
    .bind(db::ts(db::now()))
    .execute(&mut *tx)
    .await?
    .rows_affected();
    Ok(changed == 1)
}
/// Whether `session_id` is idle: no run queued, running or awaiting input, and no
/// unresolved remote effects. Only an idle session's checkout lease may be reclaimed
/// (clean tree) or taken over (dirty tree, with the user's approval).
pub async fn session_idle(tx: &mut SqliteConnection, session_id: Uuid) -> Result<bool> {
    let active: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM runs WHERE session_id=$1 AND status IN ('queued','running','awaiting_input'))")
        .bind(db::id(session_id))
        .fetch_one(&mut *tx)
        .await?;
    Ok(!active && !has_unresolved(tx, session_id, None, None).await?)
}
/// The run of `session_id` the user must reconcile: its newest run with unresolved
/// remote effects, when it has no run queued or running (a run awaiting input with
/// them is paused for their reconciliation).
pub async fn unreconciled_run(tx: &mut SqliteConnection, session_id: Uuid) -> Result<Option<Uuid>> {
    let working: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM runs WHERE session_id=$1 AND status IN ('queued','running'))")
        .bind(db::id(session_id))
        .fetch_one(&mut *tx)
        .await?;
    if working {
        return Ok(None);
    }
    unresolved_run(tx, session_id, None, None).await
}
/// Complete the unresolved invocation `call_id` of `run_id` with a settled `result`,
/// only while it is still unresolved (`unresolved_invocations`) and its run is not
/// queued or running; its checkpoint records the result and `settled` (who or what
/// settled it). The session's context carries `result` in place of an unknown one.
/// Returns whether it was settled. Runs inside the caller's write transaction.
pub async fn settle_invocation(
    tx: &mut SqliteConnection,
    run_id: Uuid,
    call_id: &str,
    result: &ToolResult,
    settled: Value,
) -> Result<bool> {
    let Some(row) = sqlx::query(
        "SELECT session_id FROM unresolved_invocations WHERE run_id=$1 AND call_id=$2 AND run_status NOT IN ('queued','running')",
    )
    .bind(db::id(run_id))
    .bind(call_id)
    .fetch_optional(&mut *tx)
    .await?
    else {
        return Ok(false);
    };
    let session = row.uuid("session_id")?;
    let value = serde_json::to_value(result)?;
    sqlx::query(
        "UPDATE tool_invocations SET state='completed',result=$3,
          checkpoint=json_set(COALESCE(checkpoint,'{}'),'$.tool_call_id',call_id,'$.phase','completed','$.result',json($3),'$.settled',json($4))
          WHERE run_id=$1 AND call_id=$2",
    )
    .bind(db::id(run_id))
    .bind(call_id)
    .bind(&value)
    .bind(&settled)
    .execute(&mut *tx)
    .await?;
    replace_context_result(tx, session, call_id, result).await?;
    Ok(true)
}
/// Replace the result of tool call `call_id` in `session_id`'s context with `result`
/// (a settled outcome instead of the unknown one recorded when its run ended), so the
/// session's next run is not parked on it. Returns whether a result was replaced.
pub async fn replace_context_result(tx: &mut SqliteConnection, session_id: Uuid, call_id: &str, result: &ToolResult) -> Result<bool> {
    let context: Option<Value> = sqlx::query_scalar("SELECT context FROM sessions WHERE id=$1")
        .bind(db::id(session_id))
        .fetch_one(&mut *tx)
        .await?;
    let Some(context) = context else { return Ok(false) };
    let mut messages: Vec<Message> = serde_json::from_value(context)?;
    let text = serde_json::to_string(result)?;
    let mut replaced = false;
    for message in messages.iter_mut().filter(|m| m.role == "tool" && m.tool_call_id.as_deref() == Some(call_id)) {
        message.text = text.clone();
        message.is_error = result.is_error;
        replaced = true;
    }
    if replaced {
        sqlx::query("UPDATE sessions SET context=$2,updated_at=$3 WHERE id=$1")
            .bind(db::id(session_id))
            .bind(serde_json::to_value(messages)?)
            .bind(db::ts(db::now()))
            .execute(&mut *tx)
            .await?;
    }
    Ok(replaced)
}

pub async fn approval_binding(
    tx: &mut SqliteConnection,
    run_id: Uuid,
    context: &starkbot_core::ToolContext,
    call: &starkbot_core::ToolCall,
) -> Result<Value> {
    let row = sqlx::query("SELECT s.bot_id,r.user_id,r.user_version,r.credential_id,r.credential_kind,r.integration_id,r.integration_version,r.provider_integration_id,r.provider_integration_version FROM runs r JOIN sessions s ON s.id=r.session_id WHERE r.id=$1")
        .bind(db::id(run_id))
        .fetch_one(&mut *tx)
        .await?;
    let bot_id = row.uuid("bot_id")?;
    let mut binding = json!({"bot_id":bot_id,"session_id":context.session_id,
        "workspace_id":context.workspace_id,
        "owned_publication_branch":format!("starkbot/{}",context.session_id),
        "user_id":row.opt_uuid("user_id")?,"user_version":row.try_get::<Option<i64>,_>("user_version")?,
        "credential_id":row.opt_uuid("credential_id")?,"credential_kind":row.try_get::<Option<String>,_>("credential_kind")?,
        "integration_id":row.opt_uuid("integration_id")?,"integration_version":row.try_get::<Option<i64>,_>("integration_version")?,
        "provider_integration_id":row.opt_uuid("provider_integration_id")?,
        "provider_integration_version":row.try_get::<Option<i64>,_>("provider_integration_version")?});
    // The exact repository/checkout the action targets. Absent for tools without
    // one, so their approval digests are unchanged.
    let target = starkbot_buildr::approval_target(call, context);
    if !target.is_null() {
        binding["target"] = target;
    }
    // The exact Secrets Store entries a shell call injects. Absent without `secrets`.
    let secrets = starkbot_buildr::requested_secrets(call);
    if !secrets.is_empty() {
        binding["secrets"] = crate::secret_use::binding(tx, bot_id, &secrets).await?;
    }
    Ok(binding)
}
pub fn public_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(key, _)| key.as_str() != "provider_data")
                .map(|(key, value)| (key.clone(), public_value(value)))
                .collect(),
        ),
        Value::Array(values) => Value::Array(values.iter().map(public_value).collect()),
        other => other.clone(),
    }
}

/// Complete only orphaned calls belonging to terminal runs. This never invokes a tool.
/// A new run must not adopt old call IDs into its own effect journal.
pub async fn repair_terminal_tools(tx: &mut SqliteConnection, session_id: Uuid) -> Result<()> {
    let context: Option<Value> = sqlx::query_scalar("SELECT context FROM sessions WHERE id=$1")
        .bind(db::id(session_id))
        .fetch_one(&mut *tx)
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
        let origin = sqlx::query(
            "SELECT m.run_id,r.status,r.remote_job,i.state,i.permission,i.result,i.checkpoint FROM messages m
              JOIN runs r ON r.id=m.run_id LEFT JOIN tool_invocations i ON i.run_id=m.run_id AND i.call_id=$2
              WHERE m.session_id=$1 AND json_extract(m.message,'$.role')='assistant'
              AND EXISTS(SELECT 1 FROM json_each(m.message,'$.tool_calls') c WHERE json_extract(c.value,'$.id')=$2)
              ORDER BY m.id DESC LIMIT 1",
        )
        .bind(db::id(session_id))
        .bind(&call_id)
        .fetch_optional(&mut *tx)
        .await?;
        let Some(origin) = origin else {
            bail!("pending assistant tool call has no durable originating message");
        };
        let status: String = origin.try_get("status")?;
        if !matches!(status.as_str(), "succeeded" | "failed" | "cancelled") {
            continue;
        }
        let run_id = origin.uuid("run_id")?;
        let state: Option<String> = origin.try_get("state")?;
        let checkpoint: Option<Value> = origin.try_get("checkpoint")?;
        let saved:Option<Value>=origin.try_get::<Option<Value>,_>("result")?
            .or_else(||checkpoint.as_ref().filter(|v|v["phase"]=="completed").and_then(|v|v.get("result")).filter(|v|v.is_object()).cloned())
            .or_else(||checkpoint.as_ref().filter(|v|v["phase"]=="created").map(|v|json!({"content":{"workspace_id":v["workspace_id"],"workspace":v["workspace"],"binding_status":"not_bound_on_interruption","message":"The remote workspace was created and retained; ownership/repository binding was not completed. Inspect or bind this exact resource explicitly; it was not deleted or reprovisioned."},"is_error":true,"remote_job_id":null,"disposition":null})))
            .or_else(||checkpoint.as_ref().filter(|v|v["phase"]=="publication").map(|v|json!({
                "content":{"operation_id":v["operation_id"],"publication":v["publication"],"arguments":v["arguments"],
                    "message":"The run ended during a durable publication transition. No source identity or remote success is assumed. Start a new turn and approve publish_repository with these exact original arguments to observe/reconcile the same operation. Ordinary source effects stay fenced."},
                "is_error":true,"remote_job_id":null,"disposition":"blocked_dependency"})))
            .or_else(||(checkpoint.is_none() && origin.try_get::<Option<String>,_>("permission").ok().flatten().as_deref()==Some("repositorypublish"))
                .then(||json!({"content":{"message":"Publication stopped before its required durable preparation checkpoint; no preparation or admission was dispatched."},"is_error":true,"remote_job_id":null,"disposition":"cancelled_before_dispatch"})));
        let known = saved.is_some();
        let result = if known {
            serde_json::from_value(saved.unwrap_or(Value::Null))?
        } else {
            let remote: Option<Value> = origin
                .try_get::<Option<Value>, _>("remote_job")?
                .filter(|v| v["tool_call_id"].as_str() == Some(call_id.as_str()));
            let remote_job_id = checkpoint
                .as_ref()
                .and_then(|v| v["job_id"].as_str().or_else(|| v["result"]["remote_job_id"].as_str()))
                .or_else(|| remote.as_ref().and_then(|v| v["job_id"].as_str()))
                .map(str::to_owned);
            let dispatched = matches!(state.as_deref(), Some("started" | "indeterminate"));
            let permission: Option<String> = origin.try_get("permission")?;
            let disposition = if dispatched && permission.as_deref() == Some("read") && state.as_deref() != Some("indeterminate") {
                None
            } else {
                Some(if dispatched { "interrupted_remote_unknown" } else { "cancelled_before_dispatch" }.into())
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
            sqlx::query("UPDATE tool_invocations SET state=$3,result=$4 WHERE run_id=$1 AND call_id=$2")
                .bind(db::id(run_id))
                .bind(&call_id)
                .bind(if unresolved_result(&result) { "indeterminate" } else { "completed" })
                .bind(&value)
                .execute(&mut *tx)
                .await?;
        }
        let mut message = Message::text("tool", serde_json::to_string(&result)?);
        message.tool_call_id = Some(call_id.clone());
        message.is_error = result.is_error;
        let encoded = serde_json::to_value(&message)?;
        let inserted = sqlx::query("INSERT INTO messages(session_id,run_id,message,created_at) VALUES($1,$2,$3,$4) ON CONFLICT DO NOTHING RETURNING id")
            .bind(db::id(session_id))
            .bind(db::id(run_id))
            .bind(&encoded)
            .bind(db::ts(db::now()))
            .fetch_optional(&mut *tx)
            .await?;
        if inserted.is_some() {
            if !known {
                append_event(tx, run_id, "tool_result", json!({"tool_call_id":call_id,"result":value,"recovered_terminal":true})).await?;
            }
            append_event(tx, run_id, "message", json!({"message":encoded,"recovered_terminal":true})).await?;
            messages.push(message);
            repaired = true;
        }
        sqlx::query("UPDATE approvals SET status='denied' WHERE run_id=$1 AND call_id=$2 AND status IN ('pending','approved')")
            .bind(db::id(run_id))
            .bind(&call_id)
            .execute(&mut *tx)
            .await?;
    }
    if repaired {
        sqlx::query("UPDATE sessions SET context=$2,updated_at=$3 WHERE id=$1")
            .bind(db::id(session_id))
            .bind(serde_json::to_value(messages)?)
            .bind(db::ts(db::now()))
            .execute(&mut *tx)
            .await?;
    }
    Ok(())
}
