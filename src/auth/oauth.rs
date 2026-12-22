//! Native login and token rotation for pi-compatible subscription records.
//! Never derive a provider's token endpoint from a model proxy.
mod browser;
mod device;
mod google;
pub(crate) use device::copilot_url;

use std::path::Path;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use reqwest::header::HeaderMap;
use reqwest::{Client, RequestBuilder, Url};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};

use super::{Fault, Outcome, now};
use crate::config::Registry;

#[derive(Clone, Copy, PartialEq, Eq, Debug, clap::ValueEnum)]
pub enum Method {
    #[value(name = "api-key")]
    Key,
    Browser,
    #[value(name = "device-code")]
    Device,
    #[value(name = "copy-code")]
    Copy,
    AwsProfile,
    CredentialChain,
    Adc,
    ServiceAccount,
    Enterprise,
}

impl Method {
    pub fn label(self) -> &'static str {
        match self {
            Self::Key => "API key",
            Self::Browser => "Sign in with browser",
            Self::Device => "Sign in with device code",
            Self::Copy => "Sign in with copy code",
            Self::AwsProfile => "AWS profile",
            Self::CredentialChain => "AWS credential chain",
            Self::Adc => "Google Application Default Credentials",
            Self::ServiceAccount => "Google service account file",
            Self::Enterprise => "GitHub Enterprise device code",
        }
    }
}

/// Delivered to the UI only. Do not log sign-in URLs or codes in sessions.
pub enum Prompt {
    Visit {
        url: String,
        code: Option<String>,
        manual: Option<oneshot::Sender<String>>,
        notice: Option<&'static str>,
    },
    Input {
        label: &'static str,
        answer: oneshot::Sender<String>,
    },
}

type Notify = mpsc::UnboundedSender<Prompt>;

async fn ask(notify: &Notify, label: &'static str) -> Outcome<String> {
    let (answer, rx) = oneshot::channel();
    notify.send(Prompt::Input { label, answer }).map_err(|_| Fault::Aborted)?;
    let text = rx.await.map_err(|_| Fault::Aborted)?;
    let text = text.trim();
    if text.is_empty() || text.chars().any(char::is_control) {
        return Err(Fault::failed(format!("missing or invalid {label}")));
    }
    Ok(text.into())
}

#[derive(PartialEq, Eq)]
pub(crate) enum Flow {
    ChatGpt,
    Codex,
    Anthropic,
    OpenRouter,
    Google,
    Copilot,
    Kimi,
    Xai,
    Meta,
    Radius(String),
}

struct Response {
    status: u16,
    headers: HeaderMap,
    body: Value,
}

impl Response {
    fn success(self) -> Outcome<Value> {
        if (200..300).contains(&self.status) && self.body.is_object() {
            return Ok(self.body);
        }
        // Token responses can include secrets in both the body and the URL.
        Err(Fault::failed(format!("sign-in request failed (HTTP {})", self.status)))
    }
}

async fn send(request: RequestBuilder) -> Outcome<Response> {
    let mut response = request
        .timeout(Duration::from_secs(30))
        .header("accept", "application/json")
        .send()
        .await
        .map_err(|_| Fault::failed("could not reach the sign-in service"))?;
    let mut bytes = Vec::new();
    while let Some(chunk) =
        response.chunk().await.map_err(|_| Fault::failed("sign-in response interrupted"))?
    {
        if bytes.len() + chunk.len() > 4 * 1024 * 1024 {
            return Err(Fault::failed("sign-in response too large"));
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(Response {
        status: response.status().as_u16(),
        headers: response.headers().clone(),
        body: serde_json::from_slice(&bytes).unwrap_or_default(),
    })
}

pub(crate) async fn gateway_config(request: RequestBuilder) -> Outcome<Value> {
    let response = send(request).await.map_err(|_| Fault::failed("cannot reach Radius catalog"))?;
    if !(200..300).contains(&response.status) {
        return Err(Fault::failed(format!("Radius catalog returned HTTP {}", response.status)));
    }
    Ok(response.body)
}

fn field<'a>(data: &'a Value, name: &str) -> Outcome<&'a str> {
    data[name]
        .as_str()
        .filter(|s| !s.trim().is_empty() && !s.chars().any(char::is_control))
        .ok_or_else(|| Fault::failed(format!("missing or invalid {name} in sign-in response")))
}

