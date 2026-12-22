//! Short-lived cloud credentials. Source assertions and private keys never go to model URLs.
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use reqwest::RequestBuilder;
use ring::rand::SystemRandom;
use ring::signature::{RSA_PKCS1_SHA256, RsaKeyPair};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::process::Command;

use super::connection::{Lookup, command_output};
use super::{Fault, Outcome, Registry};

const GOOGLE_TOKEN: &str = "https://oauth2.googleapis.com/token";
const JWT_GRANT: &str = "urn:ietf:params:oauth:grant-type:jwt-bearer";

pub(super) fn adc_file(get: Lookup<'_>) -> Option<PathBuf> {
    if let Some(path) = get("GOOGLE_APPLICATION_CREDENTIALS") {
        if let Some(rest) = path.strip_prefix("~/") {
            return Some(PathBuf::from(get("HOME")?).join(rest));
        }
        return Some(path.into());
    }
    Some(PathBuf::from(get("HOME")?).join(".config/gcloud/application_default_credentials.json"))
}

fn required<'a>(config: &'a Value, key: &str) -> Outcome<&'a str> {
    config[key]
        .as_str()
        .filter(|v| !v.is_empty())
        .ok_or_else(|| Fault::failed(format!("cloud credentials missing {key}")))
}

fn service_assertion(account: &Value) -> Outcome<String> {
    let failed = || Fault::failed("invalid Google service account private key");
    let key = required(account, "private_key")?
        .lines()
        .filter(|l| !l.starts_with("-----"))
        .collect::<String>();
    let pkcs8 = STANDARD.decode(key).map_err(|_| failed())?;
    let signing = RsaKeyPair::from_pkcs8(&pkcs8).map_err(|_| failed())?;
    let mut header = json!({"alg":"RS256","typ":"JWT"});
    if let Some(id) = account.get("private_key_id") {
        header["kid"] = id.clone();
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    let body = json!({"iss":required(account,"client_email")?,"scope":"https://www.googleapis.com/auth/cloud-platform",
        "aud":GOOGLE_TOKEN,"iat":now,"exp":now+3600});
    let input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header.to_string()),
        URL_SAFE_NO_PAD.encode(body.to_string())
    );
    let mut sig = vec![0; signing.public().modulus_len()];
    signing
        .sign(&RSA_PKCS1_SHA256, &SystemRandom::new(), input.as_bytes(), &mut sig)
        .map_err(|_| failed())?;
    Ok(format!("{input}.{}", URL_SAFE_NO_PAD.encode(sig)))
}

async fn exchange(request: RequestBuilder) -> Outcome<(String, u64)> {
    let failed = || Fault::failed("cloud token exchange failed");
    let mut response =
        request.timeout(Duration::from_secs(30)).send().await.map_err(|_| failed())?;
    if !response.status().is_success() {
        return Err(Fault::failed(format!(
            "cloud token exchange failed (HTTP {})",
            response.status().as_u16()
        )));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| failed())? {
        if bytes.len() + chunk.len() > 1024 * 1024 {
            return Err(failed());
        }
        bytes.extend_from_slice(&chunk);
    }
    let token: Value = serde_json::from_slice(&bytes).map_err(|_| failed())?;
    Ok((required(&token, "access_token")?.into(), token["expires_in"].as_u64().unwrap_or(0)))
}

impl Registry {
    async fn vertex_token(&self, bytes: &[u8], get: Lookup<'_>) -> Outcome<(String, u64)> {
        let adc: Value = serde_json::from_slice(bytes)
            .map_err(|_| Fault::failed("invalid Google application credentials"))?;
        let params = match required(&adc, "type")? {
            "authorized_user" => {
                json!({"grant_type":"refresh_token","client_id":required(&adc,"client_id")?,
                "client_secret":required(&adc,"client_secret")?,"refresh_token":required(&adc,"refresh_token")?})
            },
            "service_account" => {
                json!({"grant_type":JWT_GRANT,"assertion":service_assertion(&adc)?})
            },
            "external_account" | "impersonated_service_account" => {
                let path = adc_file(get).ok_or_else(|| {
                    Fault::failed("provide Google Application Default Credentials")
                })?;
                let mut cmd = Command::new("gcloud");
                cmd.args(["auth", "application-default", "print-access-token", "--quiet"])
                    .env_clear()
                    .current_dir(get("HOME").unwrap_or_else(|| "/".into()))
                    .env("GOOGLE_APPLICATION_CREDENTIALS", path);
                for name in ["PATH", "HOME", "CLOUDSDK_CONFIG", "HTTPS_PROXY", "NO_PROXY"] {
                    if let Some(v) = get(name) {
                        cmd.env(name, v);
                    }
                }
                let token =
                    command_output(&mut cmd, Duration::from_secs(30)).await.map_err(|_| {
                        Fault::failed(
                            "gcloud could not resolve Google Application Default Credentials",
                        )
                    })?;
                return Ok((token, 300));
            },
            _ => return Err(Fault::failed("unknown Google application credential type")),
        };
        exchange(self.http.post(GOOGLE_TOKEN).form(&params)).await
    }

    async fn federated_token(&self, bytes: &[u8], get: Lookup<'_>) -> Outcome<(String, u64)> {
        let assertion = std::str::from_utf8(bytes)
            .ok()
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.len() <= 16 * 1024)
            .ok_or_else(|| Fault::failed("invalid Anthropic identity token file"))?;
        let mut body = json!({"grant_type":JWT_GRANT,"assertion":assertion,
            "federation_rule_id":get("ANTHROPIC_FEDERATION_RULE_ID"),"organization_id":get("ANTHROPIC_ORGANIZATION_ID")});
        for (name, field) in [
            ("ANTHROPIC_SERVICE_ACCOUNT_ID", "service_account_id"),
            ("ANTHROPIC_WORKSPACE_ID", "workspace_id"),
        ] {
            if let Some(value) = get(name) {
                body[field] = value.into();
            }
        }
        exchange(
            self.http
                .post("https://api.anthropic.com/v1/oauth/token")
                .header("anthropic-beta", "oauth-2025-04-20,oidc-federation-2026-04-01")
                .json(&body),
        )
        .await
    }

    pub(super) async fn cloud_token(&self, provider: &str, get: Lookup<'_>) -> Outcome<String> {
        let path = match provider {
            "google-vertex" => adc_file(get),
            "anthropic" => get("ANTHROPIC_IDENTITY_TOKEN_FILE").map(PathBuf::from),
            _ => None,
        }
        .ok_or_else(|| Fault::failed(format!("missing {provider} credentials file")))?;
        let bytes = std::fs::read(path)
            .map_err(|_| Fault::failed(format!("cannot read {provider} credentials file")))?;
        let key = format!("{provider}/{:x}", Sha256::digest(&bytes));
        let mut cache = self.cloud_tokens.lock().await;
        cache.retain(|_, (expiry, _)| *expiry > Instant::now());
        if let Some((_, token)) = cache.get(&key) {
            return Ok(token.clone());
        }
        let (token, seconds) = match provider {
            "google-vertex" => self.vertex_token(&bytes, get).await?,
            _ => self.federated_token(&bytes, get).await?,
        };
        if seconds > 60 {
            let expiry = Instant::now() + Duration::from_secs(seconds.min(3600) - 60);
            cache.insert(key, (expiry, token.clone()));
        }
        Ok(token)
    }
}
