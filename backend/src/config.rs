use starkbot_agent::ProviderConfig;
use std::env;

#[derive(Clone)]
pub struct Config {
    pub database_url: Option<String>,
    pub buildr_base_url: String,
    pub buildr_api_key: Option<String>,
    pub openai_key: Option<String>,
    pub openai_base_url: String,
    pub anthropic_key: Option<String>,
    pub anthropic_base_url: String,
    pub public_url: String,
    pub google_client_id: Option<String>,
    pub google_client_secret: Option<String>,
    pub redis_url: Option<String>,
    pub encryption_key: Option<String>,
    pub secrets_encryption_key: Option<String>,
    pub secure_cookies: bool,
    pub max_turns: usize,
    pub context_bytes: usize,
    /// Wall-clock seconds one run may hold the deployment-wide scheduler lease.
    pub max_run_secs: usize,
    pub secrets: Vec<String>,
}
fn optional(name: &str) -> Option<String> {
    env::var(name).ok().filter(|s| !s.trim().is_empty())
}
/// Default model turns per run (`STARKBOT_MAX_TURNS`, 1..=`starkbot_agent::MAX_TURNS`).
pub const DEFAULT_MAX_TURNS: usize = 100;
/// Default context budget in bytes (`STARKBOT_CONTEXT_BYTES`, 4096..=`starkbot_agent::MAX_CONTEXT_BYTES`).
pub const DEFAULT_CONTEXT_BYTES: usize = 524_288;
/// Default wall-clock limit per run in seconds (`STARKBOT_MAX_RUN_SECS`, 60..=86400).
/// One run at a time holds the scheduler lease, so this bounds how long any project
/// can keep every other project's queued runs waiting.
pub const DEFAULT_MAX_RUN_SECS: usize = 3600;
/// A numeric setting: unset or blank means `default`; anything else must be an
/// integer within `range`, otherwise startup fails naming the variable.
pub fn bounded_setting(
    name: &str,
    value: Option<&str>,
    default: usize,
    range: std::ops::RangeInclusive<usize>,
) -> anyhow::Result<usize> {
    let Some(value) = value.map(str::trim).filter(|v| !v.is_empty()) else {
        return Ok(default);
    };
    value
        .parse::<usize>()
        .ok()
        .filter(|parsed| range.contains(parsed))
        .ok_or_else(|| {
            anyhow::anyhow!(
                "{name} must be an integer from {} to {}, got {value:?}",
                range.start(),
                range.end()
            )
        })
}
impl Config {
    /// Fails on invalid run-budget settings (`STARKBOT_MAX_TURNS`, `STARKBOT_CONTEXT_BYTES`,
    /// `STARKBOT_MAX_RUN_SECS`).
    pub fn from_env() -> anyhow::Result<Self> {
        let max_turns = bounded_setting(
            "STARKBOT_MAX_TURNS",
            optional("STARKBOT_MAX_TURNS").as_deref(),
            DEFAULT_MAX_TURNS,
            1..=starkbot_agent::MAX_TURNS,
        )?;
        let context_bytes = bounded_setting(
            "STARKBOT_CONTEXT_BYTES",
            optional("STARKBOT_CONTEXT_BYTES").as_deref(),
            DEFAULT_CONTEXT_BYTES,
            4096..=starkbot_agent::MAX_CONTEXT_BYTES,
        )?;
        let max_run_secs = bounded_setting(
            "STARKBOT_MAX_RUN_SECS",
            optional("STARKBOT_MAX_RUN_SECS").as_deref(),
            DEFAULT_MAX_RUN_SECS,
            60..=86_400,
        )?;
        let buildr_api_key = optional("BUILDR_API_KEY");
        let openai_key = optional("OPENAI_API_KEY");
        let anthropic_key = optional("ANTHROPIC_API_KEY");
        let google_client_secret = optional("GOOGLE_CLIENT_SECRET");
        let encryption_key = optional("INTEGRATION_ENCRYPTION_KEY");
        let secrets_encryption_key = optional("SECRET_STORE_ENCRYPTION_KEY");
        let secrets = [
            &buildr_api_key,
            &openai_key,
            &anthropic_key,
            &google_client_secret,
            &encryption_key,
            &secrets_encryption_key,
        ]
        .into_iter()
        .filter_map(|s| s.clone())
        .collect();
        let public_url = optional("PUBLIC_URL")
            .or_else(|| optional("RENDER_EXTERNAL_URL"))
            .unwrap_or_else(|| {
                format!(
                    "http://127.0.0.1:{}",
                    optional("PORT").unwrap_or_else(|| "8080".into())
                )
            });
        let secure_cookies = public_url.starts_with("https://");
        Ok(Self {
            database_url: optional("DATABASE_URL"),
            buildr_base_url: optional("BUILDR_BASE_URL")
                .unwrap_or_else(|| "https://buildr.space".into()),
            buildr_api_key,
            openai_key,
            anthropic_key,
            openai_base_url: optional("OPENAI_BASE_URL")
                .unwrap_or_else(|| "https://api.openai.com/v1".into()),
            anthropic_base_url: optional("ANTHROPIC_BASE_URL")
                .unwrap_or_else(|| "https://api.anthropic.com/v1".into()),
            public_url,
            google_client_id: optional("GOOGLE_CLIENT_ID"),
            google_client_secret,
            redis_url: optional("REDIS_URL"),
            encryption_key,
            secrets_encryption_key,
            secure_cookies,
            max_turns,
            context_bytes,
            max_run_secs,
            secrets,
        })
    }
    pub fn provider(&self, provider: &str, model: &str) -> anyhow::Result<ProviderConfig> {
        let (key, base) = match provider {
            "openai" => (&self.openai_key, &self.openai_base_url),
            "anthropic" => (&self.anthropic_key, &self.anthropic_base_url),
            _ => anyhow::bail!("unsupported provider; use openai or anthropic"),
        };
        Ok(ProviderConfig {
            provider: provider.into(),
            model: model.into(),
            api_key: key
                .clone()
                .ok_or_else(|| anyhow::anyhow!("{provider} API key is not configured"))?,
            base_url: base.clone(),
            max_output_tokens: 8192,
        })
    }
    pub fn missing(&self) -> Vec<String> {
        let mut missing = vec![];
        if self.database_url.is_none() {
            missing.push("DATABASE_URL".into());
        }
        if self.google_client_id.is_none() || self.google_client_secret.is_none() {
            missing.push("GOOGLE_CLIENT_ID and GOOGLE_CLIENT_SECRET".into());
        }
        missing
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_budget_settings_default_parse_and_reject_out_of_range_values() {
        let turns = |value| bounded_setting("STARKBOT_MAX_TURNS", value, DEFAULT_MAX_TURNS, 1..=starkbot_agent::MAX_TURNS);
        let bytes = |value| bounded_setting("STARKBOT_CONTEXT_BYTES", value, DEFAULT_CONTEXT_BYTES, 4096..=starkbot_agent::MAX_CONTEXT_BYTES);
        assert_eq!(turns(None).unwrap(), 100);
        assert_eq!(turns(Some("  ")).unwrap(), 100);
        assert_eq!(turns(Some("1")).unwrap(), 1);
        assert_eq!(turns(Some(" 128 ")).unwrap(), 128);
        assert_eq!(bytes(None).unwrap(), 524_288);
        assert_eq!(bytes(Some("4096")).unwrap(), 4096);
        assert_eq!(bytes(Some("4194304")).unwrap(), 4_194_304);
        for bad in ["0", "129", "-1", "forty", "1e2", "100.0"] {
            let error = turns(Some(bad)).unwrap_err().to_string();
            assert_eq!(error, format!("STARKBOT_MAX_TURNS must be an integer from 1 to 128, got {bad:?}"));
        }
        for bad in ["4095", "4194305", "512k"] {
            let error = bytes(Some(bad)).unwrap_err().to_string();
            assert!(error.starts_with("STARKBOT_CONTEXT_BYTES must be an integer from 4096 to 4194304"), "{error}");
        }
        let run_secs = |value| bounded_setting("STARKBOT_MAX_RUN_SECS", value, DEFAULT_MAX_RUN_SECS, 60..=86_400);
        assert_eq!(run_secs(None).unwrap(), 3600);
        assert_eq!(run_secs(Some("60")).unwrap(), 60);
        assert_eq!(run_secs(Some("86400")).unwrap(), 86_400);
        for bad in ["0", "59", "86401", "1h"] {
            let error = run_secs(Some(bad)).unwrap_err().to_string();
            assert!(error.starts_with("STARKBOT_MAX_RUN_SECS must be an integer from 60 to 86400"), "{error}");
        }
    }
}
