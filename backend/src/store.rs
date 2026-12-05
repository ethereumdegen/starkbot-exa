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
        project_id: row.try_get("project_id")?,
        user_id: row.try_get("user_id")?,
        title: row.try_get("title")?,
        task_id: row.try_get("task_id")?,
        archived: row.try_get("archived")?,
        run_status: row
            .try_get::<Option<String>, _>("run_status")?
            .map(|status| serde_json::from_value(json!(status)))
            .transpose()
            .map_err(|e| sqlx::Error::Decode(Box::new(e)))?,
        updated_at: row.try_get("updated_at")?,
        provider: row.try_get("provider")?,
        model: row.try_get("model")?,
        workspace_id: row.try_get("workspace_id")?,
        policy: serde_json::from_value(row.try_get("policy")?)
            .map_err(|e| sqlx::Error::Decode(Box::new(e)))?,
        created_at: row.try_get("created_at")?,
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
pub fn set_todo(
    state: &crate::AppState,
    session: Uuid,
    phases: Vec<starkbot_core::TodoPhase>,
) -> u64 {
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
pub fn run(row: &PgRow) -> Result<Run, sqlx::Error> {
    let status: String = row.try_get("status")?;
    Ok(Run {
        id: row.try_get("id")?,
        session_id: row.try_get("session_id")?,
        user_id: row.try_get("user_id")?,
        cancelled_by: row.try_get("cancelled_by")?,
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
        data: public_value(&row.try_get::<Value, _>("data")?),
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
    message.provider_data = None;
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
                | "remote_unknown_settled"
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
    Ok(
        sqlx::query_scalar("SELECT starkbot_session_unresolved($1,$2,$3)")
            .bind(session_id)
            .bind(exclude_run)
            .bind(exclude_call)
            .fetch_one(connection)
            .await?,
    )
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
    let data = public_value(&data);
    let binding = sqlx::query("SELECT project_id,session_id,status FROM runs WHERE id=$1")
        .bind(run_id)
        .fetch_one(&mut **tx)
        .await?;
    let project_id: Uuid = binding.try_get("project_id")?;
    let session_id: Uuid = binding.try_get("session_id")?;
    // Project head always precedes session head; notifications carry bounded metadata,
    // while full transcripts remain in their original durable journals.
    crate::realtime::emit(tx,project_id,"project",project_id,"session.activity",
        json!({"session_id":session_id,"run_id":run_id,"kind":kind,"status":binding.try_get::<String,_>("status")?})).await?;
    crate::realtime::emit(
        tx,
        project_id,
        "session",
        session_id,
        "session.activity",
        json!({"run_id":run_id,"kind":kind}),
    )
    .await?;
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
    pub project_id: Uuid,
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
        let mut tx = tenant_tx(&self.pool, self.project_id).await?;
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
    /// New effects require current actor, credential, membership and connection authority.
    /// Ordinary fence transactions intentionally remain usable for truthful cleanup.
    pub async fn effect_transaction(&self) -> Result<Transaction<'_, Postgres>> {
        let mut tx = self.transaction().await?;
        let cancelled: bool = sqlx::query_scalar("SELECT cancel_requested FROM runs WHERE id=$1")
            .bind(self.run_id)
            .fetch_one(&mut *tx)
            .await?;
        if cancelled {
            bail!("run cancelled before new effect");
        }
        if !run_authorized(&mut tx, self.run_id).await? {
            bail!("initiating authority or integration was revoked");
        }
        crate::integrations::execution_allowed(&mut tx, self.project_id)
            .await
            .map_err(|e| anyhow::anyhow!("{}", e.2))?;
        Ok(tx)
    }
    pub async fn effect_check(&self) -> Result<()> {
        self.effect_transaction().await?.commit().await?;
        Ok(())
    }
}
pub async fn events(
    pool: &PgPool,
    project_id: Uuid,
    run_id: Uuid,
    after: i64,
    limit: i64,
) -> Result<Vec<Event>, sqlx::Error> {
    let mut tx = tenant_tx(pool, project_id).await?;
    sqlx::query("SELECT id,run_id,kind,data,created_at FROM events WHERE run_id=$1 AND id>$2 ORDER BY id LIMIT $3").bind(run_id).bind(after).bind(limit).fetch_all(&mut *tx).await?.iter().map(event).collect()
}

pub async fn tenant_tx(
    pool: &PgPool,
    project_id: Uuid,
) -> Result<Transaction<'_, Postgres>, sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT set_config('app.project_id',$1,true)")
        .bind(project_id.to_string())
        .execute(&mut *tx)
        .await?;
    Ok(tx)
}
pub async fn command_lock(
    tx: &mut Transaction<'_, Postgres>,
    project: Uuid,
    user: Uuid,
    command: Option<Uuid>,
) -> Result<()> {
    if let Some(command) = command {
        sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
            .bind(format!("starkbot:agent:{project}:{user}:{command}"))
            .execute(&mut **tx)
            .await?;
    }
    Ok(())
}
pub fn intersect_policy(
    requested: &starkbot_core::Policy,
    allowed: &starkbot_core::Policy,
) -> starkbot_core::Policy {
    starkbot_core::Policy {
        allow_provision: requested.allow_provision && allowed.allow_provision,
        allow_write: requested.allow_write && allowed.allow_write,
        allow_shell: requested.allow_shell && allowed.allow_shell,
        allow_publish: requested.allow_publish && allowed.allow_publish,
        allow_public_preview: requested.allow_public_preview && allowed.allow_public_preview,
    }
}
/// Auto mode's standing approver: the member who enabled it, while their membership,
/// credential and control scope are still current. `None` when auto mode is off or revoked.
pub async fn auto_approver(
    tx: &mut Transaction<'_, Postgres>,
    project_id: Uuid,
    session_id: Uuid,
) -> Result<Option<Uuid>> {
    let row = sqlx::query("SELECT auto_approve,auto_approved_by,auto_approver_membership_id,auto_approver_membership_version,auto_approver_credential_id,auto_approver_credential_kind FROM sessions WHERE project_id=$1 AND id=$2")
        .bind(project_id).bind(session_id).fetch_one(&mut **tx).await?;
    if !row.try_get::<bool, _>("auto_approve")? {
        return Ok(None);
    }
    let user: Option<Uuid> = row.try_get("auto_approved_by")?;
    let authorized = actor_authorized(
        tx,
        project_id,
        user,
        row.try_get("auto_approver_membership_id")?,
        row.try_get("auto_approver_membership_version")?,
        row.try_get("auto_approver_credential_id")?,
        row.try_get::<Option<String>, _>("auto_approver_credential_kind")?.as_deref(),
    )
    .await?;
    Ok(user.filter(|_| authorized))
}
pub async fn session_update(
    tx: &mut Transaction<'_, Postgres>,
    session: &Session,
    kind: &str,
) -> Result<()> {
    crate::realtime::emit(
        tx,
        session.project_id,
        "project",
        session.project_id,
        kind,
        serde_json::to_value(session)?,
    )
    .await?;
    crate::realtime::emit(
        tx,
        session.project_id,
        "session",
        session.id,
        kind,
        json!({"session":session}),
    )
    .await?;
    Ok(())
}
pub async fn actor_authorized(
    tx: &mut Transaction<'_, Postgres>,
    project_id: Uuid,
    user_id: Option<Uuid>,
    membership_id: Option<Uuid>,
    membership_version: Option<i64>,
    credential_id: Option<Uuid>,
    credential_kind: Option<&str>,
) -> Result<bool> {
    let (Some(user), Some(member), Some(version), Some(credential), Some(kind)) = (
        user_id,
        membership_id,
        membership_version,
        credential_id,
        credential_kind,
    ) else {
        return Ok(false);
    };
    let current = sqlx::query("SELECT * FROM starkbot_lock_principal($1,$2,$3)")
        .bind(credential)
        .bind(kind)
        .bind(project_id)
        .fetch_optional(&mut **tx)
        .await?;
    let Some(current) = current else {
        return Ok(false);
    };
    Ok(current.try_get::<Uuid, _>("user_id")? == user
        && current.try_get::<Uuid, _>("membership_id")? == member
        && current.try_get::<i64, _>("membership_version")? == version
        && matches!(
            current.try_get::<String, _>("scope")?.as_str(),
            "control" | "admin"
        )
        && matches!(
            current.try_get::<String, _>("role")?.as_str(),
            "admin" | "member"
        ))
}
pub async fn run_authorized(tx: &mut Transaction<'_, Postgres>, run_id: Uuid) -> Result<bool> {
    let row = sqlx::query("SELECT * FROM runs WHERE id=$1")
        .bind(run_id)
        .fetch_one(&mut **tx)
        .await?;
    let buildr: Option<Uuid> = row.try_get("integration_id")?;
    let buildr_version: Option<i64> = row.try_get("integration_version")?;
    let Some(provider) = row.try_get::<Option<Uuid>, _>("provider_integration_id")? else {
        return Ok(false);
    };
    if buildr.is_some() != buildr_version.is_some() {
        return Ok(false);
    }
    let ids = [provider, buildr.unwrap_or(provider)];
    let connections=sqlx::query("SELECT id,version,revoked_at FROM project_integrations WHERE project_id=$1 AND id=ANY($2) ORDER BY id FOR SHARE")
        .bind(row.try_get::<Uuid,_>("project_id")?).bind(ids.as_slice()).fetch_all(&mut **tx).await?;
    if connections.len() != 1 + usize::from(buildr.is_some()) {
        return Ok(false);
    }
    for connection in connections {
        let expected: Option<i64> = if Some(connection.try_get::<Uuid, _>("id")?) == buildr {
            buildr_version
        } else {
            row.try_get("provider_integration_version")?
        };
        if Some(connection.try_get::<i64, _>("version")?) != expected
            || connection
                .try_get::<Option<chrono::DateTime<chrono::Utc>>, _>("revoked_at")?
                .is_some()
        {
            return Ok(false);
        }
    }
    if !actor_authorized(
        tx,
        row.try_get("project_id")?,
        row.try_get("user_id")?,
        row.try_get("membership_id")?,
        row.try_get("membership_version")?,
        row.try_get("credential_id")?,
        row.try_get::<Option<String>, _>("credential_kind")?
            .as_deref(),
    )
    .await?
    {
        return Ok(false);
    }
    let contributors=sqlx::query("SELECT DISTINCT user_id,membership_id,membership_version,credential_id,credential_kind FROM steering WHERE run_id=$1 AND accepted ORDER BY user_id,credential_id")
        .bind(run_id).fetch_all(&mut **tx).await?;
    for contributor in contributors {
        if !actor_authorized(
            tx,
            row.try_get("project_id")?,
            contributor.try_get("user_id")?,
            contributor.try_get("membership_id")?,
            contributor.try_get("membership_version")?,
            contributor.try_get("credential_id")?,
            contributor
                .try_get::<Option<String>, _>("credential_kind")?
                .as_deref(),
        )
        .await?
        {
            return Ok(false);
        }
    }
    let approvers=sqlx::query("SELECT DISTINCT resolved_by,approver_membership_id,approver_membership_version,approver_credential_id,approver_credential_kind FROM approvals WHERE run_id=$1 AND status='consumed' ORDER BY resolved_by,approver_credential_id")
        .bind(run_id).fetch_all(&mut **tx).await?;
    for approver in approvers {
        if !actor_authorized(
            tx,
            row.try_get("project_id")?,
            approver.try_get("resolved_by")?,
            approver.try_get("approver_membership_id")?,
            approver.try_get("approver_membership_version")?,
            approver.try_get("approver_credential_id")?,
            approver
                .try_get::<Option<String>, _>("approver_credential_kind")?
                .as_deref(),
        )
        .await?
        {
            return Ok(false);
        }
    }
    Ok(true)
}
pub async fn insert_run(
    tx: &mut Transaction<'_, Postgres>,
    session: &Session,
    principal: &crate::auth::Principal,
    command_id: Option<Uuid>,
) -> Result<Uuid> {
    let provider = session
        .provider
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("select a provider and model before sending"))?;
    anyhow::ensure!(
        session.model.is_some(),
        "select a provider and model before sending"
    );
    anyhow::ensure!(
        principal.project_id == session.project_id,
        "session does not belong to the initiating project"
    );
    let buildr = sqlx::query("SELECT id,version FROM project_integrations WHERE project_id=$1 AND kind='buildr' AND revoked_at IS NULL FOR SHARE")
        .bind(session.project_id)
        .fetch_optional(&mut **tx)
        .await?;
    let buildr_id = buildr
        .as_ref()
        .map(|r| r.try_get::<Uuid, _>("id"))
        .transpose()?;
    let buildr_version = buildr
        .as_ref()
        .map(|r| r.try_get::<i64, _>("version"))
        .transpose()?;
    let connection = sqlx::query("SELECT id,version FROM project_integrations WHERE project_id=$1 AND kind=$2 AND revoked_at IS NULL FOR SHARE")
        .bind(session.project_id).bind(provider).fetch_optional(&mut **tx).await?
        .ok_or_else(|| anyhow::anyhow!("selected provider connection unavailable; connect it in project settings"))?;
    let id = Uuid::new_v4();
    sqlx::query("INSERT INTO runs(id,project_id,session_id,user_id,membership_id,membership_version,credential_id,credential_kind,integration_id,integration_version,provider_integration_id,provider_integration_version,command_id,status) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,'queued')")
        .bind(id).bind(session.project_id).bind(session.id).bind(principal.user_id).bind(principal.membership_id).bind(principal.membership_version)
        .bind(principal.credential_id).bind(&principal.credential_kind).bind(buildr_id)
        .bind(buildr_version).bind(connection.try_get::<Uuid,_>("id")?)
        .bind(connection.try_get::<i64,_>("version")?).bind(command_id).execute(&mut **tx).await?;
    Ok(id)
}

