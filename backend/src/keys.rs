//! The two at-rest encryption keys (`INTEGRATION_ENCRYPTION_KEY`, `SECRET_STORE_ENCRYPTION_KEY`):
//! base64 of 32 random bytes. When a key is not set in the environment it is generated once
//! into `${DATA_DIR}/keys.json` (mode 0600, written atomically) and read back on every later
//! boot. Environment values always win and are never written to the file.
use anyhow::{Context, bail};
use base64::{Engine, engine::general_purpose::STANDARD};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::{io::Write, path::Path};

pub const KEYS_FILE: &str = "keys.json";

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
}
