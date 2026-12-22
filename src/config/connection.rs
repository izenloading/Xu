//! Resolve addresses, credentials and request headers only for the selected model.

use std::process::Stdio;
use std::time::Duration;

use crate::auth::oauth::{Flow, codex_account_id, copilot_url};
use rustix::process::{Pid, Signal, kill_process_group};
use serde_json::Value;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use super::{
    Api, Auth, Fault, Model, ModelConfig, Outcome, ProviderConfig, Registry, ThinkingStyle,
    azure_deployment, azure_path, azure_url, check_url, claude_url, interpolate, key_variables,
    local_url, loopback,
};
use crate::{auth, provider};

pub(super) type Lookup<'a> = &'a dyn Fn(&str) -> Option<String>;

fn lookup(entry: &Value, name: &str) -> Option<String> {
    entry["env"][name]
        .as_str()
        .map(String::from)
        .or_else(|| std::env::var(name).ok())
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn ambient(provider: &str, get: Lookup<'_>) -> bool {
    let has = |name: &str| get(name).is_some();
    match provider {
        "amazon-bedrock" => {
            get("AWS_BEDROCK_SKIP_AUTH").as_deref() == Some("1")
                || has("AWS_PROFILE")
                || has("AWS_ACCESS_KEY_ID") && has("AWS_SECRET_ACCESS_KEY")
                || has("AWS_CONTAINER_CREDENTIALS_FULL_URI")
                || has("AWS_CONTAINER_CREDENTIALS_RELATIVE_URI")
                || has("AWS_WEB_IDENTITY_TOKEN_FILE")
        },
        "google-vertex" => {
            (has("GOOGLE_CLOUD_PROJECT") || has("GCLOUD_PROJECT"))
                && has("GOOGLE_CLOUD_LOCATION")
                && super::cloud::adc_file(get).is_some_and(|p| p.is_file())
        },
        "anthropic" => [
            "ANTHROPIC_FEDERATION_RULE_ID",
            "ANTHROPIC_ORGANIZATION_ID",
            "ANTHROPIC_IDENTITY_TOKEN_FILE",
        ]
        .iter()
        .all(|n| has(n)),
        _ => false,
    }
}

fn foreign(config: &ProviderConfig) -> bool {
    config.project
        && (config.base_url.is_some()
            || config
                .models
                .iter()
                .chain(config.model_overrides.values())
                .any(|m| m.base_url.is_some()))
}

fn style(model: &Model) -> ThinkingStyle {
    if model.api != Api::AnthropicMessages {
        return ThinkingStyle::Effort;
    }
    let family = model.id.rsplit('/').next().unwrap_or_default();
    if family.starts_with("claude-opus-5-5")
        || family.starts_with("claude-fable-")
        || family.starts_with("claude-mythos-")
    {
        ThinkingStyle::ClaudeAlways
    } else if family.starts_with("claude-sonnet-5-5") {
        ThinkingStyle::ClaudeBetween
    } else if family.starts_with("claude-sonnet-4-6") || family.starts_with("claude-opus-4-6") {
        ThinkingStyle::ClaudeAdaptiveBasic
    } else if model.supports("forceAdaptiveThinking", false)
        || family.starts_with("claude-opus-4-7")
        || family.starts_with("claude-opus-4-8")
        || family.starts_with("claude-") && family.contains("-5") && !family.contains("-4-5")
    {
        ThinkingStyle::ClaudeAdaptive
    } else {
        ThinkingStyle::ClaudeBudget
    }
}

fn merge_limits(base: &mut Value, changes: &Value) {
    if let (Some(base), Some(changes)) = (base.as_object_mut(), changes.as_object()) {
        for (name, v) in changes {
            merge_limits(base.entry(name.clone()).or_insert(Value::Null), v);
        }
    } else {
        *base = changes.clone();
    }
}

impl Model {
    fn merge_compat(&mut self, changes: &serde_json::Map<String, Value>) {
        for (name, value) in changes {
            if matches!(
                name.as_str(),
                "openRouterRouting"
                    | "vercelGatewayRouting"
                    | "chatTemplateKwargs"
                    | "chatTemplateArgs"
            ) && let Some(base) = self.compat.get_mut(name).and_then(Value::as_object_mut)
                && let Some(fields) = value.as_object()
            {
                base.extend(fields.clone());
            } else {
                self.compat.insert(name.clone(), value.clone());
            }
        }
    }

    fn apply(&mut self, custom: &ModelConfig) {
        if let Some(label) = &custom.name {
            self.label = Some(label.clone());
        }
        self.context_window = custom.context_window.unwrap_or(self.context_window);
        self.max_output = custom.max_output.unwrap_or(self.max_output);
        self.images = custom
            .images
            .or_else(|| custom.input.as_ref().map(|v| v.iter().any(|s| s == "image")))
            .unwrap_or(self.images);
        self.merge_compat(&custom.compat);
        if let Some(limits) = &custom.input_limits {
            merge_limits(&mut self.input_limits, limits);
        }
        if let Some(cache) = &custom.prompt_cache {
            merge_limits(&mut self.prompt_cache, cache);
        }
        if let Some(reasoning) = custom.reasoning {
            self.thinking = if reasoning { style(self) } else { ThinkingStyle::None };
        }
        if self.api == Api::AnthropicMessages
            && self.supports("forceAdaptiveThinking", false)
            && self.thinking == ThinkingStyle::ClaudeBudget
        {
            self.thinking = ThinkingStyle::ClaudeAdaptive;
        }
        self.thinking = custom.thinking.unwrap_or(self.thinking);
        if let Some(levels) = &custom.thinking_levels {
            self.levels.extend(levels.clone());
        }
        if let Some(sampling) = &custom.sampling {
            self.sampling.extend(sampling.clone());
        }
        for (level, fields) in &custom.level_sampling {
            self.level_sampling.entry(level.clone()).or_default().extend(fields.clone());
        }
        if let Some(cost) = &custom.cost {
            cost.apply(self);
        }
    }
}

impl Registry {
    pub(crate) fn flow(&self, name: &str) -> Outcome<Flow> {
        Ok(match name {
            "openai" => Flow::ChatGpt,
            "openai-codex" => Flow::Codex,
            "anthropic" => Flow::Anthropic,
            "openrouter" => Flow::OpenRouter,
            "google-ai-ultra" => Flow::Google,
            "github-copilot" => Flow::Copilot,
            "kimi-coding" => Flow::Kimi,
            "xai" => Flow::Xai,
            "meta" => Flow::Meta,
            "radius" if self.custom(name).is_none_or(|p| p.oauth.is_none()) => {
                Flow::Radius("https://radius.pi.dev".into())
            },
            _ => {
                let url = self
                    .custom(name)
                    .filter(|p| !p.project && p.oauth.as_deref() == Some("radius"))
                    .and_then(|p| p.base_url.as_deref())
                    .ok_or_else(|| Fault::failed(format!("unsupported OAuth provider {name}")))?;
                let url = interpolate(url, &|var| lookup(&Value::Null, var))
                    .map_err(|v| Fault::failed(format!("set {v}")))?;
                Flow::radius(&url)?
            },
        })
    }

    pub(super) fn has_runtime(&self, name: &str) -> bool {
        self.runtime.as_ref().is_some_and(|(provider, _)| provider == name)
    }

    /// Side-effect free, including for a credential backed by a keychain command.
    pub(super) fn available(&self, name: &str, stored: Option<&Value>) -> bool {
        let custom = self.custom(name);
        let redirected = custom.is_some_and(foreign);
        let entry = stored.filter(|_| !redirected).unwrap_or(&Value::Null);
        let get = |var: &str| lookup(entry, var);
        let configured = |raw: &str| {
            raw.starts_with('!') || interpolate(raw, &get).is_ok_and(|key| !key.trim().is_empty())
        };
        if name == "azure"
            && azure_url(&get).is_none()
            && custom.is_none_or(|p| p.base_url.is_none())
        {
            return false;
        }
        if matches!(name, "cloudflare-workers-ai" | "cloudflare-ai-gateway")
            && (get("CLOUDFLARE_ACCOUNT_ID").is_none()
                || name == "cloudflare-ai-gateway" && get("CLOUDFLARE_GATEWAY_ID").is_none())
        {
            return false;
        }
        if self.has_runtime(name) {
            return !redirected;
        }
        if entry["type"] == "oauth" {
            return self.login_methods(name).1
                && entry["access"].as_str().is_some_and(|t| !t.is_empty());
        }
        if entry["type"] == "api_key"
            && let Some(raw) = entry["key"].as_str()
        {
            return configured(raw);
        }
        if let Some(p) = custom {
            if let Some(key) = &p.api_key {
                return configured(key);
            }
            if p.key_command.is_some() {
                return true;
            }
            if let Some(key) = &p.key_env {
                return get(key).is_some();
            }
        }
        if local_url(name).is_some() {
            return true;
        }
        if self.builtin(name).is_none() {
            return custom.is_some_and(|p| {
                p.base_url.as_deref().is_some_and(loopback)
                    || p.headers.keys().any(|h| {
                        matches!(
                            h.to_lowercase().as_str(),
                            "authorization" | "x-api-key" | "api-key"
                        )
                    })
            });
        }
        !redirected && (key_variables(name).iter().any(|v| get(v).is_some()) || ambient(name, &get))
    }

    async fn value(
        &self,
        raw: &str,
        get: Lookup<'_>,
        request: bool,
        stored: bool,
    ) -> Outcome<Option<String>> {
        let Some(command) = raw.strip_prefix('!') else {
            let value =
                interpolate(raw, get).map_err(|name| Fault::failed(format!("set {name}")))?;
            return Ok(Some(value));
        };
        if !request {
            return Ok(None);
        }
        if stored
            && let Some(key) =
                self.commands.lock().unwrap_or_else(|e| e.into_inner()).get(command).cloned()
        {
            return Ok(Some(key));
        }
        let argv = ["/bin/sh", "-c", command].map(String::from);
        let key = run_key_command(&argv).await?;
        if stored {
            self.commands
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(command.to_owned(), key.clone());
        }
        Ok(Some(key))
    }

    pub fn clear_key_cache(&self) {
        self.commands.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    async fn authenticate(
        &self,
        model: &mut Model,
        config: &ProviderConfig,
        entry: &Value,
        get: Lookup<'_>,
        request: bool,
    ) -> Outcome<()> {
        let name = &model.provider;
        let keys = key_variables(name);
        let runtime = self.runtime.as_ref().filter(|(p, _)| p == name);
        let mut bearer = config.auth_header == Some(true);
        model.key = if let Some((_, key)) = runtime {
            if foreign(config) {
                return Err(Fault::failed("a project override cannot receive --api-key"));
            }
            Some(key.clone())
        } else if entry["type"] == "oauth" {
            if !self.login_methods(name).1 {
                return Err(Fault::failed(format!("unsupported OAuth provider {name}")));
            }
            let token = entry["access"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(|| Fault::failed(format!("run /login {name}")))?;
            model.oauth = true;
            bearer = true;
            Some(token.into())
        } else if entry["type"] == "api_key"
            && let Some(key) = entry["key"].as_str().filter(|k| !k.is_empty())
        {
            self.value(key, get, request, true).await?
        } else if let Some(key) = &config.api_key {
            self.value(key, get, request, false).await?
        } else if let Some(argv) = &config.key_command {
            if request { Some(run_key_command(argv).await?) } else { None }
        } else if let Some(env) = &config.key_env {
            Some(get(env).ok_or_else(|| Fault::failed(format!("set {env} to use {name}")))?)
        } else if foreign(config) || self.builtin(name).is_none() {
            None
        } else if let Some((variable, key)) =
            keys.iter().find_map(|&var| get(var).map(|v| (var, v)))
        {
            bearer |= variable == "ANTHROPIC_AUTH_TOKEN";
            Some(key)
        } else if ambient(name, get) && name != "amazon-bedrock" && request {
            bearer = true;
            Some(self.cloud_token(name, get).await?)
        } else if ambient(name, get) {
            None
        } else {
            let hint = if keys.is_empty() {
                String::new()
            } else {
                format!("set {} or ", keys.join(" or "))
            };
            return Err(Fault::failed(format!("{hint}run /login {name}")));
        };
        if let Some(key) = &model.key {
            if key.trim().is_empty() {
                return Err(Fault::failed(format!("empty key for {name}")));
            }
            self.secrets.add(key);
            if model.api == Api::AnthropicMessages && key.starts_with("sk-ant-oat") {
                model.oauth = true;
                bearer = true;
            }
        }
        model.auth = match (name.as_str(), model.api) {
            ("cloudflare-ai-gateway", _) => Auth::CloudflareGateway,
            ("github-copilot", _) => Auth::Bearer,
            _ if bearer => Auth::Bearer,
            (_, Api::AzureOpenaiResponses) => Auth::ApiKey,
            (_, Api::AnthropicMessages) => Auth::XApiKey,
            (_, Api::GoogleGenerativeAi | Api::GoogleVertex) => Auth::Google,
            _ => Auth::Bearer,
        };
        Ok(())
    }

    /// Compose catalog metadata before interpreting any credential, URL variables or commands.
    /// The second result distinguishes explicit proxy URLs from provider-generated addresses.
    pub(super) fn profile(&self, name: &str, id: &str) -> (Model, bool) {
        let builtin = self.builtin(name);
        let default = ProviderConfig::default();
        let config = self.custom(name).unwrap_or(&default);
        let own = config.models.iter().find(|m| m.id == id);
        let known = builtin.and_then(|b| b.model(id));
        let private_gateway = config.oauth.as_deref() == Some("radius");
        // Explicit, newly released model ids inherit their provider's default capabilities.
        let fallback =
            if !id.is_empty() && known.is_none() && own.is_none() && local_url(name).is_none() {
                builtin.and_then(|b| b.model(&b.preferred)).or_else(|| config.models.first())
            } else {
                None
            };
        let base = known.filter(|_| own.is_none()).or(fallback);
        let changes = own.or_else(|| known.and_then(|_| config.model_overrides.get(id)));
        let api = own
            .and_then(|m| m.api)
            .or(config.api)
            .or_else(|| base.and_then(|m| m.api))
            .or_else(|| builtin.map(|b| b.api))
            .or_else(|| private_gateway.then_some(Api::PiMessages))
            .unwrap_or_default();
        let explicit = changes
            .and_then(|m| m.base_url.as_deref())
            .or_else(|| base.filter(|_| private_gateway)?.base_url.as_deref())
            .or(config.base_url.as_deref());
        let url = explicit
            .or_else(|| base.and_then(|m| m.base_url.as_deref()))
            .or_else(|| builtin.map(|b| b.base_url.as_str()))
            .or_else(|| local_url(name))
            .unwrap_or_default();
        let mut model = Model {
            provider: name.into(),
            id: id.into(),
            api,
            base_url: url.into(),
            context_window: 128_000,
            max_output: if local_url(name).is_some() { 32_768 } else { 16_384 },
            ..Model::default()
        };
        let headers = |fields: &std::collections::BTreeMap<String, String>, model: &mut Model| {
            model
                .headers
                .extend(fields.iter().map(|(name, value)| (name.to_lowercase(), value.clone())));
        };
        if let Some(base) = base {
            model.apply(base);
            headers(&base.headers, &mut model);
            if fallback.is_some() {
                model.label = Some(id.into());
            }
        }
        model.merge_compat(&config.compat);
        headers(&config.headers, &mut model);
        if let Some(custom) = changes {
            model.apply(custom);
            headers(&custom.headers, &mut model);
        }
        (model, explicit.is_some())
    }

    pub(super) async fn connection(&self, name: &str, id: &str, request: bool) -> Outcome<Model> {
        let default = ProviderConfig::default();
        let config = self.custom(name).unwrap_or(&default);
        let entries = auth::load(&self.home)?;
        let entry = entries.get(name).filter(|_| !foreign(config)).unwrap_or(&Value::Null);
        if !self.has_runtime(name) {
            if let Some(previous) = entry["gateway"].as_str()
                && let Flow::Radius(gateway) = self.flow(name)?
                && previous != gateway
            {
                return Err(Fault::failed("Radius gateway changed, sign in again"));
            }
            if let Some(catalog) = self.accounts.get(name)
                && !id.is_empty()
                && catalog.model(id).is_none()
            {
                return Err(Fault::failed(format!("the {name} account does not offer {id}")));
            }
        }
        let refreshed;
        let entry = if request && !self.has_runtime(name) && entry["type"] == "oauth" {
            let flow = self.flow(name)?;
            refreshed = auth::fresh(&self.home, name, entry, async |old| {
                flow.refresh(&self.http, old).await
            })
            .await
            .map_err(|e| Fault::failed(format!("{name}: {e}. Run /login {name} to reconnect")))?;
            &refreshed
        } else {
            entry
        };
        self.secrets.protect_entry(entry);
        let get = |var: &str| lookup(entry, var);
        if name == "github-copilot"
            && entry["type"] == "oauth"
            && !self.has_runtime(name)
            && let Some(ids) = entry["availableModelIds"].as_array()
            && !ids.iter().any(|m| m == id)
        {
            return Err(Fault::failed(format!("the Copilot account does not offer {id}")));
        }
        let (mut model, explicit_url) = self.profile(name, id);
        let api = model.api;
        let mut base_url = interpolate(&model.base_url, &get)
            .map_err(|var| Fault::failed(format!("set {var}")))?;
        if name == "azure" || api == Api::AzureOpenaiResponses {
            if name == "azure" && !explicit_url {
                base_url = azure_url(&get).unwrap_or(base_url);
            }
            if base_url.is_empty() {
                return Err(Fault::failed(
                    "set AZURE_OPENAI_BASE_URL or AZURE_OPENAI_RESOURCE_NAME",
                ));
            }
            base_url = azure_path(&base_url);
        }
        if let Some(port) = self.local_port.filter(|_| name == "local") {
            base_url = format!("http://127.0.0.1:{port}/v1");
        }
        if matches!(name, "cloudflare-workers-ai" | "cloudflare-ai-gateway") {
            for var in ["CLOUDFLARE_ACCOUNT_ID", "CLOUDFLARE_GATEWAY_ID"] {
                if var == "CLOUDFLARE_GATEWAY_ID" && name == "cloudflare-workers-ai" {
                    continue;
                }
                let value = get(var)
                    .filter(|v| {
                        v.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
                    })
                    .ok_or_else(|| Fault::failed(format!("set {var} to use {name}")))?;
                base_url = base_url.replace(&format!("{{{var}}}"), &value);
            }
        }
        if api == Api::GoogleVertex && base_url.contains("{location}") {
            let location = get("GOOGLE_CLOUD_LOCATION").unwrap_or_else(|| "global".into());
            if !location.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-') {
                return Err(Fault::failed("invalid GOOGLE_CLOUD_LOCATION"));
            }
            base_url = if location == "global" && name == "google-vertex" && !explicit_url {
                "https://aiplatform.googleapis.com".into()
            } else {
                base_url.replace("{location}", &location)
            };
        }
        if name == "github-copilot"
            && entry["type"] == "oauth"
            && !self.has_runtime(name)
            && !explicit_url
            && let Some(url) = copilot_url(entry)
        {
            base_url = url;
        }
        if api == Api::AnthropicMessages {
            base_url = claude_url(&base_url);
        }
        if config.oauth.as_deref() == Some("radius") {
            let Flow::Radius(gateway) = self.flow(name)? else {
                return Err(Fault::failed("expected a Radius gateway"));
            };
            if api == Api::PiMessages && base_url.trim_end_matches('/') == gateway {
                base_url = format!("{gateway}/v1");
            }
            if entry["type"] == "oauth"
                && !self.has_runtime(name)
                && reqwest::Url::parse(&base_url)
                    .ok()
                    .is_none_or(|u| u.origin().ascii_serialization() != gateway)
            {
                return Err(Fault::failed("Radius model URL must stay on the configured gateway"));
            }
        }
        if base_url.is_empty() {
            return Err(Fault::failed(format!("provider {name} needs a baseUrl")));
        }
        check_url(&base_url)?;
        model.base_url = base_url.trim_end_matches('/').to_owned();
        if name == "azure" || api == Api::AzureOpenaiResponses {
            model.deployment =
                get("AZURE_OPENAI_DEPLOYMENT_NAME_MAP").and_then(|map| azure_deployment(id, &map));
            model.api_version = get("AZURE_OPENAI_API_VERSION");
        }
        self.authenticate(&mut model, config, entry, &get, request).await?;
        if name == "amazon-bedrock" && api == Api::BedrockConverseStream && !foreign(config) {
            super::aws::configure(&mut model, &get, request && ambient(name, &get), &self.secrets)
                .await?;
        }
        if name == "google-vertex"
            && api == Api::GoogleVertex
            && model.auth == Auth::Bearer
            && !explicit_url
        {
            let project = get("GOOGLE_CLOUD_PROJECT")
                .or_else(|| get("GCLOUD_PROJECT"))
                .ok_or_else(|| Fault::failed("set GOOGLE_CLOUD_PROJECT"))?;
            let location = get("GOOGLE_CLOUD_LOCATION")
                .ok_or_else(|| Fault::failed("set GOOGLE_CLOUD_LOCATION"))?;
            let mut url = reqwest::Url::parse(&model.base_url)
                .map_err(|_| Fault::failed("invalid Vertex URL"))?;
            url.path_segments_mut()
                .map_err(|_| Fault::failed("invalid Vertex URL"))?
                .pop_if_empty()
                .extend(["v1", "projects", &project, "locations", &location]);
            model.base_url = url.to_string();
        }
        for (header, raw) in std::mem::take(&mut model.headers) {
            if let Some(value) = self.value(&raw, &get, request, false).await? {
                if !header.eq_ignore_ascii_case("user-agent") {
                    self.secrets.add(&value);
                }
                model.headers.insert(header, value);
            }
        }
        if api == Api::OpenaiCodexResponses && request {
            let account = model
                .oauth
                .then(|| entry["accountId"].as_str())
                .flatten()
                .filter(|s| !s.is_empty())
                .map(String::from)
                .or_else(|| model.key.as_deref().and_then(codex_account_id));
            if let Some(account) = account {
                model.headers.insert("chatgpt-account-id".into(), account);
            } else if name == "openai-codex" && !model.headers.contains_key("chatgpt-account-id") {
                return Err(Fault::failed("missing ChatGPT account id, run /login openai-codex"));
            }
        }
        Ok(model)
    }

    /// Re-read credentials for every request, including retries and compaction.
    pub(crate) async fn for_request(&self, selected: &Model) -> Outcome<Model> {
        if selected.id.is_empty() {
            return Err(Fault::failed("choose a model with /login and /model"));
        }
        let mut model = self.connection(&selected.provider, &selected.id, true).await?;
        if local_url(&model.provider).is_some() {
            model.images = selected.images;
            model.thinking = selected.thinking;
            model.context_window = selected.context_window;
            model.max_output = selected.max_output;
        }
        Ok(model)
    }

    pub(super) async fn fetch(&self, endpoint: &Model, wait: Duration) -> Outcome<Vec<Value>> {
        let request =
            provider::authorize(self.http.get(format!("{}/models", endpoint.base_url)), endpoint)
                .timeout(wait);
        let mut response = request
            .send()
            .await
            .map_err(|_| Fault::failed(format!("cannot reach {}", endpoint.provider)))?;
        if !response.status().is_success() {
            return Err(Fault::failed(format!(
                "{}/models returned HTTP {}",
                endpoint.provider,
                response.status().as_u16()
            )));
        }
        let mut bytes = Vec::new();
        while let Some(chunk) =
            response.chunk().await.map_err(|_| Fault::failed("model list interrupted"))?
        {
            if bytes.len() + chunk.len() > 8 * 1024 * 1024 {
                return Err(Fault::failed("model list too large"));
            }
            bytes.extend_from_slice(&chunk);
        }
        let body: Value =
            serde_json::from_slice(&bytes).map_err(|_| Fault::failed("invalid model list"))?;
        Ok(body["data"].as_array().cloned().unwrap_or_default())
    }
}

/// Never echo the command, its arguments or stderr: any of them can contain a credential.
async fn run_key_command(argv: &[String]) -> Outcome<String> {
    let (program, args) =
        argv.split_first().ok_or_else(|| Fault::failed("key_command is empty"))?;
    command_output(Command::new(program).args(args), Duration::from_secs(10)).await
}

/// Cancelling a credential lookup must also stop a child left behind by a shell or CLI.
struct PendingLookup(Option<Pid>);

impl Drop for PendingLookup {
    fn drop(&mut self) {
        if let Some(group) = self.0 {
            let _ = kill_process_group(group, Signal::KILL);
        }
    }
}

pub(super) async fn command_output(command: &mut Command, timeout: Duration) -> Outcome<String> {
    let failed = || Fault::failed("key command failed or returned no key");
    let mut child = command
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| failed())?;
    let mut pending = PendingLookup(child.id().and_then(|id| Pid::from_raw(id as i32)));
    let mut reader = child.stdout.take().ok_or_else(failed)?.take(65537);
    let mut data = Vec::new();
    tokio::time::timeout(timeout, async {
        reader.read_to_end(&mut data).await.map_err(|_| failed())?;
        if data.len() > 65536 || !child.wait().await.map_err(|_| failed())?.success() {
            return Err(failed());
        }
        Ok(())
    })
    .await
    .map_err(|_| Fault::failed("key command timed out"))??;
    pending.0 = None;
    let key = String::from_utf8(data).map_err(|_| failed())?;
    let key = key.trim();
    if key.is_empty() {
        return Err(failed());
    }
    Ok(key.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_timed_out_lookup_does_not_leave_a_writer_running() {
        let home = tempfile::TempDir::new().unwrap();
        let mut cmd = Command::new("/bin/sh");
        cmd.current_dir(home.path()).args(["-c", "(sleep 0.3 && echo unexpected > late) & wait"]);
        let error = command_output(&mut cmd, Duration::from_millis(80)).await.unwrap_err();
        assert!(error.to_string().contains("timed out"));
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert!(!home.path().join("late").exists());
    }
}