/// Durable tool binding of a session: the bot workspace it is attached to and that
/// workspace's authoritative checkouts, plus the bot workspace this run's pinned
/// Buildr connection may attach it to.
pub async fn tool_context(
    tx: &mut Transaction<'_, Postgres>,
    session_id: Uuid,
    run_id: Uuid,
) -> Result<starkbot_core::ToolContext> {
    let row = sqlx::query("SELECT project_id,workspace_id FROM sessions WHERE id=$1")
        .bind(session_id).fetch_one(&mut **tx).await?;
    let mut workspace_id: Option<Uuid> = row.try_get("workspace_id")?;
    let bot_workspace = reusable_bot_workspace(tx, row.try_get("project_id")?, run_id).await?;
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
/// `run_id` is pinned to; other runs create a new one.
pub async fn reusable_bot_workspace(
    tx: &mut Transaction<'_, Postgres>,
    project_id: Uuid,
    run_id: Uuid,
) -> Result<Option<Uuid>> {
    Ok(sqlx::query_scalar("SELECT b.workspace_id FROM bot_workspaces b JOIN runs r ON r.id=$2 AND r.project_id=b.project_id AND r.integration_id=b.integration_id AND r.integration_version=b.integration_version JOIN project_integrations k ON k.project_id=b.project_id AND k.id=b.integration_id AND k.version=b.integration_version AND k.kind='buildr' AND k.revoked_at IS NULL WHERE b.project_id=$1")
        .bind(project_id).bind(run_id).fetch_optional(&mut **tx).await?)
}
/// SQL state of the lease holder `w.lease_session_id` (with `u.run_id`, its newest run
/// with unresolved remote effects): `active` with a run queued or running; else
/// `unreconciled` with unresolved remote effects (a run paused awaiting their
/// reconciliation, or ended with them), naming that run; else `active` with a run
/// awaiting input (an approval); else `idle`. Judged like `session_idle`.
pub const LEASE_HOLDER_STATE: &str = "CASE WHEN EXISTS(SELECT 1 FROM runs r WHERE r.session_id=w.lease_session_id AND r.status IN ('queued','running')) THEN 'active' WHEN u.run_id IS NOT NULL THEN 'unreconciled' WHEN EXISTS(SELECT 1 FROM runs r WHERE r.session_id=w.lease_session_id AND r.status='awaiting_input') THEN 'active' ELSE 'idle' END";
/// Checkouts of `workspace_id`, oldest first, seen by `session_id`: its own branch in
/// each and who holds each working-tree lease.
pub async fn workspace_checkouts(
    tx: &mut Transaction<'_, Postgres>,
    session_id: Uuid,
    workspace_id: Option<Uuid>,
) -> Result<Vec<starkbot_core::Checkout>> {
    let Some(workspace_id) = workspace_id else { return Ok(Vec::new()) };
    // Another session's lease carries that holder's state (`LEASE_HOLDER_STATE`).
    sqlx::query(&format!("SELECT w.repo,w.dir,b.branch,w.default_branch,w.lease_session_id,CASE WHEN w.lease_session_id IS NULL OR w.lease_session_id=$1 THEN NULL ELSE {LEASE_HOLDER_STATE} END AS holder,u.run_id AS unresolved_run FROM workspace_checkouts w LEFT JOIN checkout_branches b ON b.workspace_id=w.workspace_id AND b.dir=w.dir AND b.session_id=$1 LEFT JOIN LATERAL (SELECT starkbot_unresolved_run(w.lease_session_id,NULL,NULL) AS run_id WHERE w.lease_session_id<>$1) u ON true WHERE w.workspace_id=$2 ORDER BY w.created_at,w.dir"))
        .bind(session_id).bind(workspace_id).fetch_all(&mut **tx).await?
        .iter()
        .map(|row| Ok(starkbot_core::Checkout {
            repo: row.try_get("repo")?,
            dir: row.try_get("dir")?,
            branch: row.try_get("branch")?,
            default_branch: row.try_get("default_branch")?,
            lease_session_id: row.try_get("lease_session_id")?,
            lease: match (row.try_get::<Option<Uuid>, _>("lease_session_id")?, row.try_get::<Option<String>, _>("holder")?) {
                (Some(session_id), Some(holder)) => Some(starkbot_core::LeaseHolder {
                    run_id: if holder == "unreconciled" { row.try_get("unresolved_run")? } else { None },
                    session_id,
                    holder,
                }),
                _ => None,
            },
        }))
        .collect()
}
/// Explicit per-workspace run guard: serializes on `workspace_id` and reports whether a
/// run other than `run_id` is running in a session bound to it. The global scheduler
/// lease already admits one root run; this keeps shared workspaces serialized if not.
pub async fn workspace_busy(
    tx: &mut Transaction<'_, Postgres>,
    workspace_id: Uuid,
    run_id: Uuid,
) -> Result<bool> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1,0))")
        .bind(format!("starkbot:workspace:{workspace_id}"))
        .execute(&mut **tx)
        .await?;
    Ok(sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM sessions s JOIN runs r ON r.project_id=s.project_id AND r.session_id=s.id WHERE s.workspace_id=$1 AND r.status='running' AND r.id<>$2)")
        .bind(workspace_id).bind(run_id).fetch_one(&mut **tx).await?)
}
/// Whether `session_id` is idle: no run queued, running or awaiting input, and no
/// unresolved remote effects. Only an idle session's checkout lease may be reclaimed
/// (clean tree) or taken over (dirty tree, with the user's approval).
pub async fn session_idle(tx: &mut Transaction<'_, Postgres>, session_id: Uuid) -> Result<bool> {
    let active: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM runs WHERE session_id=$1 AND status IN ('queued','running','awaiting_input'))")
        .bind(session_id).fetch_one(&mut **tx).await?;
    Ok(!active && !has_unresolved(tx, session_id, None, None).await?)
}
/// The run of `session_id` the user must reconcile: its newest run with unresolved
/// remote effects, when it has no run queued or running (a run awaiting input with
/// them is paused for their reconciliation).
pub async fn unreconciled_run(tx: &mut Transaction<'_, Postgres>, session_id: Uuid) -> Result<Option<Uuid>> {
    Ok(sqlx::query_scalar("SELECT starkbot_unresolved_run($1,NULL,NULL) WHERE NOT EXISTS(SELECT 1 FROM runs WHERE session_id=$1 AND status IN ('queued','running'))")
        .bind(session_id).fetch_optional(&mut **tx).await?.flatten())
}
/// Complete the unresolved invocation `call_id` of `run_id` with a settled `result`,
/// only while it is still unresolved and its run is not queued or running; its
/// checkpoint records the result and `settled` (who or what settled it). The session's
/// context carries `result` in place of an unknown one. Returns whether it was settled.
pub async fn settle_invocation(
    tx: &mut Transaction<'_, Postgres>,
    run_id: Uuid,
    call_id: &str,
    result: &ToolResult,
    settled: Value,
) -> Result<bool> {
    let value = serde_json::to_value(result)?;
    let session: Option<Uuid> = sqlx::query_scalar("UPDATE tool_invocations i SET state='completed',result=$3,checkpoint=COALESCE(i.checkpoint,'{}'::jsonb)||jsonb_build_object('tool_call_id',i.call_id,'phase','completed','result',$3::jsonb,'settled',$4::jsonb) FROM runs r WHERE i.run_id=$1 AND i.call_id=$2 AND r.project_id=i.project_id AND r.id=i.run_id AND r.status NOT IN ('queued','running') AND COALESCE(starkbot_invocation_unresolved(i),false) RETURNING r.session_id")
        .bind(run_id).bind(call_id).bind(&value).bind(&settled).fetch_optional(&mut **tx).await?;
    let Some(session) = session else { return Ok(false) };
    replace_context_result(tx, session, call_id, result).await?;
    Ok(true)
}
/// Replace the result of tool call `call_id` in `session_id`'s context with `result`
/// (a settled outcome instead of the unknown one recorded when its run ended), so the
/// session's next run is not parked on it. Returns whether a result was replaced.
pub async fn replace_context_result(
    tx: &mut Transaction<'_, Postgres>,
    session_id: Uuid,
    call_id: &str,
    result: &ToolResult,
) -> Result<bool> {
    let context: Option<Value> = sqlx::query_scalar("SELECT context FROM sessions WHERE id=$1 FOR UPDATE")
        .bind(session_id).fetch_one(&mut **tx).await?;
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
        sqlx::query("UPDATE sessions SET context=$2 WHERE id=$1")
            .bind(session_id).bind(serde_json::to_value(messages)?).execute(&mut **tx).await?;
    }
    Ok(replaced)
}

