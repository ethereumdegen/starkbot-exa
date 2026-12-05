//! Secrets Store use by bots. A vault reaches a bot through a live grant
//! (`bot_secret_grants`: not revoked or expired, its owner an enabled non-viewer user).
//! `metadata` grants let the bot see names; `use` grants let a shell call (`bash`,
//! `build`, `test`, `serve`) name entries in `secrets`, which the runtime decrypts at
//! dispatch and sends as Buildr `env` under the same name. Every such call needs an exact
//! approval naming the secrets (bound into its digest by [`binding`]); each injection is
//! audited ([`audit`]) and the values join the run's redaction set ([`run_values`]).
//! The model receives names, never values.
use crate::{
    AppState, bots,
    db::{self, RowExt},
};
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
        "SELECT e.id,e.vault_id,e.name,e.metadata,e.key_version,e.ciphertext,g.scope FROM secret_entries e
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

/// The current values of the entries `run_id` injected, so a resumed run redacts them
/// again. An entry that can no longer be decrypted is skipped with a warning.
pub(crate) async fn run_values(state: &AppState, tx: &mut SqliteConnection, run_id: Uuid) -> Result<Vec<String>> {
    let rows = sqlx::query(
        "SELECT DISTINCT e.id,e.vault_id,e.name,e.ciphertext FROM secret_access_audit a JOIN secret_entries e ON e.id=a.secret_id
          WHERE a.run_id=$1 AND a.operation='use'",
    )
    .bind(db::id(run_id))
    .fetch_all(&mut *tx)
    .await?;
    let mut values = Vec::with_capacity(rows.len());
    for row in rows {
        let name: String = row.try_get("name")?;
        match decrypt_value(state, row.uuid("vault_id")?, row.uuid("id")?, &name, &row.try_get::<String, _>("ciphertext")?) {
            Ok(value) => values.push(value),
            Err(error) => tracing::warn!(%run_id, secret = %name, "an injected secret cannot rejoin the run's redaction set: {error}"),
        }
    }
    Ok(values)
}

/// The backend-owned `secrets_list` tool (Read).
pub fn definition() -> ToolDefinition {
    ToolDefinition {
        name: "secrets_list".into(),
        description: crate::prompts::PROMPTS.tool("secrets_list"),
        parameters: json!({"type":"object","properties":{},"additionalProperties":false}),
    }
}
