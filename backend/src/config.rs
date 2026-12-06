use starkbot_agent::ProviderConfig;
use std::path::PathBuf;

/// Process configuration (SINGLE_TENANT_PLAN.md, "Required configuration").
#[derive(Clone, Debug)]
pub struct Config {
    /// Exact external origin (`PUBLIC_URL`, falling back to Render's `RENDER_EXTERNAL_URL`),
    /// without a trailing slash. Required: cookies, CSRF origin checks and links use it.
    pub public_url: Option<String>,
    /// futureauth project secret (`vx_sec_…`) used to deliver sign-in codes. Required.
    pub futureauth_secret_key: Option<String>,
    pub futureauth_api_url: String,
    pub futureauth_project_name: String,
    /// Lowercased emails that are admins (`ADMIN_EMAILS`, comma-separated). Required.
    pub admin_emails: Vec<String>,
    /// Lowercased domains whose users may join as members without an invitation.
    pub allowed_email_domains: Vec<String>,
    /// Database, keys and backups (`DATA_DIR`; `./data` when unset).
    pub data_dir: PathBuf,
    pub buildr_base_url: String,
    pub buildr_api_key: Option<String>,
    pub openai_key: Option<String>,
    pub openai_base_url: String,
    pub anthropic_key: Option<String>,
    pub anthropic_base_url: String,
    /// OpenAI's OAuth issuer for the ChatGPT plan connection (`https://auth.openai.com`).
    /// `OPENAI_AUTH_BASE_URL` may only replace it with an HTTP loopback origin (local
    /// stubs for testing); anything else is refused at startup.
    pub openai_auth_base_url: String,
    /// The Responses API base used with the ChatGPT plan (`https://api.openai.com/v1`).
    /// Only a loopback `OPENAI_BASE_URL` (local stubs) replaces it; plan usage is defined
    /// for OpenAI's public endpoint only.
    pub chatgpt_api_base_url: String,
    /// Run-scoped: the pinned ChatGPT plan connection `(id, version)` whose access token
    /// the run uses ([`crate::chatgpt::provider`]). `None` on the instance configuration.
    pub chatgpt_connection: Option<(uuid::Uuid, i64)>,
    /// `INTEGRATION_ENCRYPTION_KEY`: environment, else generated into `keys.json`.
    pub encryption_key: String,
    /// `SECRET_STORE_ENCRYPTION_KEY`: environment, else generated into `keys.json`.
    pub secrets_encryption_key: String,
    pub secure_cookies: bool,
    pub max_turns: usize,
    pub context_bytes: usize,
    /// Wall-clock seconds one run may hold the deployment-wide scheduler lease.
    pub max_run_secs: usize,
    /// Values redacted from traces and errors.
    pub secrets: Vec<String>,
    /// Secrets Store `(name, value)` pairs redacted as `[redacted:NAME]`; filled per bot
    /// at run start or request time ([`crate::secret_use::bot_values`]), empty here.
    pub named_secrets: Vec<(String, String)>,
    /// `TRUST_PROXY_HEADERS=N` (N trusted proxies append to `X-Forwarded-For`): the client
    /// IP for rate limits is the Nth entry from the right (`1`/`true`: the rightmost).
    /// `0`/unset: the peer. Ignored when [`Self::client_ip_header`] is set.
    pub trusted_proxy_hops: usize,
    /// `CLIENT_IP_HEADER` (lowercased header name, e.g. `cf-connecting-ip` on Render, whose
    /// Cloudflare edge sets it and refuses a client-sent one): the client IP for rate
    /// limits is that header's value when it parses as an IP, else the peer. Takes
    /// precedence over `TRUST_PROXY_HEADERS`.
    pub client_ip_header: Option<String>,
}
/// Default model turns per run (`STARKBOT_MAX_TURNS`, 1..=`starkbot_agent::MAX_TURNS`).
pub const DEFAULT_MAX_TURNS: usize = 100;
/// Default context budget in bytes (`STARKBOT_CONTEXT_BYTES`, 4096..=`starkbot_agent::MAX_CONTEXT_BYTES`).
pub const DEFAULT_CONTEXT_BYTES: usize = 524_288;
/// Default wall-clock limit per run in seconds (`STARKBOT_MAX_RUN_SECS`, 60..=86400).
/// One run at a time holds the scheduler lease, so this bounds how long any bot can keep
/// every other bot's queued runs waiting.
pub const DEFAULT_MAX_RUN_SECS: usize = 3600;
pub const DEFAULT_DATA_DIR: &str = "./data";
pub const DEFAULT_FUTUREAUTH_API_URL: &str = "https://future-auth.com";
pub const DEFAULT_FUTUREAUTH_PROJECT_NAME: &str = "starkbot-exa";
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
fn list(value: Option<String>, normalize: impl Fn(&str) -> String) -> Vec<String> {
    let mut items: Vec<String> = value
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(normalize)
        .collect();
    items.sort();
    items.dedup();
    items
}
/// The exact origin of an absolute http(s) URL, failing on anything else.
fn origin(name: &str, value: &str) -> anyhow::Result<String> {
    let url = reqwest::Url::parse(value).map_err(|_| anyhow::anyhow!("{name} must be an absolute URL, got {value:?}"))?;
    anyhow::ensure!(
        matches!(url.scheme(), "http" | "https") && url.host_str().is_some() && url.username().is_empty() && url.password().is_none(),
        "{name} must be an http(s) origin, got {value:?}"
    );
    Ok(url.origin().ascii_serialization())
}
/// An `http://127.0.0.1…`/`http://localhost…`/`http://[::1]…` URL without credentials,
/// query or fragment: a local stub, never a production destination.
fn is_loopback_http(value: &str) -> bool {
    reqwest::Url::parse(value).is_ok_and(|url| {
        url.scheme() == "http"
            && matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
    })
}
/// The ChatGPT plan issuer override: its production value, or a loopback origin (stubs).
fn loopback_override(name: &str, value: &str) -> anyhow::Result<String> {
    let value = value.trim_end_matches('/');
    if value == crate::chatgpt::ISSUER {
        return Ok(value.into());
    }
    anyhow::ensure!(
        is_loopback_http(value) && reqwest::Url::parse(value).is_ok_and(|url| url.path() == "/"),
        "{name} may only be {} or an http loopback origin for local stubs, got {value:?}",
        crate::chatgpt::ISSUER
    );
    Ok(value.into())
}
impl Config {
    /// Reads the environment and resolves the encryption keys (generating
    /// `${DATA_DIR}/keys.json` when needed). Fails on invalid values, naming the variable.
    pub fn from_env() -> anyhow::Result<Self> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }
    /// [`Config::from_env`] over an arbitrary variable source.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> anyhow::Result<Self> {
        let optional = |name: &str| lookup(name).filter(|s| !s.trim().is_empty());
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
        let public_url = match optional("PUBLIC_URL") {
            Some(value) => Some(origin("PUBLIC_URL", value.trim())?),
            None => optional("RENDER_EXTERNAL_URL")
                .map(|value| origin("RENDER_EXTERNAL_URL", value.trim()))
                .transpose()?,
        };
        let futureauth_api_url = optional("FUTUREAUTH_API_URL")
            .map(|value| value.trim().trim_end_matches('/').to_owned())
            .unwrap_or_else(|| DEFAULT_FUTUREAUTH_API_URL.into());
        origin("FUTUREAUTH_API_URL", &futureauth_api_url)?;
        let admin_emails = list(optional("ADMIN_EMAILS"), str::to_lowercase);
        if let Some(bad) = admin_emails.iter().find(|email| crate::auth::normalize_email(email).is_none()) {
            anyhow::bail!("ADMIN_EMAILS contains an invalid email address: {bad:?}");
        }
        let allowed_email_domains = list(optional("ALLOWED_EMAIL_DOMAINS"), |domain| {
            domain.trim_start_matches('@').to_lowercase()
        });
        if let Some(bad) = allowed_email_domains
            .iter()
            .find(|domain| domain.is_empty() || domain.contains('@') || !domain.contains('.'))
        {
            anyhow::bail!("ALLOWED_EMAIL_DOMAINS contains an invalid domain: {bad:?}");
        }
        let data_dir = PathBuf::from(optional("DATA_DIR").unwrap_or_else(|| DEFAULT_DATA_DIR.into()));
        let keys = crate::keys::load(
            &data_dir,
            optional("INTEGRATION_ENCRYPTION_KEY"),
            optional("SECRET_STORE_ENCRYPTION_KEY"),
        )?;
        let buildr_api_key = optional("BUILDR_API_KEY");
        let openai_key = optional("OPENAI_API_KEY");
        let anthropic_key = optional("ANTHROPIC_API_KEY");
        let futureauth_secret_key = optional("FUTUREAUTH_SECRET_KEY");
        let secrets = [&buildr_api_key, &openai_key, &anthropic_key, &futureauth_secret_key]
            .into_iter()
            .filter_map(|s| s.clone())
            .chain([keys.integration.clone(), keys.secret_store.clone()])
            .collect();
        let secure_cookies = public_url.as_deref().is_some_and(|url| url.starts_with("https://"));
        Ok(Self {
            public_url,
            futureauth_secret_key,
            futureauth_api_url,
            futureauth_project_name: optional("FUTUREAUTH_PROJECT_NAME")
                .unwrap_or_else(|| DEFAULT_FUTUREAUTH_PROJECT_NAME.into()),
            admin_emails,
            allowed_email_domains,
            data_dir,
            buildr_base_url: optional("BUILDR_BASE_URL")
                .unwrap_or_else(|| "https://buildr.space".into()),
            buildr_api_key,
            openai_key,
            anthropic_key,
            openai_base_url: optional("OPENAI_BASE_URL")
                .unwrap_or_else(|| "https://api.openai.com/v1".into()),
            anthropic_base_url: optional("ANTHROPIC_BASE_URL")
                .unwrap_or_else(|| "https://api.anthropic.com/v1".into()),
            openai_auth_base_url: match optional("OPENAI_AUTH_BASE_URL") {
                Some(value) => loopback_override("OPENAI_AUTH_BASE_URL", value.trim())?,
                None => crate::chatgpt::ISSUER.into(),
            },
            chatgpt_api_base_url: optional("OPENAI_BASE_URL")
                .map(|value| value.trim().trim_end_matches('/').to_owned())
                .filter(|value| is_loopback_http(value))
                .unwrap_or_else(|| crate::chatgpt::RESOURCE.into()),
            chatgpt_connection: None,
            encryption_key: keys.integration,
            secrets_encryption_key: keys.secret_store,
            secure_cookies,
            max_turns,
            context_bytes,
            max_run_secs,
            secrets,
            named_secrets: Vec::new(),
            trusted_proxy_hops: match optional("TRUST_PROXY_HEADERS").as_deref() {
                None | Some("0" | "false") => 0,
                Some("true") => 1,
                Some(value) => value
                    .parse::<usize>()
                    .ok()
                    .filter(|hops| (1..=8).contains(hops))
                    .ok_or_else(|| anyhow::anyhow!("TRUST_PROXY_HEADERS must be 0-8 (trusted proxy hops), true or false"))?,
            },
            client_ip_header: optional("CLIENT_IP_HEADER")
                .map(|value| {
                    let name = value.trim().to_ascii_lowercase();
                    axum::http::HeaderName::from_bytes(name.as_bytes())
                        .map(|_| name)
                        .map_err(|_| anyhow::anyhow!("CLIENT_IP_HEADER must be an HTTP header name, such as cf-connecting-ip"))
                })
                .transpose()?,
        })
    }
    /// The API-key provider configuration (`openai`, `anthropic`); the ChatGPT plan is
    /// built by [`crate::chatgpt::provider`].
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
            bearer: None,
            base_url: base.clone(),
            max_output_tokens: 8192,
        })
    }
    /// Required settings that are not configured.
    pub fn missing(&self) -> Vec<String> {
        let mut missing = vec![];
        if self.public_url.is_none() {
            missing.push("PUBLIC_URL".into());
        }
        if self.futureauth_secret_key.is_none() {
            missing.push("FUTUREAUTH_SECRET_KEY".into());
        }
        if self.admin_emails.is_empty() {
            missing.push("ADMIN_EMAILS".into());
        }
        missing
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::tests::TempDir;
    use std::collections::HashMap;

    fn config(dir: &TempDir, vars: &[(&str, &str)]) -> anyhow::Result<Config> {
        let mut map: HashMap<String, String> =
            vars.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        map.entry("DATA_DIR".into()).or_insert_with(|| dir.0.display().to_string());
        Config::from_lookup(|name| map.get(name).cloned())
    }

    #[test]
    fn missing_reports_exactly_the_required_settings() {
        let dir = TempDir::new();
        let empty = config(&dir, &[]).unwrap();
        assert_eq!(empty.missing(), vec!["PUBLIC_URL", "FUTUREAUTH_SECRET_KEY", "ADMIN_EMAILS"]);
        let complete = config(&dir, &[
            ("PUBLIC_URL", "https://bot.example.com/"),
            ("FUTUREAUTH_SECRET_KEY", "vx_sec_test"),
            ("ADMIN_EMAILS", " Ada@Example.com ,bob@example.com,"),
            ("ALLOWED_EMAIL_DOMAINS", "@Example.org, example.net"),
        ])
        .unwrap();
        assert!(complete.missing().is_empty());
        assert_eq!(complete.public_url.as_deref(), Some("https://bot.example.com"));
        assert!(complete.secure_cookies);
        assert_eq!(complete.admin_emails, vec!["ada@example.com", "bob@example.com"]);
        assert_eq!(complete.allowed_email_domains, vec!["example.net", "example.org"]);
        assert_eq!(complete.futureauth_api_url, DEFAULT_FUTUREAUTH_API_URL);
        assert_eq!(complete.futureauth_project_name, DEFAULT_FUTUREAUTH_PROJECT_NAME);
        assert!(complete.secrets.contains(&"vx_sec_test".to_owned()));
        assert!(complete.secrets.contains(&complete.encryption_key));
        let render = config(&dir, &[("RENDER_EXTERNAL_URL", "https://starkbot.onrender.com")]).unwrap();
        assert_eq!(render.public_url.as_deref(), Some("https://starkbot.onrender.com"));
    }

    #[test]
    fn invalid_values_fail_naming_the_variable() {
        let dir = TempDir::new();
        for (name, value) in [
            ("PUBLIC_URL", "starkbot.example.com"),
            ("ADMIN_EMAILS", "not-an-email"),
            ("ALLOWED_EMAIL_DOMAINS", "localhost"),
            ("FUTUREAUTH_API_URL", "ftp://auth.example.com"),
        ] {
            let error = config(&dir, &[(name, value)]).unwrap_err().to_string();
            assert!(error.contains(name), "{error}");
        }
    }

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

    #[test]
    fn chatgpt_plan_endpoints_are_openai_unless_a_loopback_stub_is_configured() {
        let dir = TempDir::new();
        let production = config(&dir, &[("OPENAI_BASE_URL", "https://proxy.example.com/v1")]).unwrap();
        assert_eq!(production.openai_auth_base_url, "https://auth.openai.com");
        assert_eq!(production.chatgpt_api_base_url, "https://api.openai.com/v1", "plan usage never goes to another host");
        let stubbed = config(&dir, &[("OPENAI_AUTH_BASE_URL", "http://127.0.0.1:4010/"), ("OPENAI_BASE_URL", "http://127.0.0.1:4010/v1/")]).unwrap();
        assert_eq!((stubbed.openai_auth_base_url.as_str(), stubbed.chatgpt_api_base_url.as_str()), ("http://127.0.0.1:4010", "http://127.0.0.1:4010/v1"));
        for bad in ["https://auth.example.com", "http://10.0.0.5:4010", "http://127.0.0.1:4010/path"] {
            let error = config(&dir, &[("OPENAI_AUTH_BASE_URL", bad)]).unwrap_err().to_string();
            assert!(error.contains("OPENAI_AUTH_BASE_URL"), "{error}");
        }
    }
}
