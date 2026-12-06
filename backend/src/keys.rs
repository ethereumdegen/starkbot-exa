//! The two at-rest encryption keys (`INTEGRATION_ENCRYPTION_KEY`, `SECRET_STORE_ENCRYPTION_KEY`):
//! base64 of 32 random bytes. When a key is not set in the environment it is generated once
//! into `${DATA_DIR}/keys.json` (mode 0600, written atomically) and read back on every later
//! boot. Environment values always win and are never written to the file.
//!
//! The database remembers which keys its data was encrypted with: a key-check value
//! (HMAC-SHA256 of a constant under each key) in `instance_meta`, written on the first boot
//! that has none. A later boot with a different key refuses to start ([`verify_checks`]).
use anyhow::{Context, bail};
use base64::{Engine, engine::general_purpose::STANDARD};
use hmac::{Hmac, Mac};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::{io::Write, path::Path};

pub const KEYS_FILE: &str = "keys.json";
const CHECK_MESSAGE: &[u8] = b"starkbot-exa encryption key check v1";

/// The key-check value of a base64 key: hex HMAC-SHA256 of a fixed message.
pub fn check_value(key: &str) -> anyhow::Result<String> {
    let bytes = STANDARD.decode(key.trim()).context("key is not base64")?;
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(&bytes).context("key length")?;
    mac.update(CHECK_MESSAGE);
    Ok(hex::encode(mac.finalize().into_bytes()))
}

/// Compares the active keys with the checks stored in the database; stores any missing
/// check (fresh or older databases). A mismatch is an error naming the key and the fix.
/// Before a missing check is stored, a database that already holds ciphertext under that
/// key (integrations, or Secrets Store entries) must have one of them decrypt with the
/// active key: otherwise a wrong key would be recorded as the right one.
pub async fn verify_checks(db: &crate::db::Db, integration: &str, secret_store: &str) -> anyhow::Result<()> {
    let mut tx = db.write().await?;
    let mut mismatched = Vec::new();
    for (name, key) in [("INTEGRATION_ENCRYPTION_KEY", integration), ("SECRET_STORE_ENCRYPTION_KEY", secret_store)] {
        let expected = check_value(key).with_context(|| format!("{name} is invalid"))?;
        let row = format!("key_check.{name}");
        let stored: Option<String> = sqlx::query_scalar("SELECT value FROM instance_meta WHERE name=$1")
            .bind(&row)
            .fetch_optional(&mut *tx)
            .await?;
        match stored {
            Some(stored) if stored == expected => {}
            Some(_) => mismatched.push(name),
            None if !opens_existing(&mut tx, name, key).await? => mismatched.push(name),
            None => {
                sqlx::query("INSERT INTO instance_meta(name,value,updated_at) VALUES($1,$2,$3)")
                    .bind(&row)
                    .bind(&expected)
                    .bind(crate::db::ts(crate::db::now()))
                    .execute(&mut *tx)
                    .await?;
            }
        }
    }
    if !mismatched.is_empty() {
        tx.rollback().await?;
        bail!(
            "{} does not match the key this database's encrypted data was written with. Refusing to start: \
             stored connection secrets and Secrets Store values would be unreadable. Restore the previous value: \
             an environment variable overrides {KEYS_FILE} in DATA_DIR, so either unset the variable to use the \
             file, set it to the previous value, or restore the {KEYS_FILE} that belongs to this database (for \
             example from the backup's keys file).",
            mismatched.join(" and ")
        );
    }
    tx.commit().await?;
    Ok(())
}