fn random() -> Outcome<String> {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).map_err(|_| Fault::failed("cannot generate sign-in nonce"))?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn trusted_url(input: &str) -> Outcome<Url> {
    Url::parse(input)
        .ok()
        .filter(|url| {
            url.username().is_empty()
                && url.password().is_none()
                && (url.scheme() == "https"
                    || url.scheme() == "http"
                        && matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]")))
        })
        .ok_or_else(|| Fault::failed("invalid sign-in URL"))
}

impl Registry {
    pub fn methods(&self, name: &str) -> Outcome<Vec<Method>> {
        let (key, oauth) = self.login_methods(name);
        let mut methods = Vec::new();
        if oauth {
            methods.extend_from_slice(match self.flow(name)? {
                Flow::Codex | Flow::Radius(_) => &[Method::Browser, Method::Device][..],
                Flow::Anthropic => &[Method::Browser, Method::Copy][..],
                Flow::Copilot => &[Method::Device, Method::Enterprise][..],
                Flow::Kimi | Flow::Xai | Flow::Meta => &[Method::Device][..],
                _ => &[Method::Browser][..],
            });
        }
        if key {
            methods.push(Method::Key);
        }
        match name {
            "amazon-bedrock" => methods.extend([Method::AwsProfile, Method::CredentialChain]),
            "google-vertex" => methods.extend([Method::Adc, Method::ServiceAccount]),
            _ => (),
        }
        Ok(methods)
    }

    async fn login_key(&self, name: &str, method: Method, notify: Notify) -> Outcome<()> {
        let mut entry = json!({"type":"api_key"});
        if method == Method::Key {
            let key = ask(&notify, "API key (or !command)").await?;
            entry["key"] = json!(key);
        }
        let fields: &[&str] = match (name, method) {
            ("amazon-bedrock", Method::AwsProfile) => &["AWS_PROFILE"],
            ("google-vertex", Method::Adc) => &["GOOGLE_CLOUD_PROJECT", "GOOGLE_CLOUD_LOCATION"],
            ("google-vertex", Method::ServiceAccount) => {
                &["GOOGLE_CLOUD_PROJECT", "GOOGLE_CLOUD_LOCATION", "GOOGLE_APPLICATION_CREDENTIALS"]
            },
            ("cloudflare-workers-ai", _) => &["CLOUDFLARE_ACCOUNT_ID"],
            ("cloudflare-ai-gateway", _) => &["CLOUDFLARE_ACCOUNT_ID", "CLOUDFLARE_GATEWAY_ID"],
            _ => &[],
        };
        if fields.is_empty()
            && method == Method::Key
            && !matches!(name, "amazon-bedrock" | "google-vertex")
        {
            self.secrets.protect_entry(&entry);
            let key = field(&entry, "key")?;
            let catalog = self.radius_models(name, key).await.ok().flatten();
            let entry = super::store_key(self.home(), name, key)?;
            if let Some(models) = catalog {
                super::cache_catalog(self.home(), name, &entry, models)?;
            }
        } else {
            for &key in fields {
                entry["env"][key] = json!(match std::env::var(key)
                    .ok()
                    .filter(|v| !v.trim().is_empty() && method == Method::Key)
                {
                    Some(value) => value,
                    None => ask(&notify, key).await?,
                });
            }
            self.secrets.protect_entry(&entry);
            super::replace(self.home(), name, entry)?;
        }
        self.clear_key_cache();
        Ok(())
    }

