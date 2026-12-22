//! OpenAI-compatible APIs disagree about supported request fields. Explicit model
//! capabilities take precedence over provider and endpoint defaults.

use super::{Model, Request, Thinking, ThinkingStyle};
use serde_json::{Value, json};

pub(super) fn long_cache(model: &Model, default: bool) -> bool {
    std::env::var("PI_CACHE_RETENTION").as_deref() == Ok("long")
        && model.supports("supportsLongCacheRetention", default)
}

pub(super) fn sample(body: &mut Value, model: &Model, level: Thinking) {
    for (name, value) in
        model.sampling.iter().chain(model.level_sampling.get(level.name()).into_iter().flatten())
    {
        body[name] = value.clone();
    }
}

pub(super) fn budget(level: Thinking, max_output: u64) -> u64 {
    let requested = match level {
        Thinking::Off => 0,
        Thinking::Minimal => 1024,
        Thinking::Low => 2048,
        Thinking::Medium => 8192,
        Thinking::High | Thinking::Xhigh | Thinking::Max => 16384,
    };
    requested.min(max_output.saturating_sub(1024))
}

fn template(fields: Option<&Value>, enabled: bool, effort: Option<&str>, budget: u64) -> Value {
    let mut result = json!({});
    for (key, value) in fields.and_then(Value::as_object).into_iter().flatten() {
        if !enabled && value["omitWhenOff"] == true {
            continue;
        }
        result[key] = match value["$var"].as_str() {
            Some("thinking.enabled") => enabled.into(),
            Some("thinking.effort") => {
                if let Some(v) = effort {
                    v.into()
                } else {
                    continue;
                }
            },
            Some("thinking.budget") if enabled => budget.into(),
            Some(_) => continue,
            None => value.clone(),
        };
    }
    result
}

pub(super) fn detect(model: &Model) -> &str {
    let host = reqwest::Url::parse(&model.base_url)
        .ok()
        .and_then(|url| url.host_str().map(String::from))
        .unwrap_or_default();
    match host.as_str() {
        "api.deepseek.com" => "deepseek",
        "openrouter.ai" => "openrouter",
        "api.z.ai" | "open.bigmodel.cn" => "zai",
        "api.moonshot.ai" | "api.moonshot.cn" => "moonshotai",
        "api.together.xyz" | "api.together.ai" => "together",
        "api.openai.com" => "openai",
        "api.x.ai" => "xai",
        "integrate.api.nvidia.com" => "nvidia",
        "api.ant-ling.com" => "ant-ling",
        "api.cloudflare.com" => "cloudflare-workers-ai",
        "gateway.ai.cloudflare.com" => "cloudflare-ai-gateway",
        "api.cerebras.ai" => "cerebras",
        "llm.chutes.ai" | "api.chutes.ai" => "chutes",
        "opencode.ai" => "opencode",
        _ => &model.provider,
    }
}