/// Whether `key` (the key named `name`) decrypts at least one ciphertext stored under it,
/// or none is stored yet.
async fn opens_existing(tx: &mut sqlx::SqliteConnection, name: &str, key: &str) -> anyhow::Result<bool> {
    use sqlx::Row;
    let sample: Vec<(String, String)> = if name == "INTEGRATION_ENCRYPTION_KEY" {
        sqlx::query("SELECT id,kind,version,secret_ciphertext FROM integrations WHERE secret_ciphertext LIKE 'v1:%' ORDER BY created_at DESC LIMIT 16")
            .fetch_all(&mut *tx)
            .await?
            .iter()
            .map(|row| -> anyhow::Result<_> {
                let id = uuid::Uuid::parse_str(&row.try_get::<String, _>("id")?)?;
                Ok((crate::integrations::associated_data(id, &row.try_get::<String, _>("kind")?, row.try_get("version")?), row.try_get("secret_ciphertext")?))
            })
            .collect::<anyhow::Result<_>>()?
    } else {
        sqlx::query("SELECT id,vault_id,name,ciphertext FROM secret_entries WHERE ciphertext LIKE 'v1:%' ORDER BY created_at DESC LIMIT 16")
            .fetch_all(&mut *tx)
            .await?
            .iter()
            .map(|row| -> anyhow::Result<_> {
                let id = uuid::Uuid::parse_str(&row.try_get::<String, _>("id")?)?;
                let vault = uuid::Uuid::parse_str(&row.try_get::<String, _>("vault_id")?)?;
                Ok((crate::bots::secret_aad(vault, id, &row.try_get::<String, _>("name")?), row.try_get("ciphertext")?))
            })
            .collect::<anyhow::Result<_>>()?
    };
    if sample.is_empty() {
        return Ok(true);
    }
    use aes_gcm::{Aes256Gcm, KeyInit, Nonce, aead::{Aead, Payload}};
    let cipher = Aes256Gcm::new_from_slice(&STANDARD.decode(key.trim())?).context("key length")?;
    Ok(sample.iter().any(|(aad, ciphertext)| {
        let Some(bytes) = ciphertext.strip_prefix("v1:").and_then(|encoded| STANDARD.decode(encoded).ok()) else {
            return false;
        };
        bytes.len() >= 28 && cipher.decrypt(Nonce::from_slice(&bytes[..12]), Payload { msg: &bytes[12..], aad: aad.as_bytes() }).is_ok()
    }))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Keys {
    pub integration: String,
    pub secret_store: String,
}

#[derive(Default, Serialize, Deserialize)]
struct Stored {
    #[serde(rename = "INTEGRATION_ENCRYPTION_KEY", default, skip_serializing_if = "Option::is_none")]
    integration: Option<String>,
    #[serde(rename = "SECRET_STORE_ENCRYPTION_KEY", default, skip_serializing_if = "Option::is_none")]
    secret_store: Option<String>,
}

fn generate() -> String {
    let mut bytes = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut bytes);
    STANDARD.encode(bytes)
}

/// Accepts only base64 of exactly 32 bytes.
fn validate(name: &str, value: &str) -> anyhow::Result<()> {
    match STANDARD.decode(value.trim()) {
        Ok(bytes) if bytes.len() == 32 => Ok(()),
        _ => bail!("{name} must contain a base64-encoded 32-byte key"),
    }
}

/// Resolves both keys: environment values first, then `keys.json`, generating (and
/// persisting) any key found in neither.
pub fn load(
    data_dir: &Path,
    env_integration: Option<String>,
    env_secret_store: Option<String>,
) -> anyhow::Result<Keys> {
    let path = data_dir.join(KEYS_FILE);
    let mut stored = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice::<Stored>(&bytes)
            .with_context(|| format!("{} is not valid JSON", path.display()))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Stored::default(),
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    let mut changed = false;
    if env_integration.is_none() && stored.integration.is_none() {
        stored.integration = Some(generate());
        changed = true;
    }
    if env_secret_store.is_none() && stored.secret_store.is_none() {
        stored.secret_store = Some(generate());
        changed = true;
    }
    if changed {
        write_private(data_dir, &path, &serde_json::to_vec_pretty(&stored)?)?;
    }
    let source = |env: Option<String>, file: Option<String>| env.or(file).map(|v| v.trim().to_owned());
    let keys = Keys {
        integration: source(env_integration, stored.integration).unwrap_or_default(),
        secret_store: source(env_secret_store, stored.secret_store).unwrap_or_default(),
    };
    validate("INTEGRATION_ENCRYPTION_KEY", &keys.integration)?;
    validate("SECRET_STORE_ENCRYPTION_KEY", &keys.secret_store)?;
    Ok(keys)
}

