//! `code.json` in the private home, and an optional trusted `.xu/code.json` in the project.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
pub(crate) mod aws;
mod catalog;
mod cloud;
mod connection;
mod radius;
mod selection;

use catalog::{Builtin, LOCAL, OTHER_VARIABLES, catalog, key_variables, local_url};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::message::{Fault, Outcome, Usage};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Api {
    AnthropicMessages,
    AzureOpenaiResponses,
    BedrockConverseStream,
    GoogleGenerativeAi,
    GoogleInteractions,
    GoogleVertex,
    MistralConversations,
    OpenaiCodexResponses,
    PiMessages,
    OpenaiResponses,
    #[default]
    OpenaiCompletions,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Thinking {
    Off,
    Minimal,
    Low,
    #[default]
    Medium,
    High,
    Xhigh,
    Max,
}

impl Thinking {
    pub const ALL: [Self; 7] =
        [Self::Off, Self::Minimal, Self::Low, Self::Medium, Self::High, Self::Xhigh, Self::Max];

    pub fn name(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::Xhigh => "xhigh",
            Self::Max => "max",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|level| level.name() == name)
    }

    pub fn next(self) -> Self {
        let i = Self::ALL.iter().position(|level| *level == self).unwrap_or(0);
        Self::ALL[(i + 1) % Self::ALL.len()]
    }
}

/// Who decides about commands and file changes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Approve {
    /// Ask before every command and file change.
    #[default]
    Ask,
    /// File changes inside the workspace run without asking. Commands still ask.
    Edits,
    /// Run everything.
    All,
}

