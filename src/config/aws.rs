//! Bedrock bearer/profile selection and SigV4 signing of the exact JSON being sent.
use std::collections::BTreeMap;
use std::fmt::{self, Write};
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use reqwest::Url;
use ring::hmac;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::process::Command;

use super::connection::{Lookup, command_output};
use super::{Fault, Model, Outcome, Secrets};

#[derive(Clone)]
pub(crate) struct Credentials {
    region: String,
    access: String,
    secret: String,
    session: Option<String>,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials").field("region", &self.region).finish_non_exhaustive()
    }
}

fn profile_file(
    get: Lookup<'_>,
    name: &str,
    default: &str,
    profile: &str,
) -> BTreeMap<String, String> {
    let path = get(name)
        .map(PathBuf::from)
        .or_else(|| Some(PathBuf::from(get("HOME")?).join(".aws").join(default)));
    let mut result = BTreeMap::new();
    if let Some(path) = path
        && let Ok(text) = std::fs::read_to_string(path)
    {
        let mut in_section = false;
        for line in text.lines().map(str::trim) {
            if let Some(section) = line.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
                let section = section.strip_prefix("profile ").unwrap_or(section);
                in_section = section == profile;
            } else if in_section && let Some((key, value)) = line.split_once('=') {
                result.insert(key.trim().into(), value.trim().into());
            }
        }
    }
    result
}

async fn credentials(
    get: Lookup<'_>,
    region: String,
    profile: Option<&str>,
    config: &BTreeMap<String, String>,
) -> Outcome<Credentials> {
    if profile.is_none()
        && let (Some(access), Some(secret)) =
            (get("AWS_ACCESS_KEY_ID"), get("AWS_SECRET_ACCESS_KEY"))
    {
        return Ok(Credentials { region, access, secret, session: get("AWS_SESSION_TOKEN") });
    }
    if let Some(profile) = profile
        && !["role_arn", "credential_process", "sso_session", "sso_start_url"]
            .iter()
            .any(|k| config.contains_key(*k))
    {
        let mut file = profile_file(get, "AWS_SHARED_CREDENTIALS_FILE", "credentials", profile);
        if let (Some(access), Some(secret)) =
            (file.remove("aws_access_key_id"), file.remove("aws_secret_access_key"))
        {
            return Ok(Credentials {
                region,
                access,
                secret,
                session: file.remove("aws_session_token"),
            });
        }
    }
    // Use the AWS CLI's provider chain for SSO, role assumption and container credentials.
    let failed = || {
        Fault::failed(
            "cannot resolve AWS credentials, configure AWS CLI v2 or set AWS_BEARER_TOKEN_BEDROCK",
        )
    };
    let mut command = Command::new("aws");
    command.args(["configure", "export-credentials", "--format", "process"]);
    command.env_clear().current_dir(get("HOME").unwrap_or_else(|| "/".into()));
    for name in &[
        "HOME",
        "PATH",
        "AWS_PROFILE",
        "AWS_REGION",
        "AWS_DEFAULT_REGION",
        "AWS_CONFIG_FILE",
        "AWS_SHARED_CREDENTIALS_FILE",
        "AWS_WEB_IDENTITY_TOKEN_FILE",
        "AWS_ROLE_ARN",
        "AWS_ROLE_SESSION_NAME",
        "AWS_CONTAINER_CREDENTIALS_RELATIVE_URI",
        "AWS_CONTAINER_CREDENTIALS_FULL_URI",
        "AWS_CONTAINER_AUTHORIZATION_TOKEN",
        "AWS_CONTAINER_AUTHORIZATION_TOKEN_FILE",
        "AWS_CA_BUNDLE",
        "HTTPS_PROXY",
        "NO_PROXY",
    ] {
        if let Some(value) = get(name) {
            command.env(name, value);
        }
    }
    let text = command_output(&mut command, Duration::from_secs(30)).await.map_err(|_| failed())?;
    let value: Value = serde_json::from_str(&text).map_err(|_| failed())?;
    let read = |key: &str| value[key].as_str().filter(|v| !v.is_empty()).map(String::from);
    Ok(Credentials {
        region,
        access: read("AccessKeyId").ok_or_else(failed)?,
        secret: read("SecretAccessKey").ok_or_else(failed)?,
        session: read("SessionToken"),
    })
}