/// Writes `bytes` to a 0600 temporary file in `dir`, syncs it, then renames it over `path`.
fn write_private(dir: &Path, path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let temporary = dir.join(format!(".{KEYS_FILE}.{}.tmp", uuid::Uuid::new_v4()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let result = (|| {
        let mut file = options
            .open(&temporary)
            .with_context(|| format!("creating {}", temporary.display()))?;
        file.write_all(bytes)?;
        file.sync_all()?;
        std::fs::rename(&temporary, path).with_context(|| format!("writing {}", path.display()))?;
        if let Ok(directory) = std::fs::File::open(dir) {
            let _ = directory.sync_all();
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

/// Names of the keys that a copy of `keys.json` (`file`: its bytes, `None` when absent)
/// cannot restore: a key whose effective value (`integration` / `secret_store`, falling
/// back to the file's own) differs from the file's, e.g. set in the environment, or that
/// is resolved nowhere. Data encrypted under such a key needs that value kept separately.
pub fn not_in_file(file: Option<&[u8]>, integration: Option<&str>, secret_store: Option<&str>) -> Vec<&'static str> {
    let stored: Stored = file.and_then(|bytes| serde_json::from_slice(bytes).ok()).unwrap_or_default();
    [
        ("INTEGRATION_ENCRYPTION_KEY", integration, stored.integration),
        ("SECRET_STORE_ENCRYPTION_KEY", secret_store, stored.secret_store),
    ]
    .into_iter()
    .filter(|(_, effective, stored)| {
        let stored = stored.as_deref().map(str::trim);
        let effective = effective.map(str::trim).or(stored);
        effective.is_none() || effective != stored
    })
    .map(|(name, ..)| name)
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::tests::TempDir;

    #[test]
    fn generated_once_and_stable_across_restarts() {
        let dir = TempDir::new();
        let first = load(&dir.0, None, None).unwrap();
        assert_ne!(first.integration, first.secret_store);
        for key in [&first.integration, &first.secret_store] {
            assert_eq!(STANDARD.decode(key).unwrap().len(), 32);
        }
        let file = std::fs::read(dir.0.join(KEYS_FILE)).unwrap();
        let second = load(&dir.0, None, None).unwrap();
        assert_eq!(first, second, "a restart reads the same keys");
        assert_eq!(file, std::fs::read(dir.0.join(KEYS_FILE)).unwrap(), "the file is not rewritten");
        let leftovers = std::fs::read_dir(&dir.0).unwrap().filter(|e| e.as_ref().unwrap().file_name() != KEYS_FILE).count();
        assert_eq!(leftovers, 0, "no temporary files remain");
    }

    #[cfg(unix)]
    #[test]
    fn key_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new();
        load(&dir.0, None, None).unwrap();
        let mode = std::fs::metadata(dir.0.join(KEYS_FILE)).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn environment_values_win_and_are_never_persisted() {
        let dir = TempDir::new();
        let generated = load(&dir.0, None, None).unwrap();
        let env = STANDARD.encode([7u8; 32]);
        let keys = load(&dir.0, Some(env.clone()), None).unwrap();
        assert_eq!(keys.integration, env);
        assert_eq!(keys.secret_store, generated.secret_store);
        assert!(!String::from_utf8(std::fs::read(dir.0.join(KEYS_FILE)).unwrap()).unwrap().contains(&env));

        // Both keys from the environment: nothing is generated or written.
        let fresh = TempDir::new();
        let other = STANDARD.encode([9u8; 32]);
        let keys = load(&fresh.0, Some(env.clone()), Some(other.clone())).unwrap();
        assert_eq!(keys, Keys { integration: env, secret_store: other });
        assert!(!fresh.0.join(KEYS_FILE).exists());
    }

    #[test]
    fn malformed_keys_are_refused_with_their_name() {
        let dir = TempDir::new();
        let error = load(&dir.0, Some("short".into()), None).unwrap_err().to_string();
        assert!(error.contains("INTEGRATION_ENCRYPTION_KEY"), "{error}");
        std::fs::write(dir.0.join(KEYS_FILE), b"not json").unwrap();
        assert!(load(&dir.0, None, None).is_err());
    }

    #[tokio::test]
    async fn a_changed_key_is_refused_at_boot_by_the_stored_key_check() {
        let dir = TempDir::new();
        let db = crate::db::Db::open(&dir.0).await.unwrap();
        let generated = load(&dir.0, None, None).unwrap();
        // First boot (fresh or a database from before key checks): the checks are written.
        verify_checks(&db, &generated.integration, &generated.secret_store).await.unwrap();
        let stored: Vec<String> = sqlx::query_scalar("SELECT name FROM instance_meta ORDER BY name").fetch_all(&db.reader).await.unwrap();
        assert_eq!(stored, ["key_check.INTEGRATION_ENCRYPTION_KEY", "key_check.SECRET_STORE_ENCRYPTION_KEY"]);
        verify_checks(&db, &generated.integration, &generated.secret_store).await.unwrap();
        // An environment key now overrides keys.json with a different value.
        let other = STANDARD.encode([3u8; 32]);
        let keys = load(&dir.0, Some(other), None).unwrap();
        let error = verify_checks(&db, &keys.integration, &keys.secret_store).await.unwrap_err().to_string();
        assert!(error.starts_with("INTEGRATION_ENCRYPTION_KEY does not match"), "{error}");
        assert!(!error.contains("SECRET_STORE_ENCRYPTION_KEY") && error.contains("unset the variable"), "{error}");
        // A restored database without its keys.json: a regenerated pair is refused too.
        std::fs::remove_file(dir.0.join(KEYS_FILE)).unwrap();
        let regenerated = load(&dir.0, None, None).unwrap();
        let error = verify_checks(&db, &regenerated.integration, &regenerated.secret_store).await.unwrap_err().to_string();
        assert!(error.starts_with("INTEGRATION_ENCRYPTION_KEY and SECRET_STORE_ENCRYPTION_KEY"), "{error}");
        // The original keys still pass; nothing was overwritten.
        verify_checks(&db, &generated.integration, &generated.secret_store).await.unwrap();

        // The server's boot path runs the check.
        let f = crate::auth_tests::Fixture::new(&[]).await;
        let checks: i64 = sqlx::query_scalar("SELECT count(*) FROM instance_meta WHERE name LIKE 'key_check.%'").fetch_one(&f.state.db.reader).await.unwrap();
        assert_eq!(checks, 2);
    }

    fn seal(key: &str, aad: &str, plaintext: &str) -> String {
        use aes_gcm::{Aes256Gcm, KeyInit, Nonce, aead::{Aead, Payload}};
        let cipher = Aes256Gcm::new_from_slice(&STANDARD.decode(key).unwrap()).unwrap();
        let nonce = [5u8; 12];
        let mut bytes = nonce.to_vec();
        bytes.extend(cipher.encrypt(Nonce::from_slice(&nonce), Payload { msg: plaintext.as_bytes(), aad: aad.as_bytes() }).unwrap());
        format!("v1:{}", STANDARD.encode(bytes))
    }

    #[tokio::test]
    async fn the_first_key_check_is_stored_only_for_a_key_that_opens_existing_ciphertext() {
        let dir = TempDir::new();
        let db = crate::db::Db::open(&dir.0).await.unwrap();
        let (integration, secret_store) = (STANDARD.encode([1u8; 32]), STANDARD.encode([2u8; 32]));
        let wrong = STANDARD.encode([8u8; 32]);
        // A database from before key checks that already holds ciphertext under both keys.
        sqlx::query("PRAGMA foreign_keys=OFF").execute(&db.writer).await.unwrap();
        let (connection, vault, secret) = (uuid::Uuid::new_v4(), uuid::Uuid::new_v4(), uuid::Uuid::new_v4());
        let now = crate::db::ts(crate::db::now());
        sqlx::query("INSERT INTO integrations(id,kind,name,secret_ciphertext,created_at) VALUES($1,'buildr','Buildr',$2,$3)")
            .bind(crate::db::id(connection))
            .bind(seal(&integration, &crate::integrations::associated_data(connection, "buildr", 1), "bsk_live"))
            .bind(&now)
            .execute(&db.writer)
            .await
            .unwrap();
        sqlx::query("INSERT INTO secret_entries(id,vault_id,name,ciphertext,created_by,created_at,updated_at) VALUES($1,$2,'TOKEN',$3,$4,$5,$5)")
            .bind(crate::db::id(secret))
            .bind(crate::db::id(vault))
            .bind(seal(&secret_store, &crate::bots::secret_aad(vault, secret, "TOKEN"), "value-123456"))
            .bind(crate::db::id(uuid::Uuid::new_v4()))
            .bind(&now)
            .execute(&db.writer)
            .await
            .unwrap();
        let checks = || async { sqlx::query_scalar::<_, i64>("SELECT count(*) FROM instance_meta WHERE name LIKE 'key_check.%'").fetch_one(&db.reader).await.unwrap() };
        // A wrong key is refused with the usual message, and no check is recorded for it.
        let error = verify_checks(&db, &wrong, &secret_store).await.unwrap_err().to_string();
        assert!(error.starts_with("INTEGRATION_ENCRYPTION_KEY does not match"), "{error}");
        let error = verify_checks(&db, &integration, &wrong).await.unwrap_err().to_string();
        assert!(error.starts_with("SECRET_STORE_ENCRYPTION_KEY does not match"), "{error}");
        assert_eq!(checks().await, 0);
        // The operator restores the right keys: they are accepted and recorded.
        verify_checks(&db, &integration, &secret_store).await.unwrap();
        assert_eq!(checks().await, 2);
        verify_checks(&db, &integration, &secret_store).await.unwrap();
    }
}
