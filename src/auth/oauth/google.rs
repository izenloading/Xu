//! Google AI Ultra uses a Desktop application client and DPoP-bound refresh tokens.
//! Client credentials belong to this installation. Never embed another application's secret.
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use sha2::{Digest, Sha256};

use super::*;

fn desktop_client(get: impl Fn(&str) -> Option<String>) -> Outcome<(String, String)> {
    // Keep each client ID paired with its own secret during migration.
    let pair = match (get("XU_GOOGLE_CLIENT_ID"), get("XU_GOOGLE_CLIENT_SECRET")) {
        (None, None) => (get("XAYA_GOOGLE_CLIENT_ID"), get("XAYA_GOOGLE_CLIENT_SECRET")),
        current => current,
    };
    match pair {
        (Some(id), Some(secret)) if !id.trim().is_empty() && !secret.trim().is_empty() => {
            Ok((id, secret))
        },
        _ => Err(Fault::failed(
            "set XU_GOOGLE_CLIENT_ID and XU_GOOGLE_CLIENT_SECRET for your Google Desktop OAuth client",
        )),
    }
}

fn config() -> Outcome<(String, String)> {
    desktop_client(|name| std::env::var(name).ok())
}

pub(super) fn client_id() -> Outcome<String> {
    Ok(config()?.0)
}

fn keypair() -> Outcome<Value> {
    let mut secret = [0u8; 32];
    let key = loop {
        getrandom::fill(&mut secret)
            .map_err(|_| Fault::failed("cannot generate a Google sign-in key"))?;
        if let Ok(key) = SigningKey::from_slice(&secret) {
            break key;
        }
    };
    let point = key.verifying_key().to_encoded_point(false);
    Ok(json!({"kty":"EC","crv":"P-256","d":URL_SAFE_NO_PAD.encode(secret),
        "x":URL_SAFE_NO_PAD.encode(point.x().unwrap()),"y":URL_SAFE_NO_PAD.encode(point.y().unwrap())}))
}

fn proof(key: &Value, id: &str, nonce: Option<&str>, time: u64) -> Outcome<String> {
    let invalid = || Fault::failed("invalid Google sign-in key, run /login google-ai-ultra");
    let secret = URL_SAFE_NO_PAD.decode(field(key, "d")?).map_err(|_| invalid())?;
    let signing = SigningKey::from_slice(&secret).map_err(|_| invalid())?;
    let point = signing.verifying_key().to_encoded_point(false);
    let x = URL_SAFE_NO_PAD.encode(point.x().unwrap());
    let y = URL_SAFE_NO_PAD.encode(point.y().unwrap());
    if key["kty"] != "EC" || key["crv"] != "P-256" || key["x"] != x || key["y"] != y {
        return Err(invalid());
    }
    let header =
        json!({"typ":"dpop+jwt","alg":"ES256","jwk":{"kty":"EC","crv":"P-256","x":x,"y":y}});
    let mut claims = json!({"jti":id,"htm":"POST","htu":Flow::Google.token_url(),"iat":time});
    if let Some(nonce) = nonce {
        claims["nonce"] = json!(nonce);
    }
    let input = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header.to_string()),
        URL_SAFE_NO_PAD.encode(claims.to_string())
    );
    let signature: Signature = signing.sign(input.as_bytes());
    Ok(format!("{input}.{}", URL_SAFE_NO_PAD.encode(signature.to_bytes())))
}

async fn post(http: &Client, mut params: Value, proof: String) -> Outcome<Response> {
    let (id, secret) = config()?;
    params["client_id"] = json!(id);
    params["client_secret"] = json!(secret);
    send(http.post(Flow::Google.token_url()).header("dpop", proof).form(&params)).await
}

