//! Secrets injected into one shell call as Buildr `env` (`POST .../exec|build|test|serve`).
//! The rules mirror Buildr's own validation so a refusal happens before dispatch: a name
//! matches `^[A-Z_][A-Z0-9_]{0,63}$` and is not one the shell, the dynamic linker or a
//! language runtime interprets (nor one Buildr's launch scripts use); at most 32 entries;
//! each value is 8..=16384 bytes without NUL, all values together at most 64 KiB. Values
//! shorter than 8 bytes are refused because Buildr redacts every value from command
//! output, and a short value would collide with ordinary output.
use anyhow::{Result, bail};
use serde::{Serialize, Serializer};
use std::collections::BTreeMap;

pub const MAX_ENTRIES: usize = 32;
pub const MIN_VALUE_BYTES: usize = 8;
pub const MAX_VALUE_BYTES: usize = 16 * 1024;
pub const MAX_TOTAL_BYTES: usize = 64 * 1024;

/// Names Buildr refuses outright: shell, loader and runtime controls, plus the variables
/// Buildr's own launch scripts assign.
const DENIED: &[&str] = &[
    "PATH", "HOME", "USER", "LOGNAME", "SHELL", "PWD", "OLDPWD", "IFS", "ENV", "BASH_ENV", "CDPATH", "PS1", "PS2", "PS3",
    "PS4", "PROMPT_COMMAND", "SHELLOPTS", "BASHOPTS", "GLOBIGNORE", "HOSTNAME", "TERM", "TMPDIR", "TZ", "LANG",
    "LANGUAGE", "MAIL", "HISTFILE", "INPUTRC", "SSH_AUTH_SOCK", "NODE_OPTIONS", "PYTHONPATH", "PYTHONHOME",
    "PYTHONSTARTUP", "PERL5LIB", "PERL5OPT", "PERLLIB", "RUBYOPT", "RUBYLIB", "JAVA_TOOL_OPTIONS", "_",
    "CMD", "D", "DEADLINE_MS", "WD", "SRV", "PG", "F", "FP", "P",
];
/// Name prefixes Buildr refuses (dynamic linker, bash internals, locale, git, Buildr).
const DENIED_PREFIXES: &[&str] = &["LD_", "DYLD_", "BASH_", "LC_", "GIT_", "BUILDR_"];

/// Why `name` cannot be an injected environment variable, or `None` when it can.
pub fn name_refusal(name: &str) -> Option<String> {
    let bytes = name.as_bytes();
    let shaped = !bytes.is_empty()
        && bytes.len() <= 64
        && (bytes[0].is_ascii_uppercase() || bytes[0] == b'_')
        && bytes.iter().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || *b == b'_');
    if !shaped {
        return Some(format!("{name:?} is not an environment variable name (A-Z, 0-9 and _, not starting with a digit, at most 64)"));
    }
    if DENIED.contains(&name) || DENIED_PREFIXES.iter().any(|prefix| name.starts_with(prefix)) {
        return Some(format!("{name} is reserved by the shell or the workspace and cannot carry a secret"));
    }
    None
}

/// Validates the `secrets` argument of a shell tool: unique, allowed names, at most 32.
pub fn check_names(names: &[String]) -> Result<()> {
    if names.len() > MAX_ENTRIES {
        bail!("at most {MAX_ENTRIES} secrets per call");
    }
    for (index, name) in names.iter().enumerate() {
        if let Some(refusal) = name_refusal(name) {
            bail!("secrets: {refusal}");
        }
        if names[..index].contains(name) {
            bail!("secrets: {name} is listed twice");
        }
    }
    Ok(())
}

/// Why `value` cannot be injected (never quoting the value), or `None` when it can.
pub fn value_refusal(value: &str) -> Option<String> {
    if value.len() < MIN_VALUE_BYTES || value.len() > MAX_VALUE_BYTES {
        Some(format!("its value must be {MIN_VALUE_BYTES}..={MAX_VALUE_BYTES} bytes (shorter values would collide with ordinary output when redacted)"))
    } else if value.contains('\0') {
        Some("its value contains a NUL byte".into())
    } else {
        None
    }
}

/// Decrypted secrets for exactly one dispatch. Serializes as Buildr's `env` object; its
/// `Debug` never shows values. Built only by the runtime, never persisted.
#[derive(Clone, Default)]
pub struct SecretEnv(BTreeMap<String, String>);

impl SecretEnv {
    /// Validates every name and value and the total size.
    pub fn new(values: BTreeMap<String, String>) -> Result<Self> {
        check_names(&values.keys().cloned().collect::<Vec<_>>())?;
        for (name, value) in &values {
            if let Some(refusal) = value_refusal(value) {
                bail!("secret {name} cannot be injected: {refusal}");
            }
        }
        if values.values().map(String::len).sum::<usize>() > MAX_TOTAL_BYTES {
            bail!("the requested secrets exceed {MAX_TOTAL_BYTES} bytes together");
        }
        Ok(Self(values))
    }
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(String::as_str)
    }
    pub fn values(&self) -> impl Iterator<Item = &str> {
        self.0.values().map(String::as_str)
    }
}

impl Serialize for SecretEnv {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl std::fmt::Debug for SecretEnv {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_set().entries(self.names()).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_follow_buildrs_rule() {
        for ok in ["API_TOKEN", "_X", "OPENAI_API_KEY", &"A".repeat(64)] {
            assert_eq!(name_refusal(ok), None, "{ok}");
        }
        for bad in ["", "lower", "1ABC", "A-B", "A B", &"A".repeat(65), "PATH", "HOME", "LD_PRELOAD", "BASH_FUNC_x", "GIT_SSH_COMMAND", "BUILDR_X", "LC_ALL", "_"] {
            assert!(name_refusal(bad).is_some(), "{bad}");
        }
        assert!(check_names(&["A_KEY".into(), "A_KEY".into()]).is_err());
        assert!(check_names(&(0..33).map(|i| format!("K{i}")).collect::<Vec<_>>()).is_err());
        assert!(check_names(&(0..32).map(|i| format!("K{i}")).collect::<Vec<_>>()).is_ok());
    }

    #[test]
    fn values_are_bounded_and_never_shown() {
        let env = |value: &str| SecretEnv::new(BTreeMap::from([("API_TOKEN".into(), value.into())]));
        assert!(env("tiny7").is_err() && env("with\0nul-byte").is_err() && env(&"x".repeat(MAX_VALUE_BYTES + 1)).is_err());
        let error = env("tiny7").unwrap_err().to_string();
        assert!(error.contains("API_TOKEN") && !error.contains("tiny7"), "{error}");
        let total = SecretEnv::new((0..5).map(|i| (format!("K{i}"), "x".repeat(MAX_VALUE_BYTES))).collect());
        assert!(total.is_err(), "more than 64 KiB together");
        let ok = env("s3cret-value-123").unwrap();
        assert_eq!(serde_json::to_value(&ok).unwrap(), serde_json::json!({"API_TOKEN":"s3cret-value-123"}));
        assert_eq!(format!("{ok:?}"), r#"{"API_TOKEN"}"#);
    }
}
