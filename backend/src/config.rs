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
    pub owner: String,
    pub max_turns: usize,
    pub context_bytes: usize,
    pub secrets: Vec<String>,
}
fn optional(name: &str) -> Option<String> {
    env::var(name).ok().filter(|s| !s.trim().is_empty())
}
impl Config {
    pub fn from_env() -> Self {
        let buildr_api_key = optional("BUILDR_API_KEY");
        let openai_key = optional("OPENAI_API_KEY");
        let anthropic_key = optional("ANTHROPIC_API_KEY");
        let secrets = [&buildr_api_key, &openai_key, &anthropic_key]
            .into_iter()
            .filter_map(|s| s.clone())
            .collect();
        Self {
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
            owner: "owner".into(),
            max_turns: 40,
            context_bytes: 196_608,
            secrets,
        }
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
        if self.buildr_api_key.is_none() {
            missing.push("BUILDR_API_KEY".into());
        }
        if self.openai_key.is_none() && self.anthropic_key.is_none() {
            missing.push("OPENAI_API_KEY or ANTHROPIC_API_KEY".into());
        }
        missing
    }
}
