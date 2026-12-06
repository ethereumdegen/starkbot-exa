//! Curated tool-capable model choices, not an account-specific entitlement list.
use serde::Serialize;

pub const DEFAULT_PROVIDER: &str = "openai";
pub const DEFAULT_MODEL: &str = "gpt-6-luna";

#[derive(Serialize, utoipa::ToSchema)]
pub struct ModelChoice {
    pub id: &'static str,
    pub name: &'static str,
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct ModelProvider {
    pub id: &'static str,
    pub name: &'static str,
    /// An active saved project integration exists. Model access is account-dependent.
    pub configured: bool,
    pub models: &'static [ModelChoice],
}

#[derive(Serialize, utoipa::ToSchema)]
pub struct ModelCatalog {
    pub default_provider: &'static str,
    pub default_model: &'static str,
    pub providers: [ModelProvider; 2],
}

// https://developers.openai.com/api/docs/models
const OPENAI_MODELS: [ModelChoice; 3] = [
    ModelChoice {
        id: DEFAULT_MODEL,
        name: "GPT-6 Luna",
    },
    ModelChoice {
        id: "gpt-6.2-sol",
        name: "GPT-6.2 Sol",
    },
    ModelChoice {
        id: "gpt-6.2-astra",
        name: "GPT-6.2 Astra",
    },
];

// https://platform.claude.com/docs/en/models/overview
const ANTHROPIC_MODELS: [ModelChoice; 3] = [
    ModelChoice {
        id: "claude-sonnet-5-5",
        name: "Claude Sonnet 5.5",
    },
    ModelChoice {
        id: "claude-opus-5-5",
        name: "Claude Opus 5.5",
    },
    ModelChoice {
        id: "claude-haiku-5-5",
        name: "Claude Haiku 5.5",
    },
];

pub fn catalog(openai_configured: bool, anthropic_configured: bool) -> ModelCatalog {
    ModelCatalog {
        default_provider: DEFAULT_PROVIDER,
        default_model: DEFAULT_MODEL,
        providers: [
            ModelProvider {
                id: DEFAULT_PROVIDER,
                name: "OpenAI",
                configured: openai_configured,
                models: &OPENAI_MODELS,
            },
            ModelProvider {
                id: "anthropic",
                name: "Anthropic",
                configured: anthropic_configured,
                models: &ANTHROPIC_MODELS,
            },
        ],
    }
}