pub(super) fn chat_options(body: &mut Value, model: &Model, request: &Request<'_>) {
    let option = |name: &str| model.compat.get(name).and_then(Value::as_str);
    let provider = detect(model);
    let local = matches!(provider, "local" | "ollama" | "lmstudio");
    let legacy = local
        || matches!(
            provider,
            "deepseek"
                | "moonshotai"
                | "moonshotai-cn"
                | "zai"
                | "zai-coding-cn"
                | "together"
                | "nvidia"
                | "ant-ling"
                | "cloudflare-ai-gateway"
                | "chutes"
        );
    let standard = !legacy
        && !matches!(
            provider,
            "cerebras" | "xai" | "opencode" | "opencode-go" | "cloudflare-workers-ai"
        );
    if model.supports("supportsStore", standard) {
        body["store"] = false.into();
    }
    if model.supports("supportsUsageInStreaming", true) {
        body["stream_options"] = json!({"include_usage":true});
    }
    let limit = match option("maxTokensField") {
        Some("max_tokens") => "max_tokens",
        Some("max_completion_tokens") => "max_completion_tokens",
        _ if legacy => "max_tokens",
        _ => "max_completion_tokens",
    };
    body[limit] = request.max_output.into();
    if model.supports("zaiToolStream", false) && body["tools"].is_array() {
        body["tool_stream"] = true.into();
    }
    if let Some(priority) = model.compat.get("vllmPriority") {
        body["priority"] = priority.clone();
    }
    if let Some(routing) = model.compat.get("openRouterRouting") {
        body["provider"] = routing.clone();
    }
    if let Some(routing) = model.compat.get("vercelGatewayRouting") {
        body["providerOptions"] = json!({"gateway":routing});
    }
    let long = long_cache(model, provider == "openai");
    if option("promptCacheKeyMode") == Some("enabled")
        || (provider == "openai" || long) && option("promptCacheKeyMode") != Some("disabled")
    {
        body["prompt_cache_key"] = request.session.into();
    }
    if long && option("cacheControlFormat") != Some("anthropic") {
        body["prompt_cache_retention"] = "24h".into();
    }
    let level = request.thinking;
    let enabled = level != Thinking::Off;
    if model.thinking == ThinkingStyle::Template {
        body["chat_template_kwargs"] = json!({"enable_thinking":enabled});
    } else if model.thinking == ThinkingStyle::Effort {
        let format = option("thinkingFormat").unwrap_or(match provider {
            "deepseek" | "ant-ling" => "deepseek",
            "zai" | "zai-coding-cn" => "zai",
            "openrouter" => "openrouter",
            "together" => "together",
            _ => "openai",
        });
        let default_effort = !matches!(
            provider,
            "xai"
                | "moonshotai"
                | "moonshotai-cn"
                | "zai"
                | "zai-coding-cn"
                | "together"
                | "cloudflare-ai-gateway"
                | "nvidia"
                | "ant-ling"
        );
        let effort = model.level(level, enabled.then_some(level.name()));
        let budget = budget(level, request.max_output);
        match format {
            "deepseek" | "ant-ling" | "zai" => {
                body["thinking"] = json!({"type":if enabled {"enabled"} else {"disabled"}});
                if format == "zai" && enabled {
                    body["thinking"]["clear_thinking"] = false.into();
                }
            },
            "openrouter" => {
                body["reasoning"] = json!({"effort":effort.as_deref().unwrap_or("none")})
            },
            "string-thinking" => body["thinking"] = effort.as_deref().unwrap_or("none").into(),
            "qwen" => body["enable_thinking"] = enabled.into(),
            "together" => body["reasoning"] = json!({"enabled":enabled}),
            "qwen-chat-template" => {
                body["chat_template_kwargs"] =
                    json!({"enable_thinking":enabled,"preserve_thinking":true})
            },
            "baseten" | "chat-template" => {
                let (config, key) = if format == "baseten" {
                    ("chatTemplateArgs", "chat_template_args")
                } else {
                    ("chatTemplateKwargs", "chat_template_kwargs")
                };
                let args = template(model.compat.get(config), enabled, effort.as_deref(), budget);
                if args != json!({}) {
                    body[key] = args;
                }
            },
            _ => (),
        }
        if !matches!(
            format,
            "openrouter" | "string-thinking" | "chat-template" | "qwen-chat-template"
        ) && (enabled || matches!(format, "openai" | "baseten"))
            && model.supports("supportsReasoningEffort", default_effort)
            && let Some(value) = effort
        {
            body["reasoning_effort"] = value.into();
        }
        if enabled
            && let Some(
                field @ ("thinking_token_budget" | "thinking_budget" | "thinking_budget_tokens"),
            ) = option("thinkingTokenBudgetField").or_else(|| {
                model
                    .supports("supportsThinkingTokenBudget", false)
                    .then_some("thinking_token_budget")
            })
        {
            body[field] = budget.into();
        }
    }
    if option("cacheControlFormat") == Some("anthropic")
        || option("cacheControlFormat").is_none()
            && provider == "openrouter"
            && model.id.starts_with("anthropic/")
    {
        let mut cache = json!({"type":"ephemeral"});
        if long {
            cache["ttl"] = "1h".into();
        }
        if let Some(tool) = body["tools"].as_array_mut().and_then(|a| a.last_mut()) {
            tool["cache_control"] = cache.clone();
        }
        if let Some(messages) = body["messages"].as_array_mut() {
            let last = messages.len().saturating_sub(1);
            for (i, message) in messages.iter_mut().enumerate() {
                if i != 0 && i != last {
                    continue;
                }
                if let Some(text) = message["content"].as_str() {
                    message["content"] = json!([{"type":"text","text":text,"cache_control":cache}]);
                } else if let Some(part) = message["content"]
                    .as_array_mut()
                    .and_then(|a| a.iter_mut().rev().find(|p| p["type"] == "text"))
                {
                    part["cache_control"] = cache.clone();
                }
            }
        }
    }
    sample(body, model, level);
}
