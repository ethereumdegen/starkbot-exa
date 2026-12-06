//! Curated tool-capable model choices (not an account-specific entitlement list), plus
//! the connected ChatGPT plan's own model list.
use serde::Serialize;

pub const DEFAULT_PROVIDER: &str = "openai";
pub const DEFAULT_MODEL: &str = "gpt-6-luna";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, utoipa::ToSchema)]
pub struct ModelChoice {
    pub id: String,
    pub name: String,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct ModelProvider {
    /// `openai`, `anthropic` (API keys) or `chatgpt` (the ChatGPT plan).
    pub id: &'static str,
    pub name: &'static str,
    /// A usable live instance connection exists. Model access is account-dependent.
    pub configured: bool,
    pub models: Vec<ModelChoice>,
    /// Why the provider cannot be used or listed right now (ChatGPT plan only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct ModelCatalog {
    pub default_provider: String,
    pub default_model: String,
    pub providers: Vec<ModelProvider>,
}

/// The ChatGPT plan's catalog entry (always listed; not configured without a usable
/// connection offering models).
pub struct PlanModels {
    /// Connected, not waiting for re-connection, and offering at least one model.
    pub configured: bool,
    /// From OpenAI's models endpoint for the connected account (`visibility: "list"`, in
    /// the server's order), or the last list seen when it cannot be fetched now.
    pub models: Vec<ModelChoice>,
    /// Why it cannot be used (not connected, needs re-connection, no models) or listed now.
    pub notice: Option<String>,
}

// https://developers.openai.com/api/docs/models
const OPENAI_MODELS: [(&str, &str); 3] =
    [(DEFAULT_MODEL, "GPT-6 Luna"), ("gpt-6.2-sol", "GPT-6.2 Sol"), ("gpt-6.2-astra", "GPT-6.2 Astra")];

// https://platform.claude.com/docs/en/models/overview
const ANTHROPIC_MODELS: [(&str, &str); 3] = [
    ("claude-sonnet-5-5", "Claude Sonnet 5.5"),
    ("claude-opus-5-5", "Claude Opus 5.5"),
    ("claude-haiku-5-5", "Claude Haiku 5.5"),
];

fn choices(models: &[(&str, &str)]) -> Vec<ModelChoice> {
    models.iter().map(|(id, name)| ModelChoice { id: (*id).into(), name: (*name).into() }).collect()
}

/// The catalog. A usable ChatGPT plan connection with at least one model is the default
/// (listed first); otherwise the default is OpenAI's curated default model. The plan is
/// always listed, so a session pinned to it shows why it cannot run.
pub fn catalog(openai_configured: bool, anthropic_configured: bool, chatgpt: PlanModels) -> ModelCatalog {
    let mut providers = Vec::with_capacity(3);
    let mut default = (DEFAULT_PROVIDER.to_owned(), DEFAULT_MODEL.to_owned());
    if let Some(first) = chatgpt.models.first().filter(|_| chatgpt.configured) {
        default = (crate::chatgpt::KIND.into(), first.id.clone());
    }
    providers.push(ModelProvider {
        id: crate::chatgpt::KIND,
        name: "ChatGPT plan",
        configured: chatgpt.configured,
        models: chatgpt.models,
        notice: chatgpt.notice,
    });
    providers.push(ModelProvider {
        id: DEFAULT_PROVIDER,
        name: "OpenAI",
        configured: openai_configured,
        models: choices(&OPENAI_MODELS),
        notice: None,
    });
    providers.push(ModelProvider {
        id: "anthropic",
        name: "Anthropic",
        configured: anthropic_configured,
        models: choices(&ANTHROPIC_MODELS),
        notice: None,
    });
    ModelCatalog { default_provider: default.0, default_model: default.1, providers }
}
