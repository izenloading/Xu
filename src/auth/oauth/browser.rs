//! Loopback authorization-code flow. Keep the listener alive only while the UI waits.
use std::io::Write;
use std::sync::Arc;

use sha2::{Digest, Sha256};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

use super::*;

fn device_id(home: &Path) -> Outcome<String> {
    let path = home.join("device-id");
    let failed = |_| Fault::failed("could not save the sign-in device id");
    let _lock = super::super::write_lock(home)?;
    if let Ok(id) = std::fs::read_to_string(&path) {
        let id = id.trim();
        if id.len() == 36
            && id.bytes().enumerate().all(|(i, b)| {
                if matches!(i, 8 | 13 | 18 | 23) { b == b'-' } else { b.is_ascii_hexdigit() }
            })
        {
            return Ok(id.to_ascii_lowercase());
        }
        return Err(Fault::failed("invalid device-id"));
    }
    let id = crate::state::new_uuid().map_err(|_| Fault::failed("could not create a device id"))?;
    let mut temp = tempfile::NamedTempFile::new_in(home).map_err(failed)?;
    writeln!(temp, "{id}").map_err(failed)?;
    temp.persist_noclobber(path).map_err(|e| failed(e.error))?;
    Ok(id)
}

struct Callback {
    redirect: String,
    state: Option<String>,
    registered: bool,
}

struct Grant {
    code: String,
    client_id: Option<String>,
}

impl Callback {
    fn parse(&self, input: &str) -> Outcome<Grant> {
        let invalid =
            || Fault::failed("invalid sign-in redirect or state, paste the full redirect URL");
        let input = input.trim();
        if let Ok(url) = Url::parse(input) {
            let expected = Url::parse(&self.redirect).map_err(|_| invalid())?;
            if url.origin() != expected.origin()
                || url.path() != expected.path()
                || !url.username().is_empty()
                || url.password().is_some()
            {
                return Err(invalid());
            }
            let param = |name: &str| {
                url.query_pairs()
                    .find_map(|(k, v)| (k == name && !v.trim().is_empty()).then(|| v.into_owned()))
            };
            if self.state.as_ref().is_some_and(|state| param("state").as_ref() != Some(state)) {
                return Err(invalid());
            }
            if param("error").is_some() {
                return Err(Fault::Aborted);
            }
            let client_id =
                if self.registered { Some(param("client_id").ok_or_else(invalid)?) } else { None };
            return Ok(Grant { code: param("code").ok_or_else(invalid)?, client_id });
        }
        if self.registered
            || input.is_empty()
            || input.contains(['/', '?'])
            || input.chars().any(char::is_whitespace)
        {
            return Err(invalid());
        }
        let code = if let Some((code, state)) = input.split_once('#') {
            if self.state.as_deref() != Some(state) || code.is_empty() {
                return Err(invalid());
            }
            code
        } else {
            input
        };
        Ok(Grant { code: code.into(), client_id: None })
    }

    async fn read(&self, mut stream: TcpStream) -> Option<Outcome<Grant>> {
        let mut line = String::new();
        let mut request = BufReader::new((&mut stream).take(16384));
        request.read_line(&mut line).await.ok()?;
        let path = line.strip_prefix("GET ")?.split_once(" HTTP/")?.0;
        if !path.starts_with('/') {
            return None;
        }
        let expected = Url::parse(&self.redirect).ok()?;
        let redirect = format!("{}{}", expected.origin().ascii_serialization(), path);
        let grant = self.parse(&redirect);
        let (status, message) = match &grant {
            Ok(_) => ("200 OK", "Code received. You can return to Xu."),
            Err(Fault::Aborted) => ("200 OK", "Sign-in cancelled. You can return to Xu."),
            Err(_) => ("400 Bad Request", "Invalid sign-in callback. Please return to Xu."),
        };
        let reply = format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nCache-Control: \
             no-store\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{message}",
            message.len()
        );
        let _ = stream.write_all(reply.as_bytes()).await;
        // Ignore preconnects and unrelated browser requests. A denial with the correct
        // redirect and OAuth state belongs to us and must stop the pending login.
        match grant {
            Ok(_) | Err(Fault::Aborted) => Some(grant),
            _ => None,
        }
    }

    async fn wait(
        self,
        listener: Option<TcpListener>,
        mut manual: oneshot::Receiver<String>,
    ) -> Outcome<Grant> {
        let Some(listener) = listener else {
            return self.parse(&manual.await.map_err(|_| Fault::Aborted)?);
        };
        let callback = Arc::new(self);
        // Browsers can open an idle preconnect socket before sending the real request.
        let mut connections = tokio::task::JoinSet::new();
        let mut pasted = true;
        loop {
            tokio::select! {
                input=&mut manual, if pasted=>match input {
                    Ok(text)=>return callback.parse(&text),
                    Err(_)=>pasted=false,
                },
                stream=listener.accept(), if connections.len()<8=>{
                    let (stream,_)=stream.map_err(|_|Fault::failed("cannot accept login callback"))?;
                    let handler=callback.clone();
                    connections.spawn(async move {
                        tokio::time::timeout(Duration::from_secs(4),handler.read(stream)).await.ok().flatten()
                    });
                }
                result=connections.join_next(),if !connections.is_empty()=>{
                    if let Some(Ok(Some(result)))=result {return result;}
                }
            }
        }
    }
}