pub async fn approval_binding(
    tx: &mut Transaction<'_, Postgres>,
    run_id: Uuid,
    context: &starkbot_core::ToolContext,
    call: &starkbot_core::ToolCall,
) -> Result<Value> {
    let row=sqlx::query("SELECT project_id,user_id,membership_id,membership_version,credential_id,credential_kind,integration_id,integration_version,provider_integration_id,provider_integration_version FROM runs WHERE id=$1")
        .bind(run_id).fetch_one(&mut **tx).await?;
    let mut binding =
        json!({"project_id":row.try_get::<Uuid,_>("project_id")?,"session_id":context.session_id,
        "workspace_id":context.workspace_id,
        "owned_publication_branch":format!("starkbot/{}",context.session_id),
        "user_id":row.try_get::<Option<Uuid>,_>("user_id")?,"membership_id":row.try_get::<Option<Uuid>,_>("membership_id")?,
        "membership_version":row.try_get::<Option<i64>,_>("membership_version")?,"credential_id":row.try_get::<Option<Uuid>,_>("credential_id")?,
        "credential_kind":row.try_get::<Option<String>,_>("credential_kind")?,"integration_id":row.try_get::<Option<Uuid>,_>("integration_id")?,
        "integration_version":row.try_get::<Option<i64>,_>("integration_version")?,
        "provider_integration_id":row.try_get::<Option<Uuid>,_>("provider_integration_id")?,
        "provider_integration_version":row.try_get::<Option<i64>,_>("provider_integration_version")?});
    // The exact repository/checkout the action targets. Absent for tools without
    // one, so their approval digests are unchanged.
    let target = starkbot_buildr::approval_target(call, context);
    if !target.is_null() {
        binding["target"] = target;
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