pub(super) async fn configure(
    model: &mut Model,
    get: Lookup<'_>,
    sign: bool,
    secrets: &Secrets,
) -> Outcome<()> {
    let profile = get("AWS_PROFILE");
    let config = if let Some(name) = profile.as_deref() {
        profile_file(get, "AWS_CONFIG_FILE", "config", name)
    } else {
        BTreeMap::new()
    };
    let host_region = model.base_url.strip_prefix("https://bedrock-runtime.").and_then(|s| {
        s.strip_suffix(".amazonaws.com").or_else(|| s.strip_suffix(".amazonaws.com.cn"))
    });
    let arn_region = model
        .id
        .strip_prefix("arn:aws")
        .and_then(|id| id.split_once(":bedrock:"))
        .and_then(|(_, rest)| rest.split(':').next())
        .map(String::from);
    let region = arn_region
        .or_else(|| get("AWS_REGION"))
        .or_else(|| get("AWS_DEFAULT_REGION"))
        .or_else(|| config.get("region").cloned())
        .unwrap_or_else(|| host_region.unwrap_or("us-east-1").into());
    if region.is_empty()
        || !region.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
    {
        return Err(Fault::failed("invalid AWS region"));
    }
    if host_region.is_some() {
        let suffix = if region.starts_with("cn-") { ".cn" } else { "" };
        model.base_url = format!("https://bedrock-runtime.{region}.amazonaws.com{suffix}");
    }
    if get("AWS_BEDROCK_SKIP_AUTH").as_deref() == Some("1") {
        model.key = None;
    } else if sign && model.key.is_none() {
        let iam = credentials(get, region, profile.as_deref(), &config).await?;
        secrets.add(&iam.access);
        secrets.add(&iam.secret);
        if let Some(token) = &iam.session {
            secrets.add(token);
        }
        model.iam = Some(iam);
    }
    Ok(())
}

pub(crate) fn encode(s: &str) -> String {
    let mut out = String::new();
    for byte in s.bytes() {
        if byte.is_ascii_alphanumeric() || b"-_.~".contains(&byte) {
            out.push(byte as char);
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

fn mac(key: &[u8], value: &str) -> hmac::Tag {
    hmac::sign(&hmac::Key::new(hmac::HMAC_SHA256, key), value.as_bytes())
}

impl Credentials {
    pub(crate) fn sign(
        &self,
        url: &Url,
        body: &str,
        headers: &mut BTreeMap<String, String>,
        time: SystemTime,
    ) -> Outcome<()> {
        let time: chrono::DateTime<chrono::Utc> = time.into();
        let timestamp = time.format("%Y%m%dT%H%M%SZ").to_string();
        let date = &timestamp[..8];
        let scope = format!("{date}/{}/bedrock/aws4_request", self.region);
        let mut host =
            url.host_str().ok_or_else(|| Fault::failed("invalid Bedrock host"))?.to_string();
        if let Some(port) = url.port() {
            let _ = write!(host, ":{port}");
        }
        headers.insert("host".into(), host);
        headers.insert("x-amz-date".into(), timestamp.clone());
        let hash = format!("{:x}", Sha256::digest(body.as_bytes()));
        headers.insert("x-amz-content-sha256".into(), hash.clone());
        if let Some(session) = &self.session {
            headers.insert("x-amz-security-token".into(), session.clone());
        }
        let mut names = Vec::new();
        let mut values = String::new();
        for (name, value) in headers.iter().filter(|(k, _)| {
            matches!(k.as_str(), "host" | "content-type") || k.starts_with("x-amz-")
        }) {
            names.push(name.as_str());
            let _ = writeln!(
                values,
                "{name}:{}",
                value.split_ascii_whitespace().collect::<Vec<_>>().join(" ")
            );
        }
        let names = names.join(";");
        let path = url.path().split('/').map(encode).collect::<Vec<_>>().join("/");
        let mut query =
            url.query_pairs().map(|(k, v)| (encode(&k), encode(&v))).collect::<Vec<_>>();
        query.sort();
        let query =
            query.into_iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&");
        let canonical = format!("POST\n{path}\n{query}\n{values}\n{names}\n{hash}");
        let text = format!(
            "AWS4-HMAC-SHA256\n{timestamp}\n{scope}\n{:x}",
            Sha256::digest(canonical.as_bytes())
        );
        let date_key = mac(format!("AWS4{}", self.secret).as_bytes(), date);
        let region_key = mac(date_key.as_ref(), &self.region);
        let service_key = mac(region_key.as_ref(), "bedrock");
        let signing_key = mac(service_key.as_ref(), "aws4_request");
        let signature: String =
            mac(signing_key.as_ref(), &text).as_ref().iter().map(|b| format!("{b:02x}")).collect();
        headers.insert(
            "authorization".into(),
            format!(
                "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={names}, \
                 Signature={signature}",
                self.access
            ),
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_bedrock_request_matches_the_aws_sdk() {
        // Reference produced by @smithy/signature-v4 with these synthetic credentials.
        let creds = Credentials {
            region: "us-west-2".into(),
            access: "DEMO-ACCESS".into(),
            secret: "demo-secret".into(),
            session: Some("demo-session".into()),
        };
        let url=Url::parse("https://bedrock-runtime.us-west-2.amazonaws.com/model/anthropic.claude-3-5-sonnet-20241022-v2%3A0/converse-stream").unwrap();
        let mut headers = BTreeMap::from([("content-type".into(), "application/json".into())]);
        creds
            .sign(
                &url,
                r#"{"messages":[]}"#,
                &mut headers,
                SystemTime::UNIX_EPOCH + Duration::from_secs(1700000000),
            )
            .unwrap();
        assert_eq!(
            headers["authorization"],
            "AWS4-HMAC-SHA256 Credential=DEMO-ACCESS/20231114/us-west-2/bedrock/aws4_request, \
             SignedHeaders=content-type;host;x-amz-content-sha256;x-amz-date;x-amz-security-token, \
             Signature=e57b5dc37bb125331c5c3144f1b766e631cb87e42d43b37df12ea162508f3d48"
        );
    }
}
