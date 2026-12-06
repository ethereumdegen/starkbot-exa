//! Secrets Store use by bots. A vault reaches a bot through a live grant
//! (`bot_secret_grants`: not revoked or expired, its owner an enabled non-viewer user).
//! `metadata` grants let the bot see names; `use` grants let a shell call (`bash`,
//! `build`, `test`, `serve`) name entries in `secrets`, which the runtime decrypts at
//! dispatch and sends as Buildr `env` under the same name. Every such call needs an exact
//! approval naming the secrets (bound into its digest by [`binding`]) that only the owner
//! of every named vault may give ([`approver_owns`]); each injection is audited
//! ([`audit`]). Every run of the bot, and the bot's API output, redact the values of all
//! secrets granted to it or ever used by it ([`bot_values`]). The model receives names,
//! never values.
use crate::{
    AppState,
    auth::{ApiError, ApiResult, Principal},
    bots,
    db::{self, RowExt},
};
use axum::http::StatusCode;
use aes_gcm::{
    Nonce,
    aead::{Aead, Payload},
};
use anyhow::{Context, Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use sqlx::{Row, SqliteConnection};
use starkbot_core::ToolDefinition;
use uuid::Uuid;

/// A live Secrets Store entry granted to a bot.
pub(crate) struct Granted {
    pub id: Uuid,
    pub vault_id: Uuid,
    /// The vault's owner: the only user who may approve this entry's use.
    pub owner_user_id: Uuid,
    pub name: String,
    pub description: Option<String>,
    pub key_version: i64,
    /// `use` or `metadata`.
    pub scope: String,
    ciphertext: String,
}

/// The bot's granted entries, by name.
pub(crate) async fn granted(tx: &mut SqliteConnection, bot_id: Uuid) -> Result<Vec<Granted>> {
    let rows = sqlx::query(
        "SELECT e.id,e.vault_id,v.owner_user_id,e.name,e.metadata,e.key_version,e.ciphertext,g.scope FROM secret_entries e
           JOIN bot_secret_grants g ON g.vault_id=e.vault_id AND g.bot_id=$1 AND g.revoked_at IS NULL AND (g.expires_at IS NULL OR g.expires_at>$2)
           JOIN secret_vaults v ON v.id=e.vault_id
           JOIN users u ON u.id=v.owner_user_id AND u.disabled_at IS NULL AND u.role<>'viewer'
          WHERE e.revoked_at IS NULL ORDER BY e.name,e.vault_id",
    )
    .bind(db::id(bot_id))
    .bind(db::ts(db::now()))
    .fetch_all(&mut *tx)
    .await?;
    rows.iter()
        .map(|row| {
            let metadata: Value = row.try_get("metadata")?;
            Ok(Granted {
                id: row.uuid("id")?,
                vault_id: row.uuid("vault_id")?,
                owner_user_id: row.uuid("owner_user_id")?,
                name: row.try_get("name")?,
                description: metadata["description"].as_str().map(str::to_owned).filter(|d| !d.trim().is_empty()),
                key_version: row.try_get("key_version")?,
                scope: row.try_get("scope")?,
                ciphertext: row.try_get("ciphertext")?,
            })
        })
        .collect()
}

/// Why `entry` cannot be injected, or `None` when it can.
fn unusable(entry: &Granted, all: &[Granted]) -> Option<String> {
    if entry.scope != "use" {
        Some("granted for listing only; its owner can grant use on the bot's page".into())
    } else if let Some(refusal) = starkbot_buildr::env::name_refusal(&entry.name) {
        Some(format!("its name cannot be an environment variable: {refusal}"))
    } else if all.iter().filter(|other| other.name == entry.name).count() > 1 {
        Some("more than one user granted a secret with this name; one of them must rename theirs".into())
    } else {
        None
    }
}

/// The `secrets_list` result: names, descriptions and whether each can be injected.
pub(crate) fn list(all: &[Granted]) -> Value {
    let secrets: Vec<Value> = all
        .iter()
        .map(|entry| {
            let mut item = json!({"name":entry.name,"usable":true});
            if let Some(description) = &entry.description {
                item["description"] = json!(description);
            }
            if let Some(reason) = unusable(entry, all) {
                item["usable"] = json!(false);
                item["reason"] = json!(reason);
            }
            item
        })
        .collect();
    let message = if secrets.is_empty() {
        "No Secrets Store entries are granted to this bot. A user grants their vault on the bot's page."
    } else {
        "Pass usable names in the secrets argument of bash, build, test or serve; each becomes an environment variable of that name after the user's exact approval. Values are never shown to you and are redacted from output."
    };
    json!({"secrets":secrets,"message":message})
}

/// The usable entries for exactly `names`, or the refusal to report to the model.
pub(crate) fn resolve<'a>(all: &'a [Granted], names: &[String]) -> std::result::Result<Vec<&'a Granted>, String> {
    names
        .iter()
        .map(|name| match all.iter().find(|entry| &entry.name == name) {
            None => Err(format!("Secret {name} is not granted to this bot; call secrets_list for the names you may use. Nothing was executed.")),
            Some(entry) => match unusable(entry, all) {
                Some(reason) => Err(format!("Secret {name} cannot be used: {reason}. Nothing was executed.")),
                None => Ok(entry),
            },
        })
        .collect()
}