impl Flow {
    async fn authorize_url(&self, http: &Client) -> Outcome<Url> {
        let url = match self {
            Self::ChatGpt => "https://auth.openai.com/api/accounts/authorize",
            Self::Codex => "https://auth.openai.com/oauth/authorize",
            Self::Anthropic => "https://claude.ai/oauth/authorize",
            Self::OpenRouter => "https://openrouter.ai/auth",
            Self::Google => "https://accounts.google.com/o/oauth2/v2/auth",
            Self::Radius(gateway) => {
                let data = send(http.get(format!("{gateway}/v1/oauth"))).await?.success()?;
                return trusted_url(field(&data, "authorizationEndpoint")?);
            },
            _ => return Err(Fault::failed("this provider requires device login")),
        };
        trusted_url(url)
    }

    async fn redirect(&self, method: Method) -> Outcome<(String, Option<TcpListener>)> {
        if method == Method::Copy {
            return Ok(("https://platform.claude.com/oauth/code/callback".into(), None));
        }
        let (host, port, path) = match self {
            Self::Codex => ("localhost", 1455, "/auth/callback".into()),
            Self::ChatGpt => ("127.0.0.1", 1455, "/auth/callback".into()),
            Self::Anthropic => ("localhost", 53692, "/callback".into()),
            Self::Google => ("127.0.0.1", 0, "/oauth2callback".into()),
            Self::Radius(_) => ("127.0.0.1", 1456, "/oauth/callback".into()),
            _ => ("127.0.0.1", 0, format!("/oauth/callback/{}", random()?)),
        };
        let bind = |port| TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port));
        let listener = match bind(port).await {
            Ok(l) => Some(l),
            Err(_) if self == &Self::Codex => None,
            Err(_) if self == &Self::Anthropic => bind(0).await.ok(),
            Err(_) => {
                return Err(Fault::failed(format!(
                    "cannot listen on 127.0.0.1:{port} for sign-in"
                )));
            },
        };
        let port =
            listener.as_ref().and_then(|l| l.local_addr().ok()).map_or(port, |addr| addr.port());
        Ok((format!("http://{host}:{port}{path}"), listener))
    }

    pub(super) async fn browser(
        &self,
        http: &Client,
        home: &Path,
        method: Method,
        notify: Notify,
    ) -> Outcome<Value> {
        let mut url = self.authorize_url(http).await?;
        let (redirect, listener) = self.redirect(method).await?;
        let verifier = random()?;
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let state = random()?;
        let nonce = random()?;
        let client_id = self.client_id()?;
        {
            let mut query = url.query_pairs_mut();
            query
                .append_pair("code_challenge", &challenge)
                .append_pair("code_challenge_method", "S256");
            if self == &Self::OpenRouter {
                query.append_pair("callback_url", &redirect);
            } else {
                query
                    .append_pair("client_id", &client_id)
                    .append_pair("response_type", "code")
                    .append_pair("redirect_uri", &redirect)
                    .append_pair("scope", self.scope())
                    .append_pair("state", &state);
                match self {
                    Self::ChatGpt => {
                        query
                            .append_pair("agent_name_hint", "Xu")
                            .append_pair(
                                "ext_agent_host_id",
                                &format!("urn:uuid:{}", device_id(home)?),
                            )
                            .append_pair("resource", "https://api.openai.com/v1")
                            .append_pair("nonce", &nonce);
                    },
                    Self::Codex => {
                        query
                            .append_pair("originator", env!("CARGO_PKG_NAME"))
                            .append_pair("id_token_add_organizations", "true")
                            .append_pair("codex_cli_simplified_flow", "true");
                    },
                    Self::Anthropic => {
                        query.append_pair("code", "true");
                    },
                    Self::Radius(_) => {
                        query.append_pair("handoff", "url");
                    },
                    Self::Google => {
                        query.append_pair("nonce", &nonce);
                    },
                    _ => {},
                }
            }
        }
        let (manual, answer) = oneshot::channel();
        let notice = match self {
            Self::Google => Some(
                "Review Google's data use terms for AI Ultra before continuing \
                 https://ai.google.dev/gemini-api/terms#unpaid-services",
            ),
            Self::Anthropic => Some(
                "Check your Claude subscription's third-party access and extra usage settings \
                 before continuing https://claude.ai/settings/usage",
            ),
            _ => None,
        };
        notify
            .send(Prompt::Visit { url: url.into(), code: None, manual: Some(manual), notice })
            .map_err(|_| Fault::Aborted)?;
        let callback = Callback {
            redirect: redirect.clone(),
            state: (self != &Self::OpenRouter).then(|| state.clone()),
            registered: self == &Self::ChatGpt,
        };
        let grant = callback.wait(listener, answer).await?;
        let mut params = json!({"code":grant.code,"code_verifier":verifier});
        if self == &Self::OpenRouter {
            params["code_challenge_method"] = json!("S256");
        } else {
            params["grant_type"] = json!("authorization_code");
            params["redirect_uri"] = json!(redirect);
            if let Some(id) = grant.client_id {
                params["client_id"] = json!(id);
            }
            if self == &Self::Anthropic {
                params["state"] = json!(state);
            }
        }
        if self == &Self::Google {
            return google::exchange(http, params, &nonce).await;
        }
        self.exchange(http, params, &Value::Null).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn only_a_matching_local_callback_completes_a_registration() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let url = format!("http://{address}/auth/callback");
        let callback =
            Callback { redirect: url.clone(), state: Some("correct".into()), registered: true };
        for invalid in [
            "plain-code",
            "https://example.org/auth/callback?code=abc&state=correct&client_id=id",
            &format!("{url}?code=abc&state=incorrect&client_id=id"),
            &format!("{url}?code=abc&state=correct"),
        ] {
            assert!(callback.parse(invalid).is_err());
        }
        let (_tx, rx) = oneshot::channel();
        let handle = tokio::spawn(callback.wait(Some(listener), rx));
        let _idle = TcpStream::connect(address).await.unwrap();
        let client = crate::provider::client().unwrap();
        assert_eq!(
            client
                .get(format!("{url}?code=abc&state=x&client_id=id"))
                .send()
                .await
                .unwrap()
                .status(),
            400
        );
        assert_eq!(
            client
                .get(format!("{url}?code=abc&state=correct&client_id=id"))
                .send()
                .await
                .unwrap()
                .status(),
            200
        );
        let grant = handle.await.unwrap().unwrap();
        assert_eq!(grant.code, "abc");
        assert_eq!(grant.client_id.as_deref(), Some("id"));
        let home = tempfile::tempdir().unwrap();
        assert_eq!(device_id(home.path()).unwrap(), device_id(home.path()).unwrap());
    }

    #[test]
    fn direct_grants_must_have_scope_and_codex_grants_need_an_account() {
        let mut token = json!({"access_token":"access","refresh_token":"refresh","expires_in":3600,"scope":"openid"});
        assert!(Flow::ChatGpt.credential(&token, &Value::Null, "id").is_err());
        assert!(Flow::Codex.credential(&token, &Value::Null, "id").is_err());
        token["scope"] = json!("openid chatgpt.tokens.use.direct");
        let credential = Flow::ChatGpt.credential(&token, &Value::Null, "issued-id").unwrap();
        assert_eq!(credential["clientId"], "issued-id");
        let payload = json!({"https://api.openai.com/auth":{"chatgpt_account_id":"fake-account"}});
        token["access_token"] =
            format!("x.{}.y", URL_SAFE_NO_PAD.encode(payload.to_string())).into();
        assert_eq!(
            Flow::Codex.credential(&token, &Value::Null, "").unwrap()["accountId"],
            "fake-account"
        );
    }

    #[tokio::test]
    async fn only_a_denial_for_the_current_login_cancels_the_wait() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let redirect = format!("http://{}/callback", listener.local_addr().unwrap());
        let callback = Callback {
            redirect: redirect.clone(),
            state: Some("expected".into()),
            registered: false,
        };
        let (_tx, rx) = oneshot::channel();
        let wait = tokio::spawn(callback.wait(Some(listener), rx));
        let client = Client::builder().no_proxy().build().unwrap();
        for (state, status) in [("other", 400), ("expected", 200)] {
            let response = client
                .get(format!("{redirect}?state={state}&error=access_denied"))
                .send()
                .await
                .unwrap();
            assert_eq!(response.status().as_u16(), status);
        }
        let result = tokio::time::timeout(Duration::from_secs(2), wait).await.unwrap().unwrap();
        assert!(matches!(result, Err(Fault::Aborted)));
    }
}