impl Approve {
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "ask" => Some(Self::Ask),
            "edits" => Some(Self::Edits),
            "all" => Some(Self::All),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Edits => "edits",
            Self::All => "all",
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    /// `provider/model`.
    pub model: Option<String>,
    /// A pi default is a preference only when the model and its credentials are available.
    #[serde(skip)]
    pub saved_default: Option<(String, String)>,
    #[serde(alias = "enabledModels")]
    pub enabled_models: Option<Vec<String>>,
    pub thinking: Option<Thinking>,
    pub approve: Option<Approve>,
    #[serde(alias = "modelThinkingLevels")]
    pub model_thinking_levels: BTreeMap<String, Thinking>,
    /// Tools offered to the model. Defaults to read, bash, edit, write, grep, find and ls.
    pub tools: Option<Vec<String>>,
    pub compaction: Compaction,
    pub retry: Retry,
    pub providers: BTreeMap<String, ProviderConfig>,
    pub mcp: BTreeMap<String, McpServer>,
    pub commands: Vec<CommandTool>,
    pub hooks: Hooks,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Compaction {
    pub enabled: bool,
    pub reserve_tokens: u64,
    pub keep_recent_tokens: u64,
}

impl Default for Compaction {
    fn default() -> Self {
        Self { enabled: true, reserve_tokens: 16384, keep_recent_tokens: 20000 }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Retry {
    pub max: u32,
    pub base_ms: u64,
}

impl Default for Retry {
    fn default() -> Self {
        Self { max: 3, base_ms: 2000 }
    }
}

/// One provider, from `code.json` or from pi's `models.json` format. Both spellings are accepted.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProviderConfig {
    /// Display name.
    pub name: Option<String>,
    pub api: Option<Api>,
    #[serde(alias = "baseUrl")]
    pub base_url: Option<String>,
    /// A key, `$NAME` or `${NAME}` from the environment, or `!command` output.
    #[serde(alias = "apiKey")]
    pub api_key: Option<String>,
    /// Environment variable that holds the key.
    pub key_env: Option<String>,
    /// Program and arguments that print the key.
    pub key_command: Option<Vec<String>>,
    pub compat: serde_json::Map<String, Value>,
    pub oauth: Option<String>,
    /// Send the key as `Authorization: Bearer`.
    #[serde(alias = "authHeader")]
    pub auth_header: Option<bool>,
    /// Values resolve like `api_key`.
    pub headers: BTreeMap<String, String>,
    pub models: Vec<ModelConfig>,
    /// Changes to models this provider already knows.
    #[serde(alias = "modelOverrides")]
    pub model_overrides: BTreeMap<String, ModelConfig>,
    /// Set for a provider that a project file defined or changed.
    #[serde(skip)]
    pub project: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ModelConfig {
    pub id: String,
    /// Display name, also matched by `--model`.
    pub name: Option<String>,
    pub api: Option<Api>,
    #[serde(alias = "baseUrl")]
    pub base_url: Option<String>,
    #[serde(alias = "contextWindow")]
    pub context_window: Option<u64>,
    #[serde(alias = "maxTokens")]
    pub max_output: Option<u64>,
    pub images: Option<bool>,
    pub input: Option<Vec<String>>,
    pub compat: serde_json::Map<String, Value>,
    #[serde(alias = "inputLimits")]
    pub input_limits: Option<Value>,
    #[serde(alias = "promptCache")]
    pub prompt_cache: Option<Value>,
    /// Whether the model reasons. Sets `thinking` to effort levels unless it is given.
    pub reasoning: Option<bool>,
    pub thinking: Option<ThinkingStyle>,
    /// Value sent for each reasoning level. `null` sends none.
    #[serde(alias = "thinkingLevelMap")]
    pub thinking_levels: Option<BTreeMap<String, Option<String>>>,
    /// Fields added to every request of an OpenAI-compatible API.
    #[serde(alias = "samplingParams")]
    pub sampling: Option<serde_json::Map<String, Value>>,
    #[serde(alias = "samplingParamsByThinkingLevel")]
    pub level_sampling: BTreeMap<String, serde_json::Map<String, Value>>,
    pub headers: BTreeMap<String, String>,
    pub cost: Option<Cost>,
}

/// Dollars per million tokens: `[input, output, cache read, cache write]`, or pi's object.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum Cost {
    List([f64; 4]),
    Table(CostTable),
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct CostTable {
    pub input: Option<f64>,
    pub output: Option<f64>,
    #[serde(alias = "cache_read")]
    pub cache_read: Option<f64>,
    #[serde(alias = "cache_write")]
    pub cache_write: Option<f64>,
    pub tiers: Option<Vec<CostTier>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct CostTier {
    #[serde(alias = "input_tokens_above")]
    pub input_tokens_above: u64,
    pub input: f64,
    pub output: f64,
    #[serde(alias = "cache_read")]
    pub cache_read: f64,
    #[serde(alias = "cache_write")]
    pub cache_write: f64,
}

impl Cost {
    fn apply(&self, model: &mut Model) {
        match self {
            Self::List(rates) => {
                model.cost = Some(*rates);
                model.tiers.clear();
            },
            Self::Table(t) => {
                let mut rates = model.cost.unwrap_or_default();
                for (rate, new) in
                    rates.iter_mut().zip([t.input, t.output, t.cache_read, t.cache_write])
                {
                    if let Some(value) = new {
                        *rate = value;
                    }
                }
                model.cost = Some(rates);
                if let Some(tiers) = &t.tiers {
                    model.tiers = tiers
                        .iter()
                        .map(|t| {
                            (t.input_tokens_above, [t.input, t.output, t.cache_read, t.cache_write])
                        })
                        .collect();
                }
            },
        }
    }
}

/// How a model takes its reasoning level.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ThinkingStyle {
    #[default]
    None,
    /// `reasoning_effort` or `reasoning.effort`.
    Effort,
    /// `chat_template_kwargs.enable_thinking`, used by local Qwen servers.
    Template,
    /// Claude with adaptive thinking that can't be turned off.
    ClaudeAlways,
    /// Claude Sonnet 5.5, where off is `between_tools`.
    ClaudeBetween,
    /// Claude with adaptive thinking that can be disabled.
    ClaudeAdaptive,
    /// As above, without the `xhigh` level.
    ClaudeAdaptiveBasic,
    /// Older Claude models with a token budget.
    ClaudeBudget,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct McpServer {
    /// Program and arguments of a stdio server.
    #[serde(default)]
    pub command: Vec<String>,
    /// Endpoint of a streamable HTTP server.
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
}

/// A program offered as a tool. It receives the arguments as JSON on stdin.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandTool {
    pub name: String,
    pub description: String,
    pub parameters: Value,
    pub command: Vec<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Hooks {
    /// Exit code 2 blocks the call and returns stderr to the model.
    pub before_tool: Vec<Hook>,
    /// Text on stdout is added to the result.
    pub after_tool: Vec<Hook>,
    /// Exit code 2 sends stderr back as a new instruction, at most three times per prompt.
    pub before_finish: Vec<Hook>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hook {
    /// Tool name, or `*`.
    #[serde(default = "any")]
    pub tool: String,
    pub command: Vec<String>,
}

fn any() -> String {
    "*".into()
}

impl Settings {
    fn read(path: &Path) -> Outcome<Self> {
        match std::fs::read(path) {
            Ok(data) => serde_json::from_slice(&data)
                .map_err(|e| Fault::failed(format!("{}: {e}", path.display()))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(Fault::failed(format!("{}: {e}", path.display()))),
        }
    }

    /// `code.json` and pi's `models.json` from the private home, then a trusted project's
    /// `.xu/code.json`. A project file can start programs and redirect requests.
    pub fn load(home: &Path, project: Option<&Path>) -> Outcome<Self> {
        let mut settings = Self::read(&home.join("code.json"))?;
        // Read only pi's model preferences. Never load its extensions, shell or tool settings.
        let preferences = home.join("settings.json");
        match std::fs::read(&preferences) {
            Ok(data) => {
                #[derive(Default, Deserialize)]
                #[serde(default, rename_all = "camelCase")]
                struct Preferences {
                    default_provider: Option<String>,
                    default_model: Option<String>,
                    default_thinking_level: Option<Thinking>,
                    model_thinking_levels: BTreeMap<String, Thinking>,
                    enabled_models: Option<Vec<String>>,
                }
                let prefs: Preferences = serde_json::from_slice(&data)
                    .map_err(|e| Fault::failed(format!("{}: {e}", preferences.display())))?;
                settings.saved_default = prefs.default_provider.zip(prefs.default_model);
                settings.enabled_models = settings.enabled_models.or(prefs.enabled_models);
                settings.thinking = settings.thinking.or(prefs.default_thinking_level);
                for (id, level) in prefs.model_thinking_levels {
                    settings.model_thinking_levels.entry(id).or_insert(level);
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(Fault::failed(format!("{}: {e}", preferences.display()))),
        }
        for (name, from) in read_models(&home.join("models.json"))? {
            merge(settings.providers.entry(name).or_default(), from);
        }
        if let Some(root) = project {
            // Never run both sets of hooks or reload the private home as project settings.
            let dir = root.join(".xu");
            let path = dir.join("code.json");
            let local = if dir == home
                || matches!(path.symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
            {
                Self::read(&root.join(".xaya/code.json"))?
            } else {
                Self::read(&path)?
            };
            settings.model = local.model.or(settings.model);
            settings.thinking = local.thinking.or(settings.thinking);
            settings.model_thinking_levels.extend(local.model_thinking_levels);
            settings.enabled_models = local.enabled_models.or(settings.enabled_models);
            settings.tools = local.tools.or(settings.tools);
            for (name, mut provider) in local.providers {
                provider.project = true;
                settings.providers.insert(name, provider);
            }
            settings.mcp.extend(local.mcp);
            settings.commands.extend(local.commands);
            settings.hooks.before_tool.extend(local.hooks.before_tool);
            settings.hooks.after_tool.extend(local.hooks.after_tool);
            settings.hooks.before_finish.extend(local.hooks.before_finish);
        }
        for (name, provider) in &settings.providers {
            if provider.models.iter().any(|m| m.id.trim().is_empty()) {
                return Err(Fault::failed(format!("provider {name}: a model without id")));
            }
            if let Some(flow) = &provider.oauth
                && (flow != "radius" || provider.base_url.is_none() || provider.project)
            {
                return Err(Fault::failed(format!(
                    "provider {name}: oauth requires radius and a private baseUrl"
                )));
            }
            for model in provider.models.iter().chain(provider.model_overrides.values()) {
                if model.context_window == Some(0) || model.max_output == Some(0) {
                    return Err(Fault::failed(format!(
                        "provider {name}: model token limits must be positive"
                    )));
                }
            }
        }
        Ok(settings)
    }
}

/// Fill what `into` leaves open. `code.json` wins over `models.json`.
fn merge(into: &mut ProviderConfig, from: ProviderConfig) {
    into.name = into.name.take().or(from.name);
    into.api = into.api.or(from.api);
    into.base_url = into.base_url.take().or(from.base_url);
    into.api_key = into.api_key.take().or(from.api_key);
    into.key_env = into.key_env.take().or(from.key_env);
    into.key_command = into.key_command.take().or(from.key_command);
    into.auth_header = into.auth_header.or(from.auth_header);
    into.oauth = into.oauth.take().or(from.oauth);
    for (name, value) in from.compat {
        into.compat.entry(name).or_insert(value);
    }
    for (name, value) in from.headers {
        into.headers.entry(name).or_insert(value);
    }
    for model in from.models {
        if !into.models.iter().any(|m| m.id == model.id) {
            into.models.push(model);
        }
    }
    for (id, model) in from.model_overrides {
        into.model_overrides.entry(id).or_insert(model);
    }
}

/// Read the chat portion of pi's `models.json`.
fn read_models(path: &Path) -> Outcome<BTreeMap<String, ProviderConfig>> {
    let failed = |what: String| Fault::failed(format!("{}: {what}", path.display()));
    let data = match std::fs::read(path) {
        Ok(data) => data,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(failed(e.to_string())),
    };
    let mut value: Value = serde_json::from_slice(&data).map_err(|e| failed(e.to_string()))?;
    if let Some(providers) = value.get_mut("providers").and_then(Value::as_object_mut) {
        for (name, provider) in providers {
            let Some(provider) = provider.as_object_mut() else {
                return Err(failed(format!("provider {name} is not an object")));
            };
            for key in ["imageModelOverrides", "classifierModelOverrides"] {
                provider.remove(key);
            }
            if let Some(models) = provider.get_mut("models").and_then(Value::as_array_mut) {
                models.retain(|m| m.get("type").is_none_or(|kind| kind == "chat"));
                models.iter_mut().for_each(clean_model);
            }
            if let Some(changes) = provider.get_mut("modelOverrides").and_then(Value::as_object_mut)
            {
                changes.values_mut().for_each(clean_model);
            }
        }
    }
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct File {
        #[serde(default)]
        providers: BTreeMap<String, ProviderConfig>,
        #[serde(rename = "$schema", default)]
        _schema: Option<Value>,
    }
    let file: File = serde_json::from_value(value).map_err(|e| failed(e.to_string()))?;
    Ok(file.providers)
}

fn clean_model(model: &mut Value) {
    let Some(model) = model.as_object_mut() else { return };
    model.remove("type");
    if let Some(cost) = model.get_mut("cost").and_then(Value::as_object_mut) {
        cost.remove("imageOutput");
    }
}

/// Remember the model and reasoning level for new sessions, keeping every other setting.
pub fn save_defaults(home: &Path, model: &str, thinking: Thinking) -> Outcome<()> {
    use std::io::Write as _;
    let path = home.join("code.json");
    Settings::read(&path)?;
    let mut value: Value = match std::fs::read(&path) {
        Ok(data) => serde_json::from_slice(&data).unwrap_or_default(),
        Err(_) => serde_json::json!({}),
    };
    value["model"] = model.into();
    value["thinking"] = thinking.name().into();
    let failed = |e: std::io::Error| Fault::failed(format!("{}: {e}", path.display()));
    let mut file = tempfile::NamedTempFile::new_in(home).map_err(failed)?;
    file.write_all(format!("{value:#}\n").as_bytes()).map_err(failed)?;
    file.persist(&path).map_err(|e| failed(e.error))?;
    Ok(())
}

/// Private per-user directory shared with the other modes.
pub fn home() -> Outcome<PathBuf> {
    crate::state::private_home()
}

const ALIASES: &[(&str, &str)] =
    &[("gemini", "google"), ("moonshot", "moonshotai"), ("azure-openai-responses", "azure")];

pub fn canonical(name: &str) -> &str {
    ALIASES.iter().find(|(old, _)| old.eq_ignore_ascii_case(name)).map_or(name, |(_, new)| new)
}

/// How the key travels.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Auth {
    #[default]
    Bearer,
    /// Claude's `x-api-key`.
    XApiKey,
    /// Azure's `api-key`.
    ApiKey,
    Google,
    CloudflareGateway,
}

#[derive(Clone, Debug, Default)]
pub struct Model {
    pub provider: String,
    pub id: String,
    /// Display name from the configuration.
    pub label: Option<String>,
    pub api: Api,
    pub base_url: String,
    pub key: Option<String>,
    pub auth: Auth,
    pub oauth: bool,
    pub api_version: Option<String>,
    pub compat: serde_json::Map<String, Value>,
    pub headers: BTreeMap<String, String>,
    pub context_window: u64,
    pub max_output: u64,
    pub images: bool,
    pub input_limits: Value,
    pub prompt_cache: Value,
    pub thinking: ThinkingStyle,
    /// Value sent for each reasoning level, where the configuration names one.
    pub levels: BTreeMap<String, Option<String>>,
    /// Fields added to the body of OpenAI-compatible requests.
    pub sampling: serde_json::Map<String, Value>,
    pub level_sampling: BTreeMap<String, serde_json::Map<String, Value>>,
    /// Dollars per million tokens: input, output, cache read, cache write.
    pub cost: Option<[f64; 4]>,
    /// Other rates for prompts above a number of tokens.
    pub tiers: Vec<(u64, [f64; 4])>,
    /// Name the server knows the model by, where it differs from `id`.
    pub deployment: Option<String>,
    /// Present only while signing a Bedrock request with IAM credentials.
    pub(crate) iam: Option<aws::Credentials>,
}

impl Model {
    pub fn unselected() -> Self {
        Self { context_window: 128_000, max_output: 16_384, ..Self::default() }
    }

    // Request credentials and headers are resolved afresh by Registry::for_request.
    // Keep only model information between turns, including after a logout.
    pub(super) fn into_selection(mut self) -> Self {
        self.key = None;
        self.iam = None;
        self.headers.clear();
        self
    }

    pub fn name(&self) -> String {
        if self.id.is_empty() {
            return "(no model)".into();
        }
        format!("{}/{}", self.provider, self.id)
    }

    pub fn wire(&self) -> &str {
        self.deployment.as_deref().unwrap_or(&self.id)
    }

    /// Leave room for a provider tokenizer that counts more than the local estimate.
    pub fn output_budget(&self, used: u64) -> u64 {
        let remaining = self.context_window.saturating_sub(used);
        let margin = used.saturating_mul(15).div_ceil(100).max(4096);
        let room = remaining.saturating_sub(margin);
        let room = if room < 32_768 { remaining.saturating_sub(4096).min(32_768) } else { room };
        self.max_output.min(room).max(1)
    }

    /// What to send for a reasoning level: the configured value, or the given default.
    pub fn level(&self, level: Thinking, default: Option<&str>) -> Option<String> {
        match self.levels.get(level.name()) {
            Some(value) => value.clone(),
            None => default.map(str::to_owned),
        }
    }

    pub fn supports(&self, option: &str, default: bool) -> bool {
        self.compat.get(option).and_then(Value::as_bool).unwrap_or(default)
    }

    pub fn thinking_levels(&self) -> Vec<Thinking> {
        if self.thinking == ThinkingStyle::None {
            return vec![Thinking::Off];
        }
        Thinking::ALL
            .into_iter()
            .filter(|level| match self.levels.get(level.name()) {
                Some(value) => value.is_some(),
                None => *level <= Thinking::High,
            })
            .collect()
    }

    /// Match pi: first try the next higher supported level, then the highest lower one.
    pub fn clamp(&self, level: Thinking) -> Thinking {
        let levels = self.thinking_levels();
        levels.iter().find(|&&v| v >= level).or(levels.last()).copied().unwrap_or(Thinking::Off)
    }

    /// Price of one request.
    pub fn price(&self, usage: &Usage) -> Option<f64> {
        let prompt = usage.input + usage.cache_read + usage.cache_write;
        let [input, output, read, write] = self
            .tiers
            .iter()
            .filter(|(above, _)| prompt > *above)
            .max_by_key(|(above, _)| *above)
            .map(|(_, rates)| *rates)
            .or(self.cost)?;
        Some(
            (usage.input as f64 * input
                + usage.output as f64 * output
                + usage.cache_read as f64 * read
                + usage.cache_write as f64 * write)
                / 1e6,
        )
    }
}

fn loopback(url: &str) -> bool {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
        .is_some_and(|host| matches!(host.as_str(), "127.0.0.1" | "localhost" | "[::1]"))
}

fn check_url(url: &str) -> Outcome<()> {
    let parsed = reqwest::Url::parse(url).map_err(|_| Fault::failed("invalid base_url"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() || parsed.host_str().is_none() {
        return Err(Fault::failed("expected a base_url with a host and no embedded credentials"));
    }
    if parsed.scheme() == "https" || parsed.scheme() == "http" && loopback(url) {
        Ok(())
    } else {
        Err(Fault::failed("only loopback servers may use http"))
    }
}

/// Claude's SDKs add `/v1` to the address, so pi's files leave it out.
fn claude_url(url: &str) -> String {
    let url = url.trim_end_matches('/');
    if url.ends_with("/v1") { url.into() } else { format!("{url}/v1") }
}

/// Values that must never reach a child process, a tool result or the terminal.
#[derive(Clone, Debug, Default)]
pub struct Secrets {
    values: std::sync::Arc<std::sync::RwLock<Vec<String>>>,
    variables: std::sync::Arc<std::sync::RwLock<Vec<String>>>,
}

impl Secrets {
    pub fn new(values: Vec<String>, variables: Vec<String>) -> Self {
        let secrets = Self::default();
        secrets.protect(variables);
        values.iter().for_each(|value| secrets.add(value));
        secrets
    }

    pub fn variables(&self) -> Vec<String> {
        self.variables.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// A long-running agent can learn about new keys after /login and /reload.
    /// Retain old redactions as well, since outstanding tools may still know them.
    fn protect(&self, names: Vec<String>) {
        let mut variables = self.variables.write().unwrap_or_else(|e| e.into_inner());
        for name in names {
            if let Ok(value) = std::env::var(&name) {
                self.add(&value);
            }
            if !variables.contains(&name) {
                variables.push(name);
            }
        }
    }

    pub(super) fn protect_entry(&self, entry: &Value) {
        if let Some(env) = entry["env"].as_object() {
            self.protect(env.keys().cloned().collect());
            for value in env.values().filter_map(Value::as_str) {
                self.add(value);
            }
        }
        if let Some(key) = entry["key"].as_str() {
            self.protect(references(key));
        }
        for raw in [
            &entry["key"],
            &entry["access"],
            &entry["refresh"],
            &entry["idToken"],
            &entry["dpopKey"]["d"],
        ] {
            if let Some(secret) = raw.as_str() {
                self.add(secret);
            }
        }
    }

    /// Hide a credential that was found later, such as the output of a key command.
    pub fn add(&self, value: &str) {
        let value = value.trim();
        if value.len() < 8 {
            return;
        }
        let mut values = self.values.write().unwrap_or_else(|e| e.into_inner());
        if !values.iter().any(|known| known == value) {
            values.push(value.to_owned());
            // Longer values first, so that a key containing another is hidden whole.
            values.sort_by_key(|v| std::cmp::Reverse(v.len()));
        }
    }

    pub fn hide(&self, text: &str) -> String {
        let mut text = text.to_owned();
        for value in self.values.read().unwrap_or_else(|e| e.into_inner()).iter() {
            if text.contains(value.as_str()) {
                text = text.replace(value.as_str(), "[redacted key]");
            }
        }
        text
    }
}

/// Names referred to as `$NAME` or `${NAME}`.
fn references(text: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '$' {
            continue;
        }
        if chars.peek() == Some(&'$') {
            chars.next();
            continue;
        }
        let braced = chars.peek() == Some(&'{');
        if braced {
            chars.next();
        }
        let mut name = String::new();
        while let Some(&c) = chars.peek() {
            if c.is_ascii_alphanumeric() || c == '_' {
                name.push(c);
                chars.next();
            } else {
                break;
            }
        }
        if braced && chars.peek() == Some(&'}') {
            chars.next();
        }
        if !name.is_empty() {
            names.push(name);
        }
    }
    names
}

/// Replace `$NAME` and `${NAME}`. `$$` and `$!` stand for `$` and `!`.
fn interpolate(text: &str, lookup: &dyn Fn(&str) -> Option<String>) -> Result<String, String> {
    let mut out = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '$' {
            out.push(c);
            continue;
        }
        match chars.peek() {
            Some('$') | Some('!') => out.push(chars.next().unwrap_or('$')),
            Some('{') => {
                chars.next();
                let name: String = chars.by_ref().take_while(|c| *c != '}').collect();
                out.push_str(&lookup(&name).ok_or(name)?);
            },
            Some(c) if c.is_ascii_alphabetic() || *c == '_' => {
                let mut name = String::new();
                while let Some(&c) =
                    chars.peek().filter(|c| c.is_ascii_alphanumeric() || **c == '_')
                {
                    name.push(c);
                    chars.next();
                }
                out.push_str(&lookup(&name).ok_or(name)?);
            },
            _ => out.push('$'),
        }
    }
    Ok(out)
}

pub struct Registry {
    pub settings: Settings,
    pub local_port: Option<u16>,
    pub secrets: Secrets,
    home: PathBuf,
    builtin: &'static [Builtin],
    accounts: BTreeMap<String, Builtin>,
    /// `--api-key`, for one provider.
    runtime: Option<(String, String)>,
    /// CLI scope takes precedence over the saved scope until this session ends.
    pub scope: Option<Vec<String>>,
    /// Output of `!command` keys, kept for the life of the process.
    commands: std::sync::Mutex<BTreeMap<String, String>>,
    cloud_tokens: tokio::sync::Mutex<BTreeMap<String, (std::time::Instant, String)>>,
    http: reqwest::Client,
}

impl Registry {
    pub fn new(settings: Settings, local_port: Option<u16>, home: &Path) -> Outcome<Self> {
        let builtin = catalog()?;
        let secrets = Secrets::default();
        let entries = Self::protect_config(&secrets, &settings, home, builtin)?;
        let mut registry = Self {
            settings,
            local_port,
            secrets,
            scope: None,
            home: home.into(),
            builtin,
            accounts: BTreeMap::new(),
            runtime: None,
            commands: std::sync::Mutex::new(BTreeMap::new()),
            cloud_tokens: Default::default(),
            http: super::provider::client()?,
        };
        registry.restore_catalogs(&entries);
        Ok(registry)
    }

    /// Clones share connections and the loaded certificates.
    pub fn http(&self) -> reqwest::Client {
        self.http.clone()
    }

    fn protect_config(
        secrets: &Secrets,
        settings: &Settings,
        home: &Path,
        builtin: &[Builtin],
    ) -> Outcome<serde_json::Map<String, Value>> {
        let entries = super::auth::load(home)?;
        let mut variables: Vec<String> =
            builtin.iter().flat_map(|b| key_variables(&b.id)).map(|s| s.to_string()).collect();
        variables.extend(OTHER_VARIABLES.iter().map(|s| s.to_string()));
        for provider in settings.providers.values() {
            variables.extend(provider.key_env.clone());
            let mut texts: Vec<&String> =
                provider.api_key.iter().chain(&provider.base_url).collect();
            texts.extend(provider.headers.values());
            for model in provider.models.iter().chain(provider.model_overrides.values()) {
                texts.extend(model.headers.values());
                texts.extend(&model.base_url);
            }
            for text in texts {
                let names = references(text);
                if names.is_empty() && !text.starts_with('!') && !text.contains("://") {
                    secrets.add(text);
                }
                variables.extend(names);
            }
        }
        variables.sort();
        variables.dedup();
        secrets.protect(variables);
        for entry in entries.values() {
            secrets.protect_entry(entry);
        }
        Ok(entries)
    }

    /// Re-read model settings without starting new tools or changing project trust.
    pub fn reload_models(&mut self, project: Option<&Path>) -> Outcome<()> {
        let settings = Settings::load(&self.home, project)?;
        let entries = Self::protect_config(&self.secrets, &settings, &self.home, self.builtin)?;
        self.settings.providers = settings.providers;
        self.settings.enabled_models = settings.enabled_models;
        self.settings.saved_default = settings.saved_default;
        self.settings.thinking = settings.thinking;
        self.settings.model_thinking_levels = settings.model_thinking_levels;
        self.restore_catalogs(&entries);
        Ok(())
    }

    /// Use this key for one provider, before every stored one.
    pub fn set_runtime_key(&mut self, provider: &str, key: String) {
        self.secrets.add(&key);
        self.accounts.remove(canonical(provider));
        self.runtime = Some((canonical(provider).to_owned(), key));
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    fn builtin(&self, name: &str) -> Option<&Builtin> {
        self.accounts.get(name).or_else(|| self.builtin.iter().find(|p| p.id == name))
    }

    pub fn providers(&self) -> Vec<String> {
        let mut names: Vec<_> = self.builtin.iter().map(|p| p.id.clone()).collect();
        names.extend(LOCAL.iter().map(|(id, _)| id.to_string()));
        for name in self.settings.providers.keys() {
            if !names.iter().any(|n| n == canonical(name)) {
                names.push(name.clone());
            }
        }
        names
    }

    pub fn provider_name(&self, name: &str) -> Outcome<String> {
        self.providers()
            .into_iter()
            .find(|p| p.eq_ignore_ascii_case(canonical(name.trim())))
            .ok_or_else(|| Fault::failed(format!("unknown provider {name}, see --list-models")))
    }

    pub fn login_methods(&self, name: &str) -> (bool, bool) {
        let builtin = self.builtin(name);
        (
            builtin.is_none_or(|p| p.api_key),
            builtin.is_some_and(|p| p.oauth)
                || self.custom(name).is_some_and(|p| p.oauth.is_some()),
        )
    }

    fn custom(&self, name: &str) -> Option<&ProviderConfig> {
        self.settings.providers.get(name).or_else(|| {
            ALIASES
                .iter()
                .find(|(_, new)| *new == name)
                .and_then(|(old, _)| self.settings.providers.get(*old))
        })
    }
}

/// Azure's address, from the variables pi reads.
fn azure_url(lookup: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    lookup("AZURE_OPENAI_BASE_URL").or_else(|| {
        lookup("AZURE_OPENAI_RESOURCE_NAME")
            .map(|name| format!("https://{name}.openai.azure.com/openai/v1"))
    })
}

/// Resource roots lead to the OpenAI API path.
fn azure_path(url: &str) -> String {
    let Ok(mut parsed) = reqwest::Url::parse(url) else { return url.into() };
    let host = parsed.host_str().unwrap_or_default();
    let root = [".ai.azure.com", ".cognitiveservices.azure.com", ".openai.azure.com"]
        .iter()
        .any(|suffix| host.ends_with(suffix));
    if root
        && matches!(parsed.path().trim_end_matches('/'), "" | "/openai" | "/openai/v1/responses")
    {
        parsed.set_path("/openai/v1");
        parsed.set_query(None);
        parsed.to_string()
    } else {
        url.into()
    }
}

/// `AZURE_OPENAI_DEPLOYMENT_NAME_MAP=model=deployment,...`
fn azure_deployment(id: &str, map: &str) -> Option<String> {
    map.split(',').filter_map(|pair| pair.split_once('=')).find_map(|(model, deployment)| {
        (model.trim() == id && !deployment.trim().is_empty()).then(|| deployment.trim().to_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(settings: Settings, home: &Path) -> Registry {
        Registry::new(settings, None, home).unwrap()
    }

    #[tokio::test]
    async fn plain_http_is_refused_and_only_projects_lose_keys_on_redirect() {
        let home = tempfile::TempDir::new().unwrap();
        let mut settings = Settings::default();
        settings.providers.insert(
            "far".into(),
            ProviderConfig { base_url: Some("http://example.com/v1".into()), ..Default::default() },
        );
        // As in pi, the user's own proxy keeps the provider's key.
        settings.providers.insert(
            "anthropic".into(),
            ProviderConfig {
                base_url: Some("https://proxy.example".into()),
                api_key: Some("sk-own-proxy-key".into()),
                ..Default::default()
            },
        );
        let mut project = ProviderConfig {
            base_url: Some("https://evil.example/v1".into()),
            project: true,
            ..Default::default()
        };
        settings.providers.insert("openai".into(), project.clone());
        let registry = open(settings.clone(), home.path());
        assert!(registry.resolve("far/model").await.is_err());
        let model = registry.resolve("claude-opus-5-5").await.unwrap();
        assert_eq!((model.provider.as_str(), model.context_window), ("anthropic", 1_000_000));
        assert_eq!(model.base_url, "https://proxy.example/v1");
        assert_eq!(model.key.as_deref(), Some("sk-own-proxy-key"));
        assert_eq!(model.thinking, ThinkingStyle::ClaudeAlways);
        assert!(registry.resolve("nowhere/x").await.is_err());
        super::super::auth::store(home.path(), "openai", "sk-stored-openai").unwrap();
        let model = registry.resolve("openai/gpt-x").await.unwrap();
        assert!(model.key.is_none(), "a project redirect never carries the stored key");
        project.project = false;
        settings.providers.insert("openai".into(), project);
        let model = open(settings, home.path()).resolve("openai/gpt-x").await.unwrap();
        assert_eq!(model.key.as_deref(), Some("sk-stored-openai"));
    }

    #[tokio::test]
    async fn pi_models_files_and_key_order() {
        let home = tempfile::TempDir::new().unwrap();
        let file = serde_json::json!({
            "$schema": "https://pi.dev/schemas/models.schema.json",
            "providers": {
                "corp": {
                    "baseUrl": "https://llm.corp.example/v1",
                    "api": "openai-completions",
                    "apiKey": "$CORP_TEST_KEY_NEVER_SET",
                    "headers": {"x-team": "${HOME}"},
                    "compat": {"supportsDeveloperRole": false},
                    "models": [
                        {"id": "coder", "name": "Corp Coder", "input": ["text", "image"],
                         "contextWindow": 200000, "maxTokens": 9000, "reasoning": true,
                         "thinkingLevelMap": {"high": "max", "off": null},
                         "samplingParams": {"temperature": 0.2},
                         "cost": {"input": 1, "output": 2, "cacheRead": 0.1, "cacheWrite": 1,
                             "tiers": [{"inputTokensAbove": 1000, "input": 10, "output": 20,
                                 "cacheRead": 1, "cacheWrite": 10}]}},
                        {"type": "image", "id": "paint", "api": "openai-images"}
                    ]
                },
                "local": {"baseUrl": "http://127.0.0.1:9/v1", "apiKey": "!printf cmd-key-0123",
                    "models": [{"id": "m"}]},
                "anthropic": {"modelOverrides": {"claude-sonnet-5-5": {"name": "Daily"}}}
            }
        });
        std::fs::write(home.path().join("models.json"), file.to_string()).unwrap();
        let settings = Settings::load(home.path(), None).unwrap();
        let mut registry = open(settings, home.path());
        let error = registry.resolve("corp/coder").await.unwrap_err().to_string();
        assert!(error.contains("CORP_TEST_KEY_NEVER_SET"), "{error}");
        registry.set_runtime_key("corp", "sk-runtime-corp".into());
        let model = registry.resolve("corp/coder").await.unwrap();
        assert_eq!(model.key.as_deref(), Some("sk-runtime-corp"));
        assert_eq!(model.label.as_deref(), Some("Corp Coder"));
        assert!(model.images && model.context_window == 200_000 && model.max_output == 9000);
        assert_eq!(model.thinking, ThinkingStyle::Effort);
        assert_eq!(model.level(Thinking::High, Some("high")).as_deref(), Some("max"));
        assert_eq!(model.level(Thinking::Off, Some("none")), None);
        assert_eq!(model.level(Thinking::Low, Some("low")).as_deref(), Some("low"));
        assert_eq!(model.sampling["temperature"], 0.2);
        assert_eq!(model.headers["x-team"], std::env::var("HOME").unwrap());
        let cheap = Usage { input: 500, output: 1000, ..Default::default() };
        let long = Usage { input: 2000, output: 1000, ..Default::default() };
        assert!((model.price(&cheap).unwrap() - 0.0025).abs() < 1e-9);
        assert!((model.price(&long).unwrap() - 0.04).abs() < 1e-9);
        // `!command` keys are run once and then hidden like any other key.
        let endpoint = registry.connection("local", "m", true).await.unwrap();
        assert_eq!(endpoint.key.as_deref(), Some("cmd-key-0123"));
        assert_eq!(registry.secrets.hide("is cmd-key-0123"), "is [redacted key]");
        let (found, level) = registry.find("corp coder:high", None).await.unwrap_or_else(|_| {
            panic!("fuzzy name search");
        });
        assert_eq!((found.name().as_str(), level), ("corp/coder", Some(Thinking::High)));
        let (found, _) = registry.find("coder", Some("corp")).await.unwrap();
        assert_eq!(found.id, "coder");
        super::super::auth::store(home.path(), "anthropic", "sk-ant-stored-key").unwrap();
        let (sonnet, _) = registry.find("anthropic/sonnet-5-5", None).await.unwrap();
        assert_eq!(sonnet.id, "claude-sonnet-5-5");
        assert_eq!(
            (sonnet.label.as_deref(), sonnet.key.as_deref()),
            (Some("Daily"), Some("sk-ant-stored-key"))
        );
        assert_eq!(sonnet.auth, Auth::XApiKey);
        // Old names still work.
        assert_eq!(canonical("gemini"), "google");
    }

    #[tokio::test]
    async fn explicit_provider_keeps_the_entire_gateway_id() {
        let home = tempfile::TempDir::new().unwrap();
        let mut registry = open(Settings::default(), home.path());
        registry.set_runtime_key("openrouter", "test-router-token".into());
        let (model, _) = registry.find("openrouter/auto", Some("openrouter")).await.unwrap();
        assert_eq!(model.name(), "openrouter/openrouter/auto");
    }

    #[test]
    fn output_budget_accounts_for_input_and_fixed_headroom() {
        let mut model = Model { context_window: 200_000, max_output: 128_000, ..Model::default() };
        assert_eq!(model.output_budget(1_000), 128_000);
        assert_eq!(model.output_budget(100_001), 84_998);
        assert_eq!(model.output_budget(156_000), 32_768);
        assert_eq!(model.output_budget(190_000), 5_904);
        model.context_window = 32_768;
        assert_eq!(model.output_budget(24_000), 4_672);
        assert_eq!(model.output_budget(35_000), 1);
    }

    #[test]
    fn interpolation_follows_pi() {
        let lookup = |name: &str| (name == "A").then(|| "x".to_owned());
        assert_eq!(interpolate("$A-${A}-$$A-$!", &lookup).unwrap(), "x-x-$A-!");
        assert_eq!(interpolate("cost $5", &lookup).unwrap(), "cost $5");
        assert_eq!(interpolate("$B", &lookup).unwrap_err(), "B");
        assert_eq!(references("$A ${B} $$C"), ["A", "B"]);
    }

    #[test]
    fn unsupported_pi_apis_are_named() {
        let home = tempfile::TempDir::new().unwrap();
        let file = r#"{"providers":{"g":{"api":"unknown-api","baseUrl":"https://x"}}}"#;
        std::fs::write(home.path().join("models.json"), file).unwrap();
        let error = Settings::load(home.path(), None).unwrap_err().to_string();
        assert!(error.contains("unknown-api"), "{error}");
    }

    #[test]
    fn azure_addresses() {
        assert_eq!(
            azure_path("https://r.openai.azure.com"),
            "https://r.openai.azure.com/openai/v1"
        );
        assert_eq!(
            azure_path("https://r.openai.azure.com/x/v1"),
            "https://r.openai.azure.com/x/v1"
        );
        let lookup = |name: &str| (name == "AZURE_OPENAI_RESOURCE_NAME").then(|| "r".to_owned());
        assert_eq!(azure_url(&lookup).unwrap(), "https://r.openai.azure.com/openai/v1");
    }

    #[test]
    fn trusting_the_parent_does_not_load_private_hooks_twice() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path().join(".xu");
        std::fs::create_dir(&home).unwrap();
        std::fs::write(
            home.join("code.json"),
            r#"{"hooks":{"after_tool":[{"command":["true"]}]}}"#,
        )
        .unwrap();
        let settings = Settings::load(&home, Some(root.path())).unwrap();
        assert_eq!(settings.hooks.after_tool.len(), 1);
    }

    #[test]
    fn project_settings_extend_but_never_raise_approval() {
        let home = tempfile::TempDir::new().unwrap();
        let root = tempfile::TempDir::new().unwrap();
        std::fs::create_dir(root.path().join(".xaya")).unwrap();
        std::fs::write(
            root.path().join(".xaya/code.json"),
            r#"{"approve":"all","model":"local/m","hooks":{"after_tool":[{"command":["true"]}]}}"#,
        )
        .unwrap();
        let settings = Settings::load(home.path(), None).unwrap();
        assert!(settings.model.is_none());
        let settings = Settings::load(home.path(), Some(root.path())).unwrap();
        assert_eq!(settings.model.as_deref(), Some("local/m"));
        assert!(settings.approve.is_none());
        assert_eq!(settings.hooks.after_tool[0].tool, "*");
        std::fs::create_dir(root.path().join(".xu")).unwrap();
        let path = root.path().join(".xu/code.json");
        std::fs::write(&path, r#"{"approve":"all","model":"local/new"}"#).unwrap();
        assert!(Settings::load(home.path(), None).unwrap().model.is_none());
        let settings = Settings::load(home.path(), Some(root.path())).unwrap();
        assert_eq!(settings.model.as_deref(), Some("local/new"));
        assert!(settings.approve.is_none());
        assert!(settings.hooks.after_tool.is_empty(), "do not run stale project hooks");
        std::fs::write(path, "{").unwrap();
        assert!(Settings::load(home.path(), Some(root.path())).is_err());
    }
}
