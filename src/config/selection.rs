//! Select a provider and a model before resolving any secrets. A runtime key must never
//! influence matching, or be sent to a different endpoint to discover the model it belongs to.

use std::collections::BTreeSet;
use std::time::Duration;

use globset::GlobBuilder;

use super::{Fault, Model, ModelConfig, Outcome, Registry, Thinking, local_url};
use crate::auth;

#[derive(Clone, Copy)]
struct Candidate<'a> {
    provider: &'a str,
    model: &'a ModelConfig,
    label: &'a str,
}

impl Candidate<'_> {
    fn name(&self) -> String {
        format!("{}/{}", self.provider, self.model.id)
    }

    fn matches(&self, lower: &str) -> bool {
        self.model.id.to_lowercase().contains(lower) || self.label.to_lowercase().contains(lower)
    }

    fn rank(&self) -> (bool, String) {
        let id = &self.model.id;
        let dated = id
            .rsplit_once('-')
            .is_some_and(|(_, tail)| tail.len() == 8 && tail.bytes().all(|b| b.is_ascii_digit()));
        (!dated, id.to_lowercase())
    }
}

/// Keep all tied providers for a cycling scope. A single-model selection reports ambiguity.
fn choose<'a>(
    matches: Vec<Candidate<'a>>,
    exact: bool,
    ready: &BTreeSet<String>,
) -> Vec<Candidate<'a>> {
    let usable: Vec<_> = matches.iter().copied().filter(|m| ready.contains(m.provider)).collect();
    let pool = if usable.is_empty() { matches } else { usable };
    let Some(best) = pool.iter().max_by_key(|m| m.rank()).copied() else { return vec![] };
    let mut providers = BTreeSet::new();
    pool.into_iter()
        .filter(|m| (exact || m.model.id == best.model.id) && providers.insert(m.provider))
        .collect()
}

fn suffix(text: &str) -> Option<(&str, Thinking)> {
    let (id, level) = text.rsplit_once(':')?;
    Some((id, Thinking::parse(level)?))
}

