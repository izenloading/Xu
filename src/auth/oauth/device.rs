//! Device authorization for remote terminals, plus provider-specific token exchanges.
use super::*;

fn seconds(value: &Value, default: u64) -> u64 {
    value.as_u64().or_else(|| value.as_str()?.parse().ok()).unwrap_or(default).clamp(1, 900)
}

impl Flow {
    pub(super) async fn device(
        &self,
        http: &Client,
        notify: Notify,
        enterprise: Option<&str>,
    ) -> Outcome<Value> {
        let domain = enterprise_domain(enterprise.unwrap_or("github.com"))
            .ok_or_else(|| Fault::failed("invalid GitHub Enterprise host"))?;
        let url = match self {
            Self::Codex => "https://auth.openai.com/api/accounts/deviceauth/usercode",
            Self::Copilot => &format!("https://{domain}/login/device/code"),
            Self::Xai => "https://auth.x.ai/oauth2/device/code",
            Self::Meta => "https://auth.meta.com/oidc/device/authorization/",
            Self::Kimi => "https://auth.kimi.com/api/oauth/device_authorization",
            Self::Radius(gateway) => &format!("{gateway}/v1/oauth/device"),
            _ => return Err(Fault::failed("this provider requires browser login")),
        };
        let mut params = json!({"client_id":self.client_id()?});
        if !self.scope().is_empty() && self != &Self::Codex {
            params["scope"] = json!(self.scope());
        }
        if self == &Self::Xai {
            params["referrer"] = json!(env!("CARGO_PKG_NAME"));
        }
        let post = http.post(url).header("user-agent", env!("CARGO_PKG_NAME"));
        let request = if matches!(self, Self::Codex | Self::Copilot) {
            post.json(&params)
        } else {
            post.form(&params)
        };
        let data = send(request).await?.success()?;
        let user_code = field(&data, "user_code")?;
        let (url, endpoint, params) = if self == &Self::Codex {
            (
                "https://auth.openai.com/codex/device".into(),
                "https://auth.openai.com/api/accounts/deviceauth/token".into(),
                json!({"device_auth_id":field(&data,"device_auth_id")?,"user_code":user_code}),
            )
        } else {
            let url = field(&data, "verification_uri_complete")
                .or_else(|_| field(&data, "verification_uri"))?;
            let endpoint = if self == &Self::Copilot {
                format!("https://{domain}/login/oauth/access_token")
            } else {
                self.token_url()
            };
            (
                trusted_url(url)?.to_string(),
                endpoint,
                json!({"grant_type":"urn:ietf:params:oauth:grant-type:device_code","client_id":self.client_id()?,
                    "device_code":field(&data,"device_code")?}),
            )
        };
        notify
            .send(Prompt::Visit { url, code: Some(user_code.into()), manual: None, notice: None })
            .map_err(|_| Fault::Aborted)?;
        let mut interval = seconds(&data["interval"], 5);
        let poll = async {
            loop {
                tokio::time::sleep(Duration::from_secs(interval)).await;
                let post = http.post(&endpoint).header("user-agent", env!("CARGO_PKG_NAME"));
                let request = if matches!(self, Self::Codex | Self::Copilot) {
                    post.json(&params)
                } else {
                    post.form(&params)
                };
                let response = send(request).await?;
                let error = &response.body["error"];
                match error.as_str().or_else(|| error["code"].as_str()) {
                    Some("authorization_pending" | "deviceauth_authorization_pending") => continue,
                    Some("slow_down") => {
                        interval = (interval + 5).max(seconds(&response.body["interval"], 5));
                        continue;
                    },
                    _ if self == &Self::Codex && matches!(response.status, 403 | 404) => continue,
                    Some(_) => return Err(Fault::failed("device sign-in was denied or expired")),
                    None => return response.success(),
                }
            }
        };
        let token =
            tokio::time::timeout(Duration::from_secs(seconds(&data["expires_in"], 900)), poll)
                .await
                .map_err(|_| Fault::failed("device code expired"))??;
        match self {
            Self::Codex=>self.exchange(http,json!({
                "grant_type":"authorization_code","code":field(&token,"authorization_code")?,
                "code_verifier":field(&token,"code_verifier")?,"redirect_uri":"https://auth.openai.com/deviceauth/callback"
            }),&Value::Null).await,
            Self::Copilot=>copilot(http,field(&token,"access_token")?,enterprise).await,
            Self::Meta=>meta(http,field(&token,"access_token")?).await,
            _=>self.credential(&token,&Value::Null,&self.client_id()?),
        }
    }
}