/// The approval binding's `secrets`: each name with the exact entry and version it
/// resolves to now (`secret_id` null when it does not), so replacing, revoking or
/// ungranting a secret invalidates an approval made for it.
pub(crate) async fn binding(tx: &mut SqliteConnection, bot_id: Uuid, names: &[String]) -> Result<Value> {
    let all = granted(tx, bot_id).await?;
    Ok(Value::Array(
        names
            .iter()
            .map(|name| match resolve(&all, std::slice::from_ref(name)).ok().and_then(|found| found.into_iter().next()) {
                Some(entry) => json!({"name":name,"secret_id":entry.id,"key_version":entry.key_version}),
                None => json!({"name":name,"secret_id":null}),
            })
            .collect(),
    ))
}

/// Decrypts one entry (the AAD binds vault, id and name).
pub(crate) fn decrypt(state: &AppState, entry: &Granted) -> Result<String> {
    decrypt_value(state, entry.vault_id, entry.id, &entry.name, &entry.ciphertext)
}

fn decrypt_value(state: &AppState, vault_id: Uuid, id: Uuid, name: &str, ciphertext: &str) -> Result<String> {
    let cipher = bots::secrets_cipher(state).map_err(|e| anyhow::anyhow!("{}", e.2))?;
    let bytes = STANDARD.decode(ciphertext.strip_prefix("v1:").context("unknown secret ciphertext version")?)?;
    if bytes.len() < 12 {
        bail!("secret ciphertext is truncated");
    }
    let aad = bots::secret_aad(vault_id, id, name);
    let plain = cipher
        .decrypt(Nonce::from_slice(&bytes[..12]), Payload { msg: &bytes[12..], aad: aad.as_bytes() })
        .map_err(|_| anyhow::anyhow!("secret {name} could not be decrypted with SECRET_STORE_ENCRYPTION_KEY"))?;
    Ok(String::from_utf8(plain)?)
}

/// Records one injection per entry: the secret, bot, run, tool call, approval and its
/// approver (`user_id`). Written in the dispatch checkpoint transaction.
pub(crate) async fn audit(
    tx: &mut SqliteConnection,
    entries: &[&Granted],
    bot_id: Uuid,
    run_id: Uuid,
    call_id: &str,
    approval: (Uuid, Option<Uuid>),
) -> Result<()> {
    let now = db::ts(db::now());
    for entry in entries {
        sqlx::query(
            "INSERT INTO secret_access_audit(id,vault_id,secret_id,bot_id,user_id,run_id,operation,call_id,approval_id,created_at) VALUES($1,$2,$3,$4,$5,$6,'use',$7,$8,$9)",
        )
        .bind(db::id(Uuid::new_v4()))
        .bind(db::id(entry.vault_id))
        .bind(db::id(entry.id))
        .bind(db::id(bot_id))
        .bind(db::opt_id(approval.1))
        .bind(db::id(run_id))
        .bind(call_id)
        .bind(db::id(approval.0))
        .bind(&now)
        .execute(&mut *tx)
        .await?;
    }
    Ok(())
}

/// Refuses resolving an approval whose `binding` names secrets unless `principal` is a
/// browser session of the user who owns the vault of every named secret. Members, other
/// admins and API keys get 403; a name that no longer resolves gets 409.
pub(crate) async fn approver_owns(tx: &mut SqliteConnection, principal: &Principal, binding: &Value) -> ApiResult<()> {
    let Some(secrets) = binding["secrets"].as_array().filter(|secrets| !secrets.is_empty()) else {
        return Ok(());
    };
    for secret in secrets {
        let name = secret["name"].as_str().unwrap_or_default();
        let Some(id) = secret["secret_id"].as_str() else {
            return Err(ApiError::conflict(format!("secret {name} is no longer granted to this bot; deny this approval")));
        };
        let owner: Option<String> = sqlx::query_scalar("SELECT v.owner_user_id FROM secret_entries e JOIN secret_vaults v ON v.id=e.vault_id WHERE e.id=$1")
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
        if principal.credential_kind != "session" || owner != Some(principal.user_id.to_string()) {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "forbidden",
                format!("only the owner of secret {name} can approve its use, from a signed-in browser"),
            ));
        }
    }
    Ok(())
}