    pub async fn login(&self, name: &str, method: Method, notify: Notify) -> Outcome<()> {
        if !self.methods(name)?.contains(&method) {
            return Err(Fault::failed(format!("unsupported login method for {name}")));
        }
        if matches!(
            method,
            Method::Key
                | Method::AwsProfile
                | Method::CredentialChain
                | Method::Adc
                | Method::ServiceAccount
        ) {
            return self.login_key(name, method, notify).await;
        }
        let flow = self.flow(name)?;
        let client = crate::provider::client()?;
        let entry = tokio::time::timeout(Duration::from_secs(15 * 60), async {
            if matches!(method, Method::Device | Method::Enterprise) {
                let domain = if method == Method::Enterprise {
                    Some(ask(&notify, "GitHub Enterprise domain").await?)
                } else {
                    None
                };
                flow.device(&client, notify, domain.as_deref()).await
            } else {
                flow.browser(&client, self.home(), method, notify).await
            }
        })
        .await
        .map_err(|_| Fault::failed("sign-in timed out"))??;
        self.secrets.protect_entry(&entry);
        // Catalog discovery is optional. Users can retry with /reload while
        // keeping a successful login if the catalog service is unavailable.
        let catalog = self.radius_models(name, field(&entry, "access")?).await.ok().flatten();
        super::store_oauth(self.home(), name, entry.clone())?;
        if let Some(models) = catalog {
            super::cache_catalog(self.home(), name, &entry, models)?;
        }
        self.clear_key_cache();
        Ok(())
    }
}

// Public client identifiers, never client secrets.
impl Flow {
    pub(crate) fn radius(url: &str) -> Outcome<Self> {
        Ok(Self::Radius(trusted_url(url)?.origin().ascii_serialization()))
    }

    fn client_id(&self) -> Outcome<String> {
        Ok(match self {
            Self::ChatGpt => "dynamic_agent_client",
            Self::Codex => "app_EMoamEEZ73f0CkXaXp7hrann",
            Self::Anthropic => "9d1c250a-e61b-44d9-88ed-5944d1962f5e",
            Self::OpenRouter => "",
            Self::Google => return google::client_id(),
            Self::Copilot => "Iv1.b507a08c87ecfe98",
            Self::Kimi => "17e5f671-d194-4dfb-9706-5516cb48c098",
            Self::Xai => "b1a00492-073a-47ea-816f-4c329264a828",
            Self::Meta => "1031625952748946",
            Self::Radius(_) => "pi-gateway",
        }
        .into())
    }

    fn token_url(&self) -> String {
        match self {
            Self::ChatGpt => "https://auth.openai.com/api/accounts/oauth/token",
            Self::Codex => "https://auth.openai.com/oauth/token",
            Self::Anthropic => "https://platform.claude.com/v1/oauth/token",
            Self::OpenRouter => "https://openrouter.ai/api/v1/auth/keys",
            Self::Google => "https://oauth2.googleapis.com/token",
            Self::Copilot => "https://github.com/login/oauth/access_token",
            Self::Kimi => "https://auth.kimi.com/api/oauth/token",
            Self::Xai => "https://auth.x.ai/oauth2/token",
            Self::Meta => "https://auth.meta.com/oidc/device/token/",
            Self::Radius(gateway) => return format!("{gateway}/v1/oauth/token"),
        }
        .into()
    }

