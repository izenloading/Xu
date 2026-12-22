//! Radius exposes an account-specific catalog at /v1/config. It replaces the shipped
//! list, even when an organization has disabled every chat model.
use std::collections::BTreeSet;
use std::time::Duration;

use reqwest::Url;
use serde_json::{Value, json};

use super::{Api, Builtin, Fault, ModelConfig, Outcome, Registry, check_url};
use crate::auth;
use crate::auth::oauth::Flow;

/// Keep only model metadata. A gateway response must never supply commands, request
/// headers, credentials or a different network destination.
fn model_data(raw: &Value) -> Option<Value> {
    let mut result = json!({});
    for key in [
        "id",
        "name",
        "reasoning",
        "thinkingLevelMap",
        "input",
        "cost",
        "contextWindow",
        "maxTokens",
        "promptCache",
        "inputLimits",
    ] {
        if let Some(v) = raw.get(key) {
            result[key] = v.clone();
        }
    }
    let id = result["id"].as_str()?;
    crate::policy::check_model(id).ok()?;
    if result["name"].as_str()?.chars().any(char::is_control)
        || !result["reasoning"].is_boolean()
        || !result["input"].is_array()
        || !result["cost"].is_object()
        || result["contextWindow"].as_u64()? == 0
        || result["maxTokens"].as_u64()? == 0
    {
        return None;
    }
    Some(result)
}

fn endpoint(gateway: &str, advertised: &str) -> Outcome<String> {
    check_url(advertised)?;
    let url = Url::parse(advertised).map_err(|_| Fault::failed("invalid Radius API URL"))?;
    if url.origin().ascii_serialization() != gateway
        || url.query().is_some()
        || url.fragment().is_some()
        || advertised.contains('$')
    {
        return Err(Fault::failed("Radius model URL must stay on the configured gateway"));
    }
    Ok(url.as_str().trim_end_matches('/').to_owned())
}

impl Registry {
    pub(super) fn radius_gateway(&self, name: &str) -> Option<String> {
        let custom = self.custom(name);
        if custom.is_some_and(|p| {
            p.project
                || !p.models.is_empty()
                || p.api.is_some_and(|api| api != Api::PiMessages)
                || p.oauth.is_none() && p.base_url.is_some()
        }) {
            return None;
        }
        if name != "radius" && custom?.oauth.as_deref() != Some("radius") {
            return None;
        }
        match self.flow(name).ok()? {
            Flow::Radius(gateway) => Some(gateway),
            _ => None,
        }
    }

    pub(super) fn restore_catalogs(&mut self, entries: &serde_json::Map<String, Value>) {
        self.accounts.clear();
        let stored = auth::catalogs(&self.home).unwrap_or_default();
        for (name, entry) in entries {
            if self.has_runtime(name) {
                continue;
            }
            let Some(gateway) = self.radius_gateway(name) else { continue };
            if let Some(cached) = stored.get(name) {
                self.apply_catalog(name, &gateway, &cached["models"], None);
            } else if let Some(config) = entry.get("gatewayConfig") {
                self.apply_catalog(name, &gateway, &config["models"], Some(&config["baseUrl"]));
            }
        }
    }

    fn apply_catalog(&mut self, name: &str, gateway: &str, data: &Value, legacy: Option<&Value>) {
        let Some(list) = data.as_array() else { return };
        let mut models = Vec::new();
        let mut seen = BTreeSet::new();
        let mut matching_source = list.is_empty();
        for raw in list {
            if legacy.is_none() && raw["provider"] != name {
                continue;
            }
            let base = legacy.unwrap_or(&raw["baseUrl"]);
            let Some(url) = base.as_str().and_then(|base| endpoint(gateway, base).ok()) else {
                continue;
            };
            matching_source = true;
            if raw["type"].as_str().is_some_and(|kind| kind != "chat") {
                continue;
            }
            if let Some(data) = model_data(raw)
                && let Ok(mut model) = serde_json::from_value::<ModelConfig>(data)
                && seen.insert(model.id.clone())
            {
                model.base_url = Some(url);
                models.push(model);
            }
        }
        if !matching_source {
            return;
        }
        let preferred = self
            .builtin
            .iter()
            .find(|b| b.id == name)
            .map(|b| b.preferred.clone())
            .unwrap_or_default();
        self.accounts.insert(
            name.to_owned(),
            Builtin {
                id: name.to_owned(),
                api: Api::PiMessages,
                base_url: format!("{gateway}/v1"),
                api_key: true,
                oauth: true,
                preferred,
                models,
            },
        );
    }

    /// Use only an explicitly selected gateway and an already resolved key. Never
    /// execute a credential command or rotate a token just to show a model picker.
    pub(crate) async fn radius_models(&self, name: &str, key: &str) -> Outcome<Option<Value>> {
        let Some(gateway) = self.radius_gateway(name) else { return Ok(None) };
        if key.starts_with('!') || key.contains('$') {
            return Ok(None);
        }
        let request = self.http.get(format!("{gateway}/v1/config")).bearer_auth(key);
        let config =
            tokio::time::timeout(Duration::from_secs(5), auth::oauth::gateway_config(request))
                .await
                .map_err(|_| Fault::failed("Radius catalog request timed out"))??;
        let base = endpoint(&gateway, config["baseUrl"].as_str().unwrap_or_default())?;
        let models =
            config["models"].as_array().ok_or_else(|| Fault::failed("invalid Radius catalog"))?;
        let models = models
            .iter()
            .filter_map(model_data)
            .map(|mut model| {
                model["provider"] = json!(name);
                model["api"] = json!("pi-messages");
                model["baseUrl"] = json!(base);
                model
            })
            .collect();
        Ok(Some(Value::Array(models)))
    }

    /// Only discover a missing catalog for a private gateway that the user
    /// requested explicitly. Listing shipped providers remains offline.
    pub async fn discover_catalog(&mut self, name: &str) -> Outcome<()> {
        if self.builtin(name).is_none() && self.radius_gateway(name).is_some() {
            self.refresh_catalog(name).await?;
        }
        Ok(())
    }

    pub async fn refresh_catalog(&mut self, name: &str) -> Outcome<()> {
        let Some(gateway) = self.radius_gateway(name) else { return Ok(()) };
        let entry = auth::load(&self.home)?.remove(name);
        let endpoint = self.connection(name, "", false).await?;
        if let Some(key) = endpoint.key
            && let Some(models) = self.radius_models(name, &key).await?
        {
            // A temporary key must never change the saved account's model list.
            if let Some(entry) = entry.filter(|_| !self.has_runtime(name)) {
                auth::cache_catalog(&self.home, name, &entry, models.clone())?;
            }
            self.apply_catalog(name, &gateway, &models, None);
        }
        Ok(())
    }
}