/// Adds `owner: {user_id, name, email}` (or `null` when the entry no longer resolves) to
/// each of `binding.secrets`, so a reviewer sees who must approve. Response-only: the
/// stored binding, and so the approval digest, never holds it.
pub(crate) async fn name_owners(tx: &mut SqliteConnection, binding: &mut Value) -> ApiResult<()> {
    let Some(secrets) = binding.get_mut("secrets").and_then(Value::as_array_mut) else {
        return Ok(());
    };
    for secret in secrets.iter_mut().filter(|secret| secret.is_object()) {
        let owner = match secret["secret_id"].as_str() {
            Some(id) => sqlx::query(
                "SELECT u.id,u.display_name,u.email FROM secret_entries e JOIN secret_vaults v ON v.id=e.vault_id JOIN users u ON u.id=v.owner_user_id WHERE e.id=$1",
            )
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?
            .map(|row| -> Result<Value, sqlx::Error> {
                Ok(json!({"user_id":row.uuid("id")?,"name":row.try_get::<Option<String>, _>("display_name")?,"email":row.try_get::<String, _>("email")?}))
            })
            .transpose()?
            .unwrap_or(Value::Null),
            None => Value::Null,
        };
        secret["owner"] = owner;
    }
    Ok(())
}

/// The bot's redaction set: `(name, current value, injected by run_id)` of every entry
/// whose vault is granted to `bot_id` now, or that any run of the bot ever injected
/// (`secret_access_audit`), including revoked entries while their ciphertext remains.
/// Values shorter than [`starkbot_buildr::env::MIN_VALUE_BYTES`] are left out: a short
/// value (`main`, `3000`) would mask ordinary text, and none was ever injected (injection
/// refuses them). An entry that can no longer be decrypted is skipped with a warning. A
/// value overwritten by a replace, or an entry whose row is gone, is no longer known and
/// cannot be redacted.
pub(crate) async fn bot_values(state: &AppState, tx: &mut SqliteConnection, bot_id: Uuid, run_id: Option<Uuid>) -> Result<Vec<(String, String, bool)>> {
    let rows = sqlx::query(
        "SELECT e.id,e.vault_id,e.name,e.ciphertext,
                e.id IN (SELECT secret_id FROM secret_access_audit WHERE run_id=$2 AND operation='use') AS injected
           FROM secret_entries e
          WHERE e.vault_id IN (SELECT vault_id FROM bot_secret_grants WHERE bot_id=$1 AND revoked_at IS NULL)
             OR e.id IN (SELECT secret_id FROM secret_access_audit WHERE bot_id=$1 AND operation='use')",
    )
    .bind(db::id(bot_id))
    .bind(run_id.map(db::id))
    .fetch_all(&mut *tx)
    .await?;
    let mut values = Vec::with_capacity(rows.len());
    for row in rows {
        let name: String = row.try_get("name")?;
        match decrypt_value(state, row.uuid("vault_id")?, row.uuid("id")?, &name, &row.try_get::<String, _>("ciphertext")?) {
            Ok(value) if value.len() < starkbot_buildr::env::MIN_VALUE_BYTES => {}
            Ok(value) => values.push((name, value, row.try_get::<bool, _>("injected")?)),
            Err(error) => tracing::warn!(%bot_id, secret = %name, "a secret cannot join the bot's redaction set: {error}"),
        }
    }
    Ok(values)
}

/// `config` whose redaction set also holds the bot's secret values ([`bot_values`]), for
/// API output of the bot's sessions and workspace.
pub(crate) async fn bot_redaction(state: &AppState, bot_id: Uuid) -> ApiResult<std::sync::Arc<crate::config::Config>> {
    let mut tx = state.db.read().await?;
    let values = bot_values(state, &mut tx, bot_id, None).await.map_err(|e| ApiError::unavailable(e.to_string()))?;
    tx.commit().await?;
    Ok(with_values(&state.config, values))
}

/// `config` plus `values` in its named redaction set (deduplicated). A value marked
/// injected (by the run this configuration belongs to) also joins `config.secrets`, so a
/// tool call naming it is refused ([`crate::store::holds_credential`]); the others are
/// redaction-only.
pub(crate) fn with_values(
    config: &std::sync::Arc<crate::config::Config>,
    values: Vec<(String, String, bool)>,
) -> std::sync::Arc<crate::config::Config> {
    if values.is_empty() {
        return config.clone();
    }
    let mut next = (**config).clone();
    for (name, value, injected) in values {
        if value.is_empty() {
            continue;
        }
        if injected && !next.secrets.contains(&value) {
            next.secrets.push(value.clone());
        }
        if !next.named_secrets.iter().any(|(_, known)| *known == value) {
            next.named_secrets.push((name, value));
        }
    }
    std::sync::Arc::new(next)
}

/// The backend-owned `secrets_list` tool (Read).
pub fn definition() -> ToolDefinition {
    ToolDefinition {
        name: "secrets_list".into(),
        description: crate::prompts::PROMPTS.tool("secrets_list"),
        parameters: json!({"type":"object","properties":{},"additionalProperties":false}),
    }
}
