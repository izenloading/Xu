//! Offline chat models from the pi release pinned in scripts/sync-pi-catalog.mjs.

use std::sync::OnceLock;

use super::{Api, Fault, ModelConfig, Outcome};
use serde::Deserialize;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Builtin {
    pub id: String,
    pub api: Api,
    pub base_url: String,
    pub preferred: String,
    pub api_key: bool,
    pub oauth: bool,
    pub models: Vec<ModelConfig>,
}

impl Builtin {
    pub fn model(&self, id: &str) -> Option<&ModelConfig> {
        self.models.iter().find(|m| m.id == id)
    }
}

pub(super) fn catalog() -> Outcome<&'static [Builtin]> {
    static CATALOG: OnceLock<Result<Vec<Builtin>, serde_json::Error>> = OnceLock::new();
    CATALOG
        .get_or_init(|| serde_json::from_str(include_str!("../catalog.json")))
        .as_deref()
        .map_err(|e| Fault::failed(format!("invalid built-in model catalog: {e}")))
}

pub(super) const LOCAL: &[(&str, &str)] = &[
    ("local", "http://127.0.0.1:11234/v1"),
    ("ollama", "http://127.0.0.1:11434/v1"),
    ("lmstudio", "http://127.0.0.1:1234/v1"),
];

pub(super) fn local_url(provider: &str) -> Option<&'static str> {
    LOCAL.iter().find_map(|(name, url)| (*name == provider).then_some(*url))
}

/// In resolution order. Never synthesize key names for user-created providers.
pub(super) fn key_variables(provider: &str) -> &'static [&'static str] {
    match provider {
        "amazon-bedrock" => &["AWS_BEARER_TOKEN_BEDROCK"],
        "ant-ling" => &["ANT_LING_API_KEY"],
        "anthropic" => &["ANTHROPIC_AUTH_TOKEN", "ANTHROPIC_OAUTH_TOKEN", "ANTHROPIC_API_KEY"],
        "openai" => &["OPENAI_API_KEY"],
        "azure" => &["AZURE_OPENAI_API_KEY"],
        "radius" => &["RADIUS_API_KEY"],
        "nvidia" => &["NVIDIA_API_KEY"],
        "deepseek" => &["DEEPSEEK_API_KEY"],
        "google" => &["GEMINI_API_KEY", "GOOGLE_API_KEY"],
        "google-vertex" => &["GOOGLE_CLOUD_API_KEY"],
        "github-copilot" => &["COPILOT_GITHUB_TOKEN"],
        "openrouter" => &["OPENROUTER_API_KEY"],
        "vercel-ai-gateway" => &["AI_GATEWAY_API_KEY"],
        "xai" => &["XAI_API_KEY"],
        "groq" => &["GROQ_API_KEY"],
        "cerebras" => &["CEREBRAS_API_KEY"],
        "zai" => &["ZAI_API_KEY"],
        "zai-coding-cn" => &["ZAI_CODING_CN_API_KEY"],
        "mistral" => &["MISTRAL_API_KEY"],
        "minimax" => &["MINIMAX_API_KEY"],
        "minimax-cn" => &["MINIMAX_CN_API_KEY"],
        "moonshotai" | "moonshotai-cn" => &["MOONSHOT_API_KEY"],
        "huggingface" => &["HF_TOKEN"],
        "fireworks" => &["FIREWORKS_API_KEY"],
        "together" => &["TOGETHER_API_KEY"],
        "baseten" => &["BASETEN_API_KEY"],
        "opencode" | "opencode-go" => &["OPENCODE_API_KEY"],
        "kimi-coding" => &["KIMI_API_KEY"],
        "meta" => &["META_API_KEY"],
        "cloudflare-workers-ai" | "cloudflare-ai-gateway" => &["CLOUDFLARE_API_KEY"],
        "qwen-token-plan" => &["QWEN_TOKEN_PLAN_TEAM_API_KEY", "QWEN_TOKEN_PLAN_API_KEY"],
        "qwen-token-plan-cn" => &["QWEN_TOKEN_PLAN_TEAM_CN_API_KEY", "QWEN_TOKEN_PLAN_CN_API_KEY"],
        "qwen-token-plan-individual" => {
            &["QWEN_TOKEN_PLAN_INDIVIDUAL_API_KEY", "QWEN_TOKEN_PLAN_API_KEY"]
        },
        "qwen-token-plan-individual-cn" => {
            &["QWEN_TOKEN_PLAN_INDIVIDUAL_CN_API_KEY", "QWEN_TOKEN_PLAN_CN_API_KEY"]
        },
        "xiaomi" => &["XIAOMI_API_KEY"],
        "xiaomi-token-plan-cn" => &["XIAOMI_TOKEN_PLAN_CN_API_KEY"],
        "xiaomi-token-plan-ams" => &["XIAOMI_TOKEN_PLAN_AMS_API_KEY"],
        "xiaomi-token-plan-sgp" => &["XIAOMI_TOKEN_PLAN_SGP_API_KEY"],
        _ => &[],
    }
}

pub(super) const OTHER_VARIABLES: &[&str] = &[
    "XU_GOOGLE_CLIENT_ID",
    "XU_GOOGLE_CLIENT_SECRET",
    "XAYA_GOOGLE_CLIENT_ID",
    "XAYA_GOOGLE_CLIENT_SECRET",
    "AZURE_OPENAI_BASE_URL",
    "AZURE_OPENAI_RESOURCE_NAME",
    "AZURE_OPENAI_DEPLOYMENT_NAME_MAP",
    "AZURE_OPENAI_API_VERSION",
    "CLOUDFLARE_ACCOUNT_ID",
    "CLOUDFLARE_GATEWAY_ID",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AWS_PROFILE",
    "AWS_REGION",
    "AWS_DEFAULT_REGION",
    "AWS_CONFIG_FILE",
    "AWS_ROLE_ARN",
    "AWS_ROLE_SESSION_NAME",
    "AWS_BEDROCK_SKIP_AUTH",
    "AWS_BEDROCK_FORCE_CACHE",
    "AWS_WEB_IDENTITY_TOKEN_FILE",
    "AWS_CONTAINER_CREDENTIALS_FULL_URI",
    "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
    "AWS_CONTAINER_AUTHORIZATION_TOKEN",
    "AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE",
    "AWS_SHARED_CREDENTIALS_FILE",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "GOOGLE_CLOUD_PROJECT",
    "GCLOUD_PROJECT",
    "GOOGLE_CLOUD_LOCATION",
    "ANTHROPIC_FEDERATION_RULE_ID",
    "ANTHROPIC_ORGANIZATION_ID",
    "ANTHROPIC_IDENTITY_TOKEN_FILE",
    "ANTHROPIC_SERVICE_ACCOUNT_ID",
    "ANTHROPIC_WORKSPACE_ID",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_cloud_defaults_exist_and_support_authentication() {
        let providers = catalog().unwrap();
        assert_eq!(providers.len(), 43);
        assert_eq!(providers.iter().map(|p| p.models.len()).sum::<usize>(), 1693);
        for provider in providers {
            assert!(provider.model(&provider.preferred).is_some(), "{}", provider.id);
            assert_eq!(
                !key_variables(&provider.id).is_empty(),
                provider.api_key,
                "{}",
                provider.id
            );
            assert!(provider.api_key || provider.oauth);
            for model in &provider.models {
                assert!(model.max_output.is_some_and(|n| n > 0), "{}", model.id);
                assert!(model.context_window.is_some_and(|n| n > 0), "{}", model.id);
            }
        }
    }
}