pub(super) async fn meta(http: &Client, identity: &str) -> Outcome<Value> {
    let data = send(
        http.post("https://api.meta.ai/muse-code/key")
            .bearer_auth(identity)
            .header("x-api-version", "1.0.0")
            .json(&json!({})),
    )
    .await?
    .success()?;
    Ok(
        json!({"type":"oauth","access":field(&data,"api_key")?,"refresh":identity,"expires":now()+86_400_000}),
    )
}

fn enterprise_domain(domain: &str) -> Option<&str> {
    let host = domain.trim_start_matches("https://").trim_end_matches('/');
    (!host.is_empty()
        && host.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-')))
    .then_some(host)
}

pub(crate) fn copilot_url(entry: &Value) -> Option<String> {
    if let Some(host) =
        entry["access"].as_str()?.split(';').find_map(|v| v.strip_prefix("proxy-ep=proxy."))
        && host.ends_with(".githubcopilot.com")
        && enterprise_domain(host) == Some(host)
    {
        return Some(format!("https://api.{host}"));
    }
    enterprise_domain(entry["enterpriseUrl"].as_str()?)
        .map(|host| format!("https://copilot-api.{host}"))
}

fn copilot_headers(request: RequestBuilder) -> RequestBuilder {
    request
        .header("user-agent", "GitHubCopilotChat/0.35.0")
        .header("editor-version", "vscode/1.107.0")
        .header("editor-plugin-version", "copilot-chat/0.35.0")
        .header("copilot-integration-id", "vscode-chat")
}

fn offered(data: &Value, individual: bool) -> Outcome<Vec<&str>> {
    let models =
        data["data"].as_array().ok_or_else(|| Fault::failed("invalid Copilot model list"))?;
    let allowed = |fallback: bool| {
        models
            .iter()
            .filter(|model| {
                let policy = &model["policy"]["state"];
                model["capabilities"]["supports"]["tool_calls"] != false
                    && model["capabilities"]["type"] != "decisions"
                    && if fallback {
                        policy == "enabled"
                    } else {
                        model["model_picker_enabled"] == true && policy != "disabled"
                    }
            })
            .filter_map(|model| model["id"].as_str())
            .collect::<Vec<_>>()
    };
    let ids = allowed(false);
    Ok(if ids.is_empty() && individual { allowed(true) } else { ids })
}

pub(super) async fn copilot(
    http: &Client,
    github: &str,
    enterprise: Option<&str>,
) -> Outcome<Value> {
    let domain = enterprise_domain(enterprise.unwrap_or("github.com"))
        .ok_or_else(|| Fault::failed("invalid GitHub Enterprise host"))?;
    let token = send(copilot_headers(
        http.get(format!("https://api.{domain}/copilot_internal/v2/token")).bearer_auth(github),
    ))
    .await?
    .success()?;
    let access = field(&token, "token")?;
    let expiry =
        token["expires_at"].as_u64().ok_or_else(|| Fault::failed("missing Copilot expiry"))?;
    let mut entry = json!({"type":"oauth","access":access,"refresh":github,"expires":expiry.saturating_mul(1000).saturating_sub(300_000)});
    if enterprise.is_some() {
        entry["enterpriseUrl"] = json!(domain);
    }
    let base =
        copilot_url(&entry).unwrap_or_else(|| "https://api.individual.githubcopilot.com".into());
    let models = send(
        copilot_headers(http.get(format!("{base}/models")).bearer_auth(access))
            .header("x-github-api-version", "2026-06-01"),
    )
    .await?
    .success()?;
    entry["availableModelIds"] =
        json!(offered(&models, base == "https://api.individual.githubcopilot.com")?);
    Ok(entry)
}