impl Registry {
    /// Configured models replace catalog entries with the same id. Only built-in entries
    /// participate in modelOverrides. A Copilot account can restrict the catalog further.
    fn candidates<'a>(
        &'a self,
        provider: &'a str,
        stored: Option<&serde_json::Value>,
    ) -> Vec<Candidate<'a>> {
        let custom = self.custom(provider);
        let configured = custom.map(|p| p.models.as_slice()).unwrap_or_default();
        let mut result: Vec<_> = configured
            .iter()
            .map(|m| Candidate { provider, model: m, label: m.name.as_deref().unwrap_or(&m.id) })
            .collect();
        if let Some(builtin) = self.builtin(provider) {
            let allowed = stored
                .filter(|v| {
                    provider == "github-copilot"
                        && v["type"] == "oauth"
                        && !self.has_runtime(provider)
                })
                .and_then(|v| v["availableModelIds"].as_array());
            for model in &builtin.models {
                if configured.iter().any(|m| m.id == model.id)
                    || allowed
                        .is_some_and(|ids| !ids.iter().any(|id| id.as_str() == Some(&model.id)))
                {
                    continue;
                }
                let label = custom
                    .and_then(|p| p.model_overrides.get(&model.id))
                    .and_then(|m| m.name.as_deref())
                    .or(model.name.as_deref())
                    .unwrap_or(&model.id);
                result.push(Candidate { provider, model, label });
            }
        }
        result
    }

    fn preferred(&self, provider: &str, stored: Option<&serde_json::Value>) -> Option<String> {
        let models = self.candidates(provider, stored);
        let preferred = self.builtin(provider).map(|p| p.preferred.as_str());
        models
            .iter()
            .find(|m| Some(m.model.id.as_str()) == preferred)
            .or_else(|| models.first())
            .map(|m| m.model.id.clone())
    }

    pub fn default_model(&self) -> Outcome<String> {
        if self.local_port.is_some() {
            return Ok("local".into());
        }
        let entries = auth::load(&self.home)?;
        if let Some((provider, id)) = &self.settings.saved_default
            && let Ok(provider) = self.provider_name(provider)
            && self.available(&provider, entries.get(&provider))
            && self.candidates(&provider, entries.get(&provider)).iter().any(|m| m.model.id == *id)
        {
            return Ok(format!("{provider}/{id}"));
        }
        let mut fallback = None;
        for name in self.providers() {
            if local_url(&name).is_some() || !self.available(&name, entries.get(&name)) {
                continue;
            }
            let models = self.candidates(&name, entries.get(&name));
            if let Some(builtin) = self.builtin(&name)
                && let Some(default) = models.iter().find(|m| m.model.id == builtin.preferred)
            {
                return Ok(default.name());
            }
            if fallback.is_none() {
                fallback = models.first().map(Candidate::name);
            }
        }
        Ok(fallback.unwrap_or_else(|| "local".into()))
    }

    pub fn ready(&self) -> Vec<String> {
        let Ok(entries) = auth::load(&self.home) else { return Vec::new() };
        self.providers().into_iter().filter(|p| self.available(p, entries.get(p))).collect()
    }

    /// An exact provider may also be a prefix in a gateway model id. Match the longest
    /// registered prefix, keeping the rest (including slashes and colons) intact.
    fn split_provider<'a>(&self, text: &'a str) -> Option<(String, &'a str)> {
        text.match_indices('/').rev().find_map(|(i, _)| {
            self.provider_name(&text[..i]).ok().map(|p| (p, text[i + 1..].trim()))
        })
    }

    /// A gateway may use a literal model id like "openai/gpt-5". Prefer a matching named
    /// provider when authenticated, then a usable literal id, before any fuzzy match.
    fn matching<'a>(
        &self,
        text: &str,
        all: &[Candidate<'a>],
        ready: &BTreeSet<String>,
        fuzzy: bool,
    ) -> Vec<Candidate<'a>> {
        let raw: Vec<_> =
            all.iter().copied().filter(|m| m.model.id.eq_ignore_ascii_case(text)).collect();
        if let Some((scope, id)) = self.split_provider(text).filter(|(_, id)| !id.is_empty()) {
            let mut own = all.iter().filter(|m| m.provider == scope);
            let named = own
                .clone()
                .find(|m| m.model.id.eq_ignore_ascii_case(id))
                .or_else(|| own.find(|m| m.model.id.eq_ignore_ascii_case(text)))
                .or_else(|| {
                    if !fuzzy {
                        return None;
                    }
                    let lower = id.to_lowercase();
                    all.iter()
                        .filter(|m| m.provider == scope && m.matches(&lower))
                        .max_by_key(|m| m.rank())
                });
            if let Some(named) = named
                && (ready.contains(&scope) || !raw.iter().any(|m| ready.contains(m.provider)))
            {
                return vec![*named];
            }
        }
        if !raw.is_empty() {
            return choose(raw, true, ready);
        }
        if !fuzzy {
            return vec![];
        }
        let lower = text.to_lowercase();
        choose(all.iter().copied().filter(|m| m.matches(&lower)).collect(), false, ready)
    }

    /// Resolve the explicit --models list or pi's enabledModels in declaration order,
    /// retaining the first thinking override for each provider/model pair.
    pub fn scoped_models(&self) -> Outcome<Vec<(String, Option<Thinking>)>> {
        let Some(patterns) =
            self.scope.as_ref().or(self.settings.enabled_models.as_ref()).filter(|p| !p.is_empty())
        else {
            return Ok(Vec::new());
        };
        let entries = auth::load(&self.home)?;
        let providers = self.providers();
        let mut available = Vec::new();
        let mut ready = BTreeSet::new();
        for p in &providers {
            if self.available(p, entries.get(p)) {
                ready.insert(p.clone());
                available.extend(self.candidates(p, entries.get(p)));
            }
        }
        let mut result = Vec::new();
        let mut seen = BTreeSet::new();
        for pattern in patterns {
            let pattern = pattern.trim();
            if pattern.is_empty() {
                continue;
            }
            let glob = pattern.contains(['*', '?', '[']);
            let mut found = self.matching(pattern, &available, &ready, !glob);
            let mut level = None;
            let mut base = pattern;
            if found.is_empty()
                && let Some((id, thinking)) = suffix(pattern)
            {
                base = id;
                level = Some(thinking);
                found = self.matching(base, &available, &ready, !glob);
            }
            if found.is_empty() && glob {
                let matcher = GlobBuilder::new(base)
                    .case_insensitive(true)
                    .literal_separator(true)
                    .build()
                    .map_err(|e| Fault::failed(format!("invalid --models pattern: {e}")))?
                    .compile_matcher();
                found.extend(
                    available
                        .iter()
                        .filter(|m| matcher.is_match(&m.model.id) || matcher.is_match(m.name()))
                        .copied(),
                );
            }
            for m in found {
                let name = m.name();
                if seen.insert(name.clone()) {
                    result.push((name, level));
                }
            }
        }
        Ok(result)
    }

    fn select(
        &self,
        pattern: &str,
        provider: Option<&str>,
        inline_key: bool,
        explicit_thinking: bool,
    ) -> Outcome<(String, Option<Thinking>)> {
        let pattern = pattern.trim();
        let filter = provider.map(|p| self.provider_name(p)).transpose()?;
        if pattern.is_empty() {
            return filter
                .map(|p| (p, None))
                .ok_or_else(|| Fault::failed("a model name is required"));
        }
        let names: Vec<_> = self
            .providers()
            .into_iter()
            .filter(|p| filter.as_ref().is_none_or(|f| f == p))
            .collect();
        let entries = auth::load(&self.home)?;
        let mut ready = BTreeSet::new();
        let mut all = Vec::new();
        for name in &names {
            let stored = entries.get(name);
            if !inline_key && self.available(name, stored) {
                ready.insert(name.clone());
            }
            all.extend(self.candidates(name, stored.filter(|_| !inline_key)));
        }
        let lookup = |text: &str| -> Outcome<Option<String>> {
            // With an explicit provider (including RPC modelId), every slash in an
            // exact id belongs to the model. Gateways may repeat their own name.
            if filter.is_some()
                && let Some(model) = all.iter().find(|m| m.model.id.eq_ignore_ascii_case(text))
            {
                return Ok(Some(model.name()));
            }
            if let Ok(p) = self.provider_name(text.trim_end_matches('/'))
                && filter.as_ref().is_none_or(|f| f == &p)
                && !all.iter().any(|m| m.model.id.eq_ignore_ascii_case(text))
            {
                return Ok(Some(p));
            }
            let matches = self.matching(text, &all, &ready, true);
            match matches.as_slice() {
                [] => Ok(None),
                [only] => Ok(Some(only.name())),
                _ => {
                    let names: Vec<_> = matches.iter().map(Candidate::name).collect();
                    Err(Fault::failed(format!(
                        "model {text} is ambiguous: {}. Use --provider or provider/model",
                        names.join(", ")
                    )))
                },
            }
        };
        // A catalog id ending in ":high" wins over the thinking suffix.
        if let Some(name) = lookup(pattern)? {
            return Ok((name, None));
        }
        if let Some((base, level)) = suffix(pattern)
            && let Some(name) = lookup(base)?
        {
            return Ok((name, Some(level)));
        }

        // Explicit providers may serve newly released or private models outside the catalog.
        let (scope, id) = match self.split_provider(pattern) {
            Some((scope, id)) if filter.as_ref().is_none_or(|f| f == &scope) => (scope, id),
            _ if filter.is_some() => (filter.unwrap_or_default(), pattern),
            _ if pattern.starts_with("claude-") => ("anthropic".into(), pattern),
            _ if !inline_key
                && (self.local_port.is_some() || ready.iter().all(|p| local_url(p).is_some())) =>
            {
                ("local".into(), pattern)
            },
            _ if !inline_key => {
                return Err(Fault::failed(format!(
                    "unknown model {pattern}, use --list-models or provider/model"
                )));
            },
            _ => {
                return Err(Fault::failed(
                    "unknown model for --api-key, use --provider or provider/model",
                ));
            },
        };
        let (id, level) = if !explicit_thinking && let Some((id, level)) = suffix(id) {
            (id, Some(level))
        } else {
            (id, None)
        };
        Ok((format!("{scope}/{id}"), level))
    }

    pub async fn find(
        &self,
        pattern: &str,
        provider: Option<&str>,
    ) -> Outcome<(Model, Option<Thinking>)> {
        let (name, level) = self.select(pattern, provider, false, false)?;
        Ok((self.resolve(&name).await?, level))
    }

    pub async fn initial(
        &mut self,
        pattern: &str,
        provider: Option<&str>,
        key: Option<String>,
        explicit_thinking: bool,
    ) -> Outcome<(Model, Option<Thinking>)> {
        let (name, level) = self.select(pattern, provider, key.is_some(), explicit_thinking)?;
        if let Some(key) = key {
            if key.trim().is_empty() {
                return Err(Fault::failed("--api-key is empty"));
            }
            let provider =
                self.split_provider(&name).map(|(p, _)| p).unwrap_or_else(|| name.clone());
            self.set_runtime_key(&provider, key);
        }
        if let Some(provider) = provider {
            self.discover_catalog(&self.provider_name(provider)?).await?;
        } else if self.custom(&name).is_some() {
            self.discover_catalog(&name).await?;
        }
        Ok((self.resolve(&name).await?, level))
    }

    pub async fn resolve(&self, name: &str) -> Outcome<Model> {
        let (provider, id) = match self.split_provider(name) {
            Some(pair) => pair,
            None if self.provider_name(name).is_ok() => (self.provider_name(name)?, ""),
            None if name.starts_with("claude-") => ("anthropic".into(), name),
            None => ("local".into(), name),
        };
        let mut id = id.to_owned();
        let stored = auth::load(&self.home)?;
        if id.is_empty() {
            id = self.preferred(&provider, stored.get(&provider)).unwrap_or_default();
        }
        if id.is_empty() && self.radius_gateway(&provider).is_some() {
            return Err(Fault::failed(format!(
                "no chat models available for {provider}, run /login {provider} or specify a model"
            )));
        }
        let dynamic = local_url(&provider).is_some()
            && self.custom(&provider).is_none_or(|p| !p.models.iter().any(|m| m.id == id));
        let mut model = self.connection(&provider, &id, false).await?;
        if dynamic || id.is_empty() {
            let listed = self.fetch(&model, Duration::from_secs(10)).await?;
            if id.is_empty() {
                let mut loaded = listed
                    .iter()
                    .filter(|m| {
                        m["loaded"] != false && (m["state"].is_null() || m["state"] == "ready")
                    })
                    .filter_map(|m| m["id"].as_str());
                id = match (loaded.next(), loaded.next()) {
                    (Some(only), None) => only.into(),
                    _ => {
                        return Err(Fault::failed(format!(
                            "name a model as {provider}/MODEL, see --list-models"
                        )));
                    },
                };
                model = self.connection(&provider, &id, false).await?;
            }
            let info = listed.iter().find(|m| m["id"] == id);
            if let Some(entry) = info {
                if let Some(window) = ["context_length", "max_model_len", "max_context_length"]
                    .iter()
                    .find_map(|key| entry[*key].as_u64())
                    .filter(|n| *n > 0)
                {
                    model.context_window = window;
                }
                let has = |key: &str, value: &str| {
                    entry[key].as_array().is_some_and(|a| a.iter().any(|v| v == value))
                };
                model.images = has("input_modalities", "image");
                if has("capabilities", "reasoning") {
                    model.thinking = super::ThinkingStyle::Template;
                }
            } else if !listed.is_empty()
                && !listed.iter().any(|m| {
                    m["id"]
                        .as_str()
                        .and_then(|s| s.strip_prefix(&id))
                        .is_some_and(|s| s.starts_with(':'))
                })
            {
                return Err(Fault::failed(format!("{provider} does not offer {id}")));
            }
        }
        crate::policy::check_model(&model.id)?;
        Ok(model)
    }

    /// An authoritative catalog is sufficient even behind proxies without a GET /models route.
    pub async fn list(&self, provider: &str) -> Outcome<Vec<String>> {
        let provider = self.provider_name(provider)?;
        let entries = auth::load(&self.home)?;
        let known = self.candidates(&provider, entries.get(&provider));
        if !known.is_empty()
            || self.builtin(&provider).is_some()
            || self.radius_gateway(&provider).is_some()
        {
            return Ok(known.into_iter().map(|m| m.model.id.clone()).collect());
        }
        let endpoint = self.connection(&provider, "", false).await?;
        let list = self.fetch(&endpoint, Duration::from_millis(1500)).await?;
        Ok(list.into_iter().filter_map(|m| m["id"].as_str().map(String::from)).collect())
    }

    pub async fn available_models(&self, filter: &str) -> Outcome<Vec<String>> {
        self.search_models(None, filter).await
    }

    /// Catalog metadata for editors. Never resolve a provider's credentials for this query.
    pub(crate) async fn available_profiles(&self) -> Outcome<Vec<Model>> {
        let names = self.available_models("").await?;
        Ok(names
            .iter()
            .filter_map(|name| {
                let (provider, id) = self.split_provider(name)?;
                Some(self.profile(&provider, id).0)
            })
            .collect())
    }

    pub async fn search_models(
        &self,
        provider: Option<&str>,
        filter: &str,
    ) -> Outcome<Vec<String>> {
        let exact = provider.map(|name| self.provider_name(name)).transpose()?;
        let (exact, query) = match (exact, self.provider_name(filter).ok()) {
            (None, Some(p)) => (Some(p), String::new()),
            (p, _) => (p, filter.to_lowercase()),
        };
        let stored = auth::load(&self.home)?;
        let mut names = Vec::new();
        for provider in self.providers() {
            if exact.as_ref().is_some_and(|p| p != &provider)
                || exact.is_none() && !self.available(&provider, stored.get(&provider))
            {
                continue;
            }
            let candidates = self.candidates(&provider, stored.get(&provider));
            if !candidates.is_empty() {
                names.extend(
                    candidates
                        .into_iter()
                        .filter(|m| m.matches(&query) || m.name().to_lowercase().contains(&query))
                        .map(|m| m.name()),
                );
            } else if local_url(&provider).is_some()
                || exact.is_some() && self.builtin(&provider).is_none()
            {
                match self.list(&provider).await {
                    Ok(list) => names.extend(
                        list.into_iter()
                            .map(|id| format!("{provider}/{id}"))
                            .filter(|name| name.to_lowercase().contains(&query)),
                    ),
                    Err(error) if exact.is_some() => return Err(error),
                    Err(_) => (),
                }
            }
        }
        names.sort();
        names.dedup();
        Ok(names)
    }
}