    fn scope(&self) -> &'static str {
        match self {
            Self::ChatGpt => {
                "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct"
            },
            Self::Codex => "openid profile email offline_access",
            Self::Anthropic => {
                "org:create_api_key user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload"
            },
            Self::Copilot => "read:user",
            Self::Google => {
                "openid email profile https://www.googleapis.com/auth/generative-language.peruserquota"
            },
            Self::Xai => "openid profile email offline_access grok-cli:access api:access",
            Self::Radius(_) => "gateway offline_access",
            _ => "",
        }
    }

    fn credential(&self, token: &Value, previous: &Value, client_id: &str) -> Outcome<Value> {
        let access = field(token, "access_token")?;
        let refresh =
            if token.get("refresh_token").is_none() && matches!(self, Self::Xai | Self::Google) {
                field(previous, "refresh")?
            } else {
                field(token, "refresh_token")?
            };
        let seconds = token["expires_in"]
            .as_u64()
            .or_else(|| matches!(self, Self::Xai | Self::Google).then_some(3600))
            .filter(|s| *s > 0)
            .ok_or_else(|| Fault::failed("invalid token expiration"))?;
        let skew = match self {
            Self::ChatGpt => 180,
            Self::Anthropic | Self::Xai => 300,
            Self::Radius(_) | Self::Google => 60,
            _ => 0,
        };
        let expires = now().saturating_add((seconds - skew.min(seconds / 2)).saturating_mul(1000));
        let mut entry = json!({"type":"oauth","access":access,"refresh":refresh,"expires":expires});
        match self {
            Self::ChatGpt => {
                let scopes: Vec<_> = field(token, "scope")?.split_whitespace().collect();
                if !scopes.contains(&"chatgpt.tokens.use.direct") {
                    return Err(Fault::failed("ChatGPT did not grant direct token access"));
                }
                entry["scopes"] = json!(scopes);
                entry["clientId"] = json!(client_id);
            },
            Self::Codex => {
                let id = codex_account_id(access)
                    .ok_or_else(|| Fault::failed("missing ChatGPT account id"))?;
                entry["accountId"] = json!(id);
            },
            Self::Radius(gateway) => {
                entry["gateway"] = json!(gateway);
                if let Some(config) = previous.get("gatewayConfig") {
                    entry["gatewayConfig"] = config.clone();
                }
                if let Some(scope) = token.get("scope") {
                    entry["scope"] = scope.clone();
                }
            },
            _ => {},
        }
        Ok(entry)
    }

    async fn exchange(&self, http: &Client, mut params: Value, previous: &Value) -> Outcome<Value> {
        let client_id = if self == &Self::ChatGpt {
            params["resource"] = json!("https://api.openai.com/v1");
            if previous.is_null() {
                field(&params, "client_id")?.to_owned()
            } else {
                field(previous, "clientId")?.to_owned()
            }
        } else {
            self.client_id()?
        };
        if !client_id.is_empty() {
            params["client_id"] = json!(client_id);
        }
        let post = http.post(self.token_url());
        let request = if matches!(self, Self::Anthropic | Self::OpenRouter) {
            post.json(&params)
        } else {
            post.form(&params)
        };
        let data = send(request).await?.success()?;
        if self == &Self::OpenRouter {
            return Ok(
                json!({"type":"oauth","access":field(&data,"key")?,"refresh":"","expires":9007199254740991u64}),
            );
        }
        if self == &Self::ChatGpt && previous.is_null() {
            field(&data, "id_token")?;
        }
        self.credential(&data, previous, &client_id)
    }

    pub(crate) async fn refresh(&self, http: &Client, old: &Value) -> Outcome<Value> {
        let refresh = field(old, "refresh")?;
        let mut next = match self {
            Self::Copilot => device::copilot(http, refresh, old["enterpriseUrl"].as_str()).await?,
            Self::Meta => device::meta(http, refresh).await?,
            Self::OpenRouter => return Err(Fault::failed("run /login openrouter")),
            Self::Google => google::refresh(http, old, refresh).await?,
            Self::Radius(gateway) if old["gateway"].as_str().is_some_and(|url| url != gateway) => {
                return Err(Fault::failed("Radius gateway changed, sign in again"));
            },
            _ => {
                self.exchange(
                    http,
                    json!({"grant_type":"refresh_token","refresh_token":refresh}),
                    old,
                )
                .await?
            },
        };
        if let Some(env) = old.get("env") {
            next["env"] = env.clone();
        }
        Ok(next)
    }
}

/// Routing metadata only. The API authenticates the bearer token.
pub(crate) fn codex_account_id(token: &str) -> Option<String> {
    let data = URL_SAFE_NO_PAD.decode(token.split('.').nth(1)?).ok()?;
    let payload: Value = serde_json::from_slice(&data).ok()?;
    payload["https://api.openai.com/auth"]["chatgpt_account_id"]
        .as_str()
        .filter(|v| !v.is_empty())
        .map(String::from)
}