pub(super) async fn exchange(http: &Client, params: Value, nonce: &str) -> Outcome<Value> {
    let key = keypair()?;
    let jti = URL_SAFE_NO_PAD.encode(Sha256::digest(field(&params, "code")?.as_bytes()));
    let data = post(http, params, proof(&key, &jti, None, now() / 1000)?).await?.success()?;
    let quota = "https://www.googleapis.com/auth/generative-language.peruserquota";
    if !field(&data, "scope")?.split_whitespace().any(|s| s == quota) {
        return Err(Fault::failed("Google AI Ultra quota access was not granted"));
    }
    // Only accept the ID token returned directly by the Google token endpoint over TLS.
    let claims: Value = field(&data, "id_token")?
        .split('.')
        .nth(1)
        .and_then(|v| URL_SAFE_NO_PAD.decode(v).ok())
        .and_then(|v| serde_json::from_slice(&v).ok())
        .unwrap_or_default();
    let client = client_id()?;
    if !matches!(
        claims["iss"].as_str(),
        Some("https://accounts.google.com" | "accounts.google.com")
    ) || claims["aud"] != client
        || claims["nonce"] != nonce
        || claims["exp"].as_u64().unwrap_or(0) <= now() / 1000 - 60
    {
        return Err(Fault::failed("invalid sign-in response from Google"));
    }
    let mut entry = Flow::Google.credential(&data, &Value::Null, &client)?;
    entry["dpopKey"] = key;
    Ok(entry)
}

pub(super) async fn refresh(http: &Client, previous: &Value, token: &str) -> Outcome<Value> {
    let mut nonce = previous["dpopNonce"].as_str().map(String::from);
    let mut server_time = None;
    for attempt in 0..3 {
        let proof = proof(
            &previous["dpopKey"],
            &random()?,
            nonce.as_deref(),
            server_time.unwrap_or_else(|| now() / 1000),
        )?;
        let result =
            post(http, json!({"grant_type":"refresh_token","refresh_token":token}), proof).await?;
        let header = |name: &str| result.headers.get(name).and_then(|v| v.to_str().ok());
        if let Some(next) = header("dpop-nonce") {
            nonce = Some(next.into());
        }
        if result.body["error"] == "use_dpop_nonce" && nonce.is_some() && attempt < 2 {
            continue;
        }
        if result.body["error"] == "invalid_dpop_proof"
            && server_time.is_none()
            && let Some(time) = header("date")
                .and_then(|s| httpdate::parse_http_date(s).ok())
                .and_then(|v| v.duration_since(std::time::UNIX_EPOCH).ok())
        {
            server_time = Some(time.as_secs());
            continue;
        }
        let mut next = Flow::Google.credential(&result.success()?, previous, &client_id()?)?;
        next["dpopKey"] = previous["dpopKey"].clone();
        if let Some(nonce) = nonce {
            next["dpopNonce"] = json!(nonce);
        }
        return Ok(next);
    }
    Err(Fault::failed("Google sign-in failed"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::ecdsa::signature::Verifier;

    #[test]
    fn desktop_client_never_mixes_new_and_legacy_credentials() {
        let load = |id: Option<&str>, secret: Option<&str>| {
            desktop_client(|name| match name {
                "XU_GOOGLE_CLIENT_ID" => id.map(String::from),
                "XU_GOOGLE_CLIENT_SECRET" => secret.map(String::from),
                "XAYA_GOOGLE_CLIENT_ID" => Some("previous".into()),
                "XAYA_GOOGLE_CLIENT_SECRET" => Some("first".into()),
                _ => None,
            })
        };
        assert_eq!(load(None, None).unwrap(), ("previous".into(), "first".into()));
        assert_eq!(
            load(Some("current"), Some("second")).unwrap(),
            ("current".into(), "second".into())
        );
        assert!(load(None, Some("second")).is_err());
        assert!(load(Some("current"), None).is_err());
        assert!(load(Some("current"), Some(" ")).is_err());
    }

    #[test]
    fn token_proof_is_signed_and_contains_only_the_public_key() {
        let key = keypair().unwrap();
        let signed = proof(&key, "demo-id", Some("demo-nonce"), 1000).unwrap();
        let (input, sig) = signed.rsplit_once('.').unwrap();
        let (header, payload) = input.split_once('.').unwrap();
        let decode = |v: &str| URL_SAFE_NO_PAD.decode(v).unwrap();
        let signing = SigningKey::from_slice(&decode(key["d"].as_str().unwrap())).unwrap();
        signing
            .verifying_key()
            .verify(input.as_bytes(), &Signature::from_slice(&decode(sig)).unwrap())
            .unwrap();
        let header: Value = serde_json::from_slice(&decode(header)).unwrap();
        let payload: Value = serde_json::from_slice(&decode(payload)).unwrap();
        assert!(header["jwk"].get("d").is_none());
        assert_eq!(header["jwk"]["x"], key["x"]);
        assert_eq!(payload["htu"], Flow::Google.token_url());
        assert_eq!(payload["nonce"], "demo-nonce");
    }
}
