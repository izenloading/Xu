//! The open-ended agent against a scripted model server.

use std::collections::VecDeque;
use std::path::Path;
use std::process::{Output, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::{Child, Command};

enum Reply {
    /// Text and calls of one completion.
    Say(&'static str, Vec<(&'static str, Value)>),
    Raw(Vec<Value>),
    Catalog(Vec<Value>),
    Aws(Vec<(&'static str, Value)>),
    Status(u16, &'static str),
    /// Send some text and then stall.
    Hang,
}

struct Server {
    port: u16,
    seen: Arc<Mutex<Vec<Value>>>,
}

fn chunks(text: &str, calls: &[(&str, Value)], n: usize) -> Vec<Value> {
    let mut out = vec![json!({"choices":[{"index":0,"delta":{"role":"assistant"}}]})];
    for piece in text.split_inclusive(' ') {
        out.push(json!({"choices":[{"index":0,"delta":{"content":piece}}]}));
    }
    for (i, (name, args)) in calls.iter().enumerate() {
        out.push(json!({"choices":[{"index":0,"delta":{"tool_calls":[{"index":i,
            "id":format!("c{n}_{i}"),"function":{"name":name,"arguments":args.to_string()}}]}}]}));
    }
    let reason = if calls.is_empty() { "stop" } else { "tool_calls" };
    out.push(json!({"choices":[{"index":0,"delta":{},"finish_reason":reason}],
        "usage":{"prompt_tokens":100 + n,"completion_tokens":5}}));
    out
}

impl Server {
    async fn start(window: u64, script: Vec<Reply>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let script = Arc::new(Mutex::new(VecDeque::from(script)));
        tokio::spawn(async move {
            loop {
                let (socket, _) = listener.accept().await.unwrap();
                let (log, script) = (log.clone(), script.clone());
                tokio::spawn(async move {
                    let mut socket = BufReader::new(socket);
                    let mut first = String::new();
                    socket.read_line(&mut first).await.unwrap();
                    let mut length = 0;
                    let mut key = Value::Null;
                    let mut headers = json!({});
                    loop {
                        let mut line = String::new();
                        socket.read_line(&mut line).await.unwrap();
                        let original = line.trim().to_owned();
                        let line = line.trim().to_lowercase();
                        if line.is_empty() {
                            break;
                        }
                        if let Some((name, value)) = original.split_once(':') {
                            headers[name.to_ascii_lowercase()] = value.trim().into();
                        }
                        for name in ["authorization:", "x-api-key:", "api-key:", "x-goog-api-key:"]
                        {
                            if line.starts_with(name) {
                                key = original[name.len()..].trim().into();
                            }
                        }
                        if let Some(n) = line.strip_prefix("content-length:") {
                            length = n.trim().parse().unwrap();
                        }
                    }
                    let mut body = vec![0; length];
                    socket.read_exact(&mut body).await.unwrap();
                    let send = |status: u16, kind: &str, body: String| {
                        format!(
                            "HTTP/1.1 {status} X\r\ncontent-type: {kind}\r\ncontent-length: \
                             {}\r\nconnection: close\r\n\r\n{body}",
                            body.len()
                        )
                    };
                    if first.starts_with("GET") && !first.starts_with("GET /v1/config ") {
                        let list = json!({"data":[{"id":"fake","context_length":window}]});
                        let reply = send(200, "application/json", list.to_string());
                        socket.write_all(reply.as_bytes()).await.unwrap();
                        return;
                    }
                    let n = {
                        let mut log = log.lock().unwrap();
                        let mut request: Value = if body.is_empty() {
                            json!({})
                        } else if headers["content-type"] == "application/x-www-form-urlencoded" {
                            let url = reqwest::Url::parse(&format!(
                                "http://localhost/?{}",
                                String::from_utf8_lossy(&body)
                            ))
                            .unwrap();
                            Value::Object(
                                url.query_pairs()
                                    .map(|(k, v)| (k.into_owned(), Value::String(v.into_owned())))
                                    .collect(),
                            )
                        } else {
                            serde_json::from_slice(&body).unwrap()
                        };
                        request["_key"] = key;
                        request["_headers"] = headers;
                        request["_path"] = first.split_whitespace().nth(1).unwrap().into();
                        log.push(request);
                        log.len()
                    };
                    let reply = script.lock().unwrap().pop_front();
                    let events = match reply {
                        Some(Reply::Say(text, calls)) => chunks(text, &calls, n),
                        Some(Reply::Raw(events)) => events,
                        Some(Reply::Catalog(models)) => {
                            let config = json!({"baseUrl":format!("http://127.0.0.1:{port}/v1"),
                                "models":models});
                            let reply = send(200, "application/json", config.to_string());
                            socket.write_all(reply.as_bytes()).await.unwrap();
                            return;
                        },
                        Some(Reply::Aws(events)) => {
                            let body: Vec<_> = events
                                .into_iter()
                                .flat_map(|(name, data)| aws_frame(name, &data))
                                .collect();
                            let reply = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: \
                                 application/vnd.amazon.eventstream\r\nContent-Length: \
                                 {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            socket.write_all(reply.as_bytes()).await.unwrap();
                            for piece in body.chunks(9) {
                                socket.write_all(piece).await.unwrap();
                            }
                            return;
                        },
                        Some(Reply::Status(status, text)) => {
                            let reply = send(status, "application/json", text.into());
                            socket.write_all(reply.as_bytes()).await.unwrap();
                            return;
                        },
                        Some(Reply::Hang) => {
                            let part = json!({"choices":[{"delta":{"content":"partial"}}]});
                            let head = "HTTP/1.1 200 X\r\ncontent-type: \
                                        text/event-stream\r\nconnection: close\r\n\r\n";
                            let text = format!("{head}data: {part}\n\n");
                            socket.write_all(text.as_bytes()).await.unwrap();
                            socket.flush().await.unwrap();
                            tokio::time::sleep(Duration::from_secs(60)).await;
                            return;
                        },
                        None => chunks("script exhausted", &[], n),
                    };
                    let body: String = events.iter().map(|e| format!("data: {e}\n\n")).collect();
                    let reply = send(200, "text/event-stream", body + "data: [DONE]\n\n");
                    socket.write_all(reply.as_bytes()).await.unwrap();
                });
            }
        });
        Self { port, seen }
    }

    fn requests(&self) -> Vec<Value> {
        self.seen.lock().unwrap().clone()
    }
}

struct Place {
    dir: TempDir,
}

impl Place {
    fn new() -> Self {
        let dir = TempDir::new().unwrap();
        for name in ["work", "user"] {
            std::fs::create_dir(dir.path().join(name)).unwrap();
        }
        Self { dir }
    }

    fn work(&self) -> std::path::PathBuf {
        self.dir.path().join("work")
    }

    fn settings(&self, value: &Value) {
        use std::os::unix::fs::DirBuilderExt;
        let home = self.dir.path().join("home");
        if !home.exists() {
            std::fs::DirBuilder::new().mode(0o700).create(&home).unwrap();
        }
        std::fs::write(home.join("code.json"), value.to_string()).unwrap();
    }

    fn command(&self, server: &Server, args: &[&str]) -> Command {
        self.using("local/fake", server, args)
    }

    fn code(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_xu"));
        command
            .args(args)
            .current_dir(self.work())
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("XU_HOME", self.dir.path().join("home"))
            .env("HOME", self.dir.path().join("user"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        command
    }

    fn models(&self, providers: Value) {
        self.settings(&json!({}));
        std::fs::write(
            self.dir.path().join("home/models.json"),
            json!({"providers":providers}).to_string(),
        )
        .unwrap();
    }

    fn using(&self, model: &str, server: &Server, args: &[&str]) -> Command {
        let mut command = self.code(&[]);
        command
            .args(["--model", model, "--local-port", &server.port.to_string()])
            .args(args)
            .env("OPENAI_API_KEY", "test-key-never-shown");
        command
    }

    async fn run(&self, server: &Server, args: &[&str]) -> Output {
        tokio::time::timeout(Duration::from_secs(40), self.command(server, args).output())
            .await
            .expect("finished in time")
            .unwrap()
    }
}

#[tokio::test]
async fn xu_identifies_itself_and_uses_a_private_home_on_first_run() {
    use std::os::unix::fs::PermissionsExt;
    let place = Place::new();
    let version = place.code(&["--version"]).output().await.unwrap();
    assert!(version.status.success());
    assert_eq!(
        String::from_utf8_lossy(&version.stdout),
        concat!("xu ", env!("CARGO_PKG_VERSION"), "\n")
    );
    let help = place.code(&["--help"]).output().await.unwrap();
    let help = String::from_utf8_lossy(&help.stdout);
    assert!(help.contains("Usage: xu ") && help.contains(".xu/code.json"));
    let user = place.dir.path().join("user");
    let result = place.code(&["--list-sessions"]).env_remove("XU_HOME").output().await.unwrap();
    assert!(result.status.success());
    assert_eq!(user.join(".xu").metadata().unwrap().permissions().mode() & 0o777, 0o700);
    assert!(!user.join(".xaya-code").exists());
}

#[tokio::test]
async fn xu_continues_standalone_sessions_and_respects_explicit_home_order() {
    let place = Place::new();
    let user = place.dir.path().join("user");
    let previous = user.join(".xaya-code");
    let mut session =
        xu_code::session::Session::create(&previous, &place.work().canonicalize().unwrap(), None)
            .unwrap();
    session.append(xu_code::session::Kind::Name { name: "previous session".into() }).unwrap();
    let path = session.path.clone();
    drop(session);
    let before = std::fs::read(&path).unwrap();
    let server = Server::start(100_000, vec![Reply::Say("continued", vec![])]).await;
    let result = place
        .command(&server, &["-c", "-p", "resume"])
        .env_remove("XU_HOME")
        .output()
        .await
        .unwrap();
    assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
    let after = std::fs::read(&path).unwrap();
    assert!(after.starts_with(&before) && after.len() > before.len());
    assert!(!user.join(".xu").exists());
    let empty = place.dir.path().join("empty");
    for (key, other) in [("XU_HOME", "XAYA_CODE_HOME"), ("XAYA_CODE_HOME", "XAYA_CODING_HOME")] {
        let result = place
            .code(&["--list-sessions"])
            .env_remove("XU_HOME")
            .env(key, &empty)
            .env(other, &previous)
            .output()
            .await
            .unwrap();
        assert!(result.status.success() && result.stdout.is_empty());
        let result = place
            .code(&["--list-sessions"])
            .env_remove("XU_HOME")
            .env(key, &previous)
            .env(other, &empty)
            .output()
            .await
            .unwrap();
        assert!(
            result.status.success()
                && String::from_utf8_lossy(&result.stdout).contains("previous session")
        );
    }
}

#[tokio::test]
async fn legacy_home_and_v1_summaries_are_resumed_without_copying_data() {
    let place = Place::new();
    let user = place.dir.path().join("user");
    let legacy = user.join(".xaya-coding");
    let server = Server::start(100_000, vec![Reply::Say("continued", vec![])]).await;
    let mut session =
        xu_code::session::Session::create(&legacy, &place.work().canonicalize().unwrap(), None)
            .unwrap();
    let path = session.path.clone();
    let id = session.header.id.clone();
    session.append(xu_code::session::Kind::Name { name: "old project".into() }).unwrap();
    drop(session);
    let mut fixture = std::fs::read_to_string(&path).unwrap();
    let parent: Value = serde_json::from_str(fixture.lines().nth(1).unwrap()).unwrap();
    let entry = json!({"type":"compaction","id":"0000111122223333","at":1,"parent":parent["id"],
                       "summary":"from an older session","keep":null,"tokens_before":7});
    fixture.push_str(&format!("{entry}\n"));
    std::fs::write(&path, &fixture).unwrap();
    let output = place.code(&["--list-sessions"]).env_remove("XU_HOME").output().await.unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert!(String::from_utf8_lossy(&output.stdout).contains("old project"));
    let output = place
        .command(&server, &["--session", &id[..12], "-p", "resume"])
        .env_remove("XU_HOME")
        .output()
        .await
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert!(server.requests()[0].to_string().contains("from an older session"));
    assert!(std::fs::read_to_string(&path).unwrap().starts_with(&fixture));
    assert!(!user.join(".xu").exists());
    assert!(!user.join(".xaya-code").exists());
    for use_new in [true, false] {
        let mut cmd = place.code(&["--list-sessions"]);
        cmd.env("XAYA_CODING_HOME", &legacy);
        if !use_new {
            cmd.env_remove("XU_HOME");
        }
        let run = cmd.output().await.unwrap();
        assert!(run.status.success());
        assert_eq!(run.stdout.is_empty(), use_new);
    }
}

#[tokio::test]
async fn pi_offline_catalog_is_searchable_and_does_not_execute_secrets() {
    let place = Place::new();
    place.models(json!({
        "openai":{"baseUrl":"https://offline.invalid/v1","apiKey":"!touch should-not-run; echo secret"},
        "lab":{"baseUrl":"https://offline.invalid","apiKey":"!touch should-not-run; echo secret",
            "models":[{"id":"one","api":"openai-responses"}]}
    }));
    for (args, expected) in [
        (vec!["--list-models"], "openai/gpt-5.4"),
        (vec!["--list-models", "gpt-5.4"], "openai/gpt-5.4"),
        (vec!["--list-models", "lab"], "lab/one"),
        (vec!["--provider", "DeEpSeEk", "--list-models", "v4-pro"], "deepseek/deepseek-v4-pro"),
    ] {
        let output = place.code(&args).output().await.unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        let list = String::from_utf8_lossy(&output.stdout);
        assert!(list.lines().any(|line| line == expected), "{list}");
        assert!(!list.contains("secret"));
    }
    assert!(!place.work().join("should-not-run").exists());
}

#[tokio::test]
async fn pi_preferences_respect_available_defaults_scopes_and_reload() {
    let place = Place::new();
    let server = Server::start(100_000, vec![Reply::Say("done", vec![])]).await;
    let endpoint = format!("http://127.0.0.1:{}/v1", server.port);
    let providers = json!({"lab":{
        "baseUrl":endpoint,"apiKey":"sample-key-value","api":"openai-completions",
        "models":[{"id":"alpha","reasoning":true},{"id":"beta","reasoning":true},
            {"id":"openai/lab-exclusive","reasoning":true}]}});
    place.models(providers.clone());
    let prefs = place.dir.path().join("home/settings.json");
    let mut settings = json!({"defaultProvider":"openai","defaultModel":"gpt-5.4",
        "defaultThinkingLevel":"low","modelThinkingLevels":{"lab/beta":"high"}});
    let start = |args: &[&str]| start_rpc(place.code(&["--no-session"]).args(args));
    for (provider, model, expected) in [
        ("openai", "gpt-5.4", "lab/alpha"),
        ("lab", "beta", "lab/beta"),
        ("lab", "removed", "lab/alpha"),
    ] {
        settings["defaultProvider"] = provider.into();
        settings["defaultModel"] = model.into();
        std::fs::write(&prefs, settings.to_string()).unwrap();
        let mut app = start(&[]);
        let state = app.until("ready").await;
        assert_eq!(state["state"]["model"], expected);
        drop(app.child.stdin.take());
        assert!(app.child.wait().await.unwrap().success());
    }
    settings["enabledModels"] = json!(["LAB/B*:minimal", "lab/alpha", "lab/beta:high"]);
    std::fs::write(&prefs, settings.to_string()).unwrap();
    let mut app = start(&[]);
    let state = app.until("ready").await;
    assert_eq!(state["state"]["model"], "lab/beta");
    assert_eq!(state["state"]["thinking"], "minimal");
    let cycle = app.ask(json!({"type":"cycle_model"})).await;
    assert_eq!(cycle["data"]["model"]["id"], "alpha");
    assert_eq!(cycle["data"]["thinkingLevel"], "low");
    assert_eq!(cycle["data"]["isScoped"], true);
    let cycle = app.ask(json!({"type":"cycle_model","backward":true})).await;
    assert_eq!(cycle["data"]["model"]["id"], "beta");
    assert_eq!(cycle["data"]["thinkingLevel"], "minimal");
    let selected = app.ask(json!({"type":"set_model","provider":"LAB","modelId":"beta"})).await;
    assert_eq!(selected["data"]["id"], "beta");
    assert_eq!(selected["data"]["provider"], "lab");
    assert_eq!(app.ask(json!({"type":"get_state"})).await["data"]["thinking"], "high");
    assert_eq!(app.ask(json!({"type":"cycle_thinking_level"})).await["data"]["level"], "off");
    let literal = app.ask(json!({"type":"set_model","model":"openai/lab-exclusive"})).await;
    assert_eq!(literal["data"]["model"], "lab/openai/lab-exclusive");
    let mut changed = providers.clone();
    changed["lab"]["models"].as_array_mut().unwrap().push(json!({"id":"newly-added"}));
    changed["lab"]["apiKey"] = "updated-key-value".into();
    place.models(changed);
    let list = app.ask(json!({"type":"get_available_models"})).await;
    assert!(
        list["data"]["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["provider"] == "lab" && m["id"] == "newly-added")
    );
    assert!(!list.to_string().contains("updated-key-value"));
    let selected = app.ask(json!({"type":"set_model","model":"lab/newly-added"})).await;
    assert_eq!(selected["data"]["model"], "lab/newly-added");
    app.send(json!({"type":"prompt","message":"go"})).await;
    app.until("prompt_finished").await;
    assert_eq!(server.requests()[0]["model"], "newly-added");
    assert_eq!(server.requests()[0]["_key"], "Bearer updated-key-value");
    drop(app.child.stdin.take());
    assert!(app.child.wait().await.unwrap().success());

    let mut cli = start(&["--models", "lab/alpha:high,lab/beta"]);
    let state = cli.until("ready").await;
    assert_eq!(state["state"]["model"], "lab/alpha");
    assert_eq!(state["state"]["thinking"], "high");
    drop(cli.child.stdin.take());
    assert!(cli.child.wait().await.unwrap().success());
}

#[tokio::test]
async fn pi_cloud_default_and_provider_flag_use_the_catalog_without_discovery() {
    let place = Place::new();
    let server =
        Server::start(50_000, vec![Reply::Say("yes", vec![]), Reply::Say("yes", vec![])]).await;
    place.models(json!({"deepseek":{"baseUrl":format!("http://127.0.0.1:{}",server.port)}}));
    let home = place.dir.path().join("home");
    std::fs::write(
        home.join("auth.json"),
        json!({"deepseek":{"type":"api_key","key":"stored-example-key"}}).to_string(),
    )
    .unwrap();
    for args in [vec!["-p", "go"], vec!["--provider", "deepseek", "-p", "go"]] {
        let out = place.code(&args).output().await.unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }
    for request in server.requests() {
        assert_eq!(request["model"], "deepseek-v4-pro");
        assert_eq!(request["_key"], "Bearer stored-example-key");
        assert_eq!(request["_path"], "/chat/completions");
        assert_eq!(request["thinking"]["type"], "enabled");
    }
}

#[tokio::test]
async fn shared_pi_environment_variables_respect_catalog_priority_and_explicit_provider() {
    let place = Place::new();
    for (key, first, second) in [
        ("MOONSHOT_API_KEY", "moonshotai", "moonshotai-cn"),
        ("OPENCODE_API_KEY", "opencode", "opencode-go"),
        ("CLOUDFLARE_API_KEY", "cloudflare-workers-ai", "cloudflare-ai-gateway"),
        ("QWEN_TOKEN_PLAN_API_KEY", "qwen-token-plan", "qwen-token-plan-individual"),
        ("QWEN_TOKEN_PLAN_CN_API_KEY", "qwen-token-plan-cn", "qwen-token-plan-individual-cn"),
    ] {
        for expected in [first, second] {
            let mut command = place.code(&["--no-session"]);
            command.env(key, "credential-for-both");
            if key == "CLOUDFLARE_API_KEY" {
                command
                    .env("CLOUDFLARE_ACCOUNT_ID", "account")
                    .env("CLOUDFLARE_GATEWAY_ID", "gateway");
            }
            if expected == second {
                command.args(["--provider", second]);
            }
            let mut app = start_rpc(&mut command);
            let ready = app.until("ready").await;
            let selected = ready["state"]["model"].as_str().unwrap();
            assert_eq!(selected.split_once('/').unwrap().0, expected, "{key}");
            drop(app.child.stdin.take());
            assert!(app.child.wait().await.unwrap().success());
        }
    }
}

#[tokio::test]
async fn pi_first_key_targets_a_unique_model_and_stays_out_of_the_local_server() {
    let place = Place::new();
    let server = Server::start(50_000, vec![Reply::Say("one", vec![])]).await;
    place.models(json!({"lab":{"baseUrl":format!("http://127.0.0.1:{}/v1",server.port),
        "api":"openai-completions","apiKey":"$MISSING",
        "models":[{"id":"lab-model:high","reasoning":true}]}}));
    let out = place
        .code(&["-p", "-m", "lab-model:high", "--api-key", "one-time-key", "go"])
        .output()
        .await
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let sent = server.requests();
    assert_eq!(sent[0]["model"], "lab-model:high");
    assert_eq!(sent[0]["_key"], "Bearer one-time-key");
    let out = place
        .code(&[
            "-p",
            "-m",
            "unknown-model-xx",
            "--api-key",
            "secret-1234",
            "--local-port",
            &server.port.to_string(),
            "go",
        ])
        .output()
        .await
        .unwrap();
    assert!(!out.status.success());
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn pi_compat_and_sampling_follow_the_effective_thinking_level() {
    let place = Place::new();
    let server = Server::start(50_000, vec![Reply::Say("one", vec![])]).await;
    place.models(json!({"lab":{"baseUrl":format!("http://127.0.0.1:{}/v1",server.port),
        "api":"openai-completions","apiKey":"test-key-000",
        "compat":{"supportsUsageInStreaming":false,"maxTokensField":"max_completion_tokens","supportsDeveloperRole":false},
        "models":[{"id":"test","reasoning":true,"maxTokens":640,
            "compat":{"supportsReasoningEffort":true},
            "thinkingLevelMap":{"high":"turbo","xhigh":null},
            "samplingParams":{"temperature":1,"top_k":5},
            "samplingParamsByThinkingLevel":{"high":{"temperature":0.2}}}]}}));
    let out = place
        .code(&["--provider", "lab", "-m", "lab/test:xhigh", "-p", "go"])
        .output()
        .await
        .unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let sent = server.requests();
    assert_eq!(sent[0]["model"], "test");
    assert_eq!(sent[0]["max_completion_tokens"], 640);
    assert!(sent[0].get("max_tokens").is_none());
    assert!(sent[0].get("stream_options").is_none());
    assert_eq!(sent[0]["messages"][0]["role"], "system");
    assert_eq!(sent[0]["reasoning_effort"], "turbo");
    assert_eq!(sent[0]["temperature"], 0.2);
    assert_eq!(sent[0]["top_k"], 5);
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

/// Contents of the tool messages in one request, in order.
fn results(request: &Value) -> Vec<String> {
    request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|m| m["role"] == "tool")
        .map(|m| m["content"].as_str().unwrap().to_owned())
        .collect()
}

#[tokio::test]
async fn several_calls_run_and_failures_go_back_to_the_model() {
    let place = Place::new();
    std::fs::write(place.work().join("a.txt"), "old text\n").unwrap();
    std::fs::write(place.work().join("AGENTS.md"), "Always be kind.").unwrap();
    let server = Server::start(100_000, vec![
        Reply::Say("Looking. ", vec![
            ("read", json!({"path":"a.txt"})),
            ("fly", json!({})),
            ("read", json!({"path":"missing"})),
        ]),
        Reply::Say("", vec![
            ("edit", json!({"path":"a.txt","edits":[{"oldText":"old","newText":"new"}]})),
            ("write", json!({"path":"deep/b.txt","content":"b"})),
            ("bash", json!({"command":"cat a.txt deep/b.txt; echo \"[$OPENAI_API_KEY]\"; exit 4"})),
        ]),
        Reply::Say("All done.", vec![]),
    ])
    .await;
    let output = place.run(&server, &["-p", "--approve", "all", "fix", "it"]).await;
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(String::from_utf8_lossy(&output.stdout), "All done.\n");
    assert_eq!(read(&place.work().join("a.txt")), "new text\n");
    let requests = server.requests();
    let system = requests[0]["messages"][0]["content"].as_str().unwrap();
    assert!(system.starts_with("You are Xu,"));
    assert!(system.contains("Always be kind."));
    let first = results(&requests[1]);
    assert_eq!(first[0], "old text\n");
    assert!(first[1].contains("fly not found") && first[2].contains("missing"));
    let last = results(&requests[2]);
    // The edits came before the command, and provider keys stay out of it.
    assert_eq!(last[5], "new text\nb[]\n\nCommand exited with code 4");
}

#[tokio::test]
async fn xu_subprocesses_receive_markers_but_no_desktop_credentials() {
    let place = Place::new();
    let command = r#"printf '%s' "$XU_CODE/$XAYA_CODE/$XU_GOOGLE_CLIENT_ID$XU_GOOGLE_CLIENT_SECRET$XAYA_GOOGLE_CLIENT_ID$XAYA_GOOGLE_CLIENT_SECRET""#;
    let server = Server::start(
        100_000,
        vec![
            Reply::Say("", vec![("bash", json!({"command":command}))]),
            Reply::Say("done", vec![]),
        ],
    )
    .await;
    let result = place
        .command(&server, &["--approve", "all", "-p", "check environment"])
        .env("XU_GOOGLE_CLIENT_ID", "current-client")
        .env("XU_GOOGLE_CLIENT_SECRET", "current-fixture")
        .env("XAYA_GOOGLE_CLIENT_ID", "old-client")
        .env("XAYA_GOOGLE_CLIENT_SECRET", "previous-fixture")
        .output()
        .await
        .unwrap();
    assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
    assert_eq!(results(&server.requests()[1]), ["1/1/"]);
}

#[tokio::test]
async fn without_approval_a_run_can_only_read() {
    let place = Place::new();
    std::fs::write(place.work().join("a.txt"), "x").unwrap();
    let server = Server::start(
        100_000,
        vec![
            Reply::Say(
                "",
                vec![
                    ("read", json!({"path":"a.txt"})),
                    ("bash", json!({"command":"touch made"})),
                    ("write", json!({"path":"a.txt","content":"y"})),
                ],
            ),
            Reply::Say("", vec![("write", json!({"path":".git/hooks/x","content":"y"}))]),
            Reply::Say("ok", vec![]),
        ],
    )
    .await;
    place.run(&server, &["-p", "go"]).await;
    assert!(!place.work().join("made").exists());
    assert_eq!(read(&place.work().join("a.txt")), "x");
    let text = results(&server.requests()[1]);
    assert!(text[0] == "x" && text[1].contains("needs approval"));
    // `edits` covers ordinary workspace files only.
    let server = Server::start(
        100_000,
        vec![
            Reply::Say(
                "",
                vec![
                    ("write", json!({"path":"a.txt","content":"y"})),
                    ("write", json!({"path":".git/hooks/x","content":"y"})),
                    ("write", json!({"path":"../out.txt","content":"y"})),
                ],
            ),
            Reply::Say("ok", vec![]),
        ],
    )
    .await;
    place.run(&server, &["-p", "--approve", "edits", "go"]).await;
    assert_eq!(read(&place.work().join("a.txt")), "y");
    assert!(!place.work().join(".git").exists() && !place.dir.path().join("out.txt").exists());
}

#[tokio::test]
async fn broken_and_cut_off_calls_are_explained_not_run() {
    let place = Place::new();
    let call = |args: &str, reason: &str| {
        Reply::Raw(vec![json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"z",
            "function":{"name":"bash","arguments":args}}]},"finish_reason":reason}]})])
    };
    let server = Server::start(
        100_000,
        vec![
            call("{\"command\":", "tool_calls"),
            call("{\"command\":\"touch made\"}", "length"),
            Reply::Say("ok", vec![]),
        ],
    )
    .await;
    let output = place.run(&server, &["-p", "--approve", "all", "go"]).await;
    assert!(output.status.success());
    let text = results(&server.requests()[2]);
    assert!(text[0].contains("Invalid arguments") && text[1].contains("output limit"));
    assert!(!place.work().join("made").exists());
}

#[tokio::test]
async fn retries_transient_errors_and_reports_final_ones() {
    let place = Place::new();
    place.settings(&json!({"retry":{"max":2,"base_ms":10}}));
    let server = Server::start(
        100_000,
        vec![
            Reply::Status(503, "{}"),
            Reply::Raw(vec![json!({"choices":[{"delta":{"content":"half"}}]})]),
            Reply::Say("fine", vec![]),
        ],
    )
    .await;
    let output = place.run(&server, &["-p", "go"]).await;
    assert_eq!(String::from_utf8_lossy(&output.stdout), "fine\n");
    let server =
        Server::start(100_000, vec![Reply::Status(401, r#"{"error":{"message":"bad key"}}"#)])
            .await;
    let output = place.run(&server, &["-p", "go"]).await;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("bad key"));
    assert_eq!(server.requests().len(), 1);
}

#[tokio::test]
async fn continues_compacts_and_survives_an_overflow() {
    let place = Place::new();
    let long = "word ".repeat(2000);
    std::fs::write(place.work().join("big.txt"), &long).unwrap();
    let server = Server::start(
        100_000,
        vec![
            Reply::Say("", vec![("read", json!({"path":"big.txt"}))]),
            Reply::Say("remembered", vec![]),
            Reply::Status(400, r#"{"error":{"message":"prompt is too long: 1 > 0"}}"#),
            Reply::Say("## Goal\nSUMMARY", vec![]),
            Reply::Say("after", vec![]),
        ],
    )
    .await;
    place.settings(&json!({"compaction":{"keep_recent_tokens":50}}));
    place.run(&server, &["-p", "first task"]).await;
    let output = place.run(&server, &["-p", "-c", "second task"]).await;
    assert_eq!(String::from_utf8_lossy(&output.stdout), "after\n");
    let requests = server.requests();
    assert_eq!(requests.len(), 5);
    // The second process sent the whole history first.
    assert_eq!(results(&requests[2])[0], long);
    assert!(requests[3]["messages"][1]["content"].as_str().unwrap().contains("first task"));
    assert!(requests[3]["tools"].is_null());
    let last = requests[4]["messages"].to_string();
    assert!(last.contains("SUMMARY") && last.contains("second task"));
    assert!(last.contains("<read-files>\\nbig.txt") && !last.contains("word word"));
    // Four billable replies including the summary. The overflow response had no usage.
    let mut app = start_rpc(&mut place.command(&server, &["-c"]));
    let ready = app.until("ready").await;
    let expected = [1, 2, 4, 5].iter().map(|i| 100 + i).sum::<i32>();
    assert_eq!(ready["state"]["usage"]["input"], expected);
}

#[tokio::test]
async fn required_check_controls_the_result_and_is_never_inferred_from_tool_failures() {
    for (command, expected, exit) in [
        (None, "not_requested", 0),
        (Some("test -e verified"), "failed", 1),
        (Some("test ! -e verified"), "passed", 0),
    ] {
        let place = Place::new();
        let server = Server::start(
            100_000,
            vec![
                Reply::Say("", vec![("bash", json!({"command":"false"}))]),
                Reply::Say("done", vec![]),
            ],
        )
        .await;
        let mut args = vec!["--mode", "json", "--approve", "all"];
        if let Some(command) = command {
            args.extend(["--check", command]);
        }
        args.push("go");
        let output = place.run(&server, &args).await;
        assert_eq!(output.status.code(), Some(exit), "{}", String::from_utf8_lossy(&output.stderr));
        let event: Value =
            serde_json::from_str(String::from_utf8_lossy(&output.stdout).lines().last().unwrap())
                .unwrap();
        assert_eq!(event["type"], "prompt_finished");
        assert_eq!(event["verification"], expected);
        assert_eq!(event["status"], if exit == 0 { "completed" } else { "failed" });
        assert_eq!(server.requests().len(), 2);
    }
}

#[tokio::test]
async fn missing_finish_hook_and_failed_check_do_not_print_a_successful_answer() {
    for missing in [true, false] {
        let place = Place::new();
        let server = Server::start(100_000, vec![Reply::Say("success", vec![])]).await;
        let args = if missing {
            place.settings(&json!({"hooks":{"before_finish":[{"command":["./missing-hook"]}]}}));
            vec!["-p", "go"]
        } else {
            vec!["--check", "exit 3", "-p", "go"]
        };
        let output = place.run(&server, &args).await;
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains(if missing {
            "before_finish"
        } else {
            "Required check failed"
        }));
    }
}

#[tokio::test]
async fn blank_check_is_an_argument_error() {
    let place = Place::new();
    for command in ["", " \t"] {
        let output = place.code(&["--check", command, "--list-sessions"]).output().await.unwrap();
        assert_eq!(output.status.code(), Some(2));
    }
}

#[tokio::test]
async fn persistent_finish_rejection_cannot_silently_turn_into_success() {
    let place = Place::new();
    place.settings(&json!({"hooks":{"before_finish":[{"command":["/bin/sh","-c","echo blocked >&2; exit 2"]}]}}));
    let server = Server::start(100_000, (0..4).map(|_| Reply::Say("done", vec![])).collect()).await;
    let output = place.run(&server, &["-p", "go"]).await;
    assert_eq!(server.requests().len(), 4);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("before_finish"));
}

#[tokio::test]
async fn hooks_command_tools_and_limits() {
    let place = Place::new();
    place.settings(&json!({
    "commands":[{"name":"shout","description":"d","parameters":{"type":"object"},
        "command":["/bin/sh","-c","tr a-z A-Z"]}],
    "hooks":{
        "before_tool":[{"tool":"bash","command":["/bin/sh","-c",
            "grep -q forbidden && { echo 'not that' >&2; exit 2; }; exit 0"]}],
        "after_tool":[{"tool":"shout","command":["/bin/sh","-c","echo checked"]}],
        "before_finish":[{"command":["/bin/sh","-c",
            "test -e done || { echo 'create done' >&2; exit 2; }"]}]
    }}));
    let server = Server::start(
        100_000,
        vec![
            Reply::Say(
                "",
                vec![
                    ("shout", json!({"a":"b"})),
                    ("bash", json!({"command":"echo forbidden > done"})),
                ],
            ),
            Reply::Say("finished", vec![]),
            Reply::Say("", vec![("bash", json!({"command":"touch done"}))]),
            Reply::Say("really finished", vec![]),
        ],
    )
    .await;
    let output = place.run(&server, &["-p", "--approve", "all", "go"]).await;
    assert_eq!(String::from_utf8_lossy(&output.stdout), "really finished\n");
    let requests = server.requests();
    let text = results(&requests[1]);
    assert_eq!(text[0], "{\"A\":\"B\"}\n[hook] checked");
    assert!(text[1].contains("not that"));
    assert!(requests[2]["messages"].to_string().contains("create done"));
    // A project may not start programs without trust.
    std::fs::create_dir(place.work().join(".xaya")).unwrap();
    let project = json!({"hooks":{"before_tool":[{"command":["/usr/bin/touch","hooked"]}]}});
    std::fs::write(place.work().join(".xaya/code.json"), project.to_string()).unwrap();
    let script = || {
        vec![
            Reply::Say("", vec![("ls", json!({}))]),
            Reply::Say("", vec![("ls", json!({}))]),
            Reply::Say("", vec![("ls", json!({}))]),
        ]
    };
    let server = Server::start(100_000, script()).await;
    let output = place.run(&server, &["-p", "--max-turns", "2", "go"]).await;
    assert!(!output.status.success() && server.requests().len() == 2);
    assert!(!place.work().join("hooked").exists());
    let server = Server::start(100_000, script()).await;
    place.run(&server, &["-p", "--max-turns", "2", "--trust-project", "go"]).await;
    assert!(place.work().join("hooked").exists());
}

#[tokio::test]
async fn invalid_session_never_changes_the_input_file() {
    let place = Place::new();
    let path = place.work().join("scratch.jsonl");
    for input in ["{\"item\":\"kept\"}", "{\"item\":\"kept\"}\ntrailing bytes"] {
        std::fs::write(&path, input).unwrap();
        let run = place.code(&["--session", "scratch.jsonl", "-p", "test"]).output().await.unwrap();
        assert!(!run.status.success());
        assert!(String::from_utf8_lossy(&run.stderr).contains("not a session"));
        assert_eq!(read(&path), input);
    }
}

#[tokio::test]
async fn stale_approval_cannot_overwrite_a_new_version() {
    for (tool, args, initial) in [
        ("write", json!({"path":"a.txt","content":"approved"}), Some("baseline")),
        ("write", json!({"path":"a.txt","content":"approved"}), None),
        (
            "edit",
            json!({"path":"a.txt","oldText":"baseline","newText":"approved"}),
            Some("baseline"),
        ),
    ] {
        let place = Place::new();
        let path = place.work().join("a.txt");
        if let Some(initial) = initial {
            std::fs::write(&path, initial).unwrap();
        }
        let server = Server::start(
            100_000,
            vec![Reply::Say("", vec![(tool, args)]), Reply::Say("stopped", vec![])],
        )
        .await;
        let mut rpc = rpc(&place, &server);
        rpc.until("ready").await;
        rpc.send(json!({"type":"prompt","message":"go"})).await;
        let first = rpc.until("approval").await;
        assert!(first["preview"].as_str().unwrap().contains("approved"));
        let concurrent = "baseline\nsomeone else's changes";
        std::fs::write(&path, concurrent).unwrap();
        rpc.send(json!({"type":"approve","call":first["id"]})).await;
        let result = rpc.until("tool_finished").await;
        assert_eq!(read(&path), concurrent, "{tool} must respect the approved version");
        assert_eq!(result["error"], true);
        assert!(result["text"].as_str().unwrap().contains("changed"));
        rpc.until("prompt_finished").await;
    }
}

#[tokio::test]
async fn abort_with_pending_approval_revokes_all_unstarted_actions() {
    let place = Place::new();
    let path = place.work().join("a.txt");
    std::fs::write(&path, "baseline").unwrap();
    let server = Server::start(
        100_000,
        vec![Reply::Say(
            "",
            vec![
                ("write", json!({"path":"a.txt","content":"first"})),
                ("bash", json!({"command":"echo second > b.txt"})),
                ("write", json!({"path":"c.txt","content":"last"})),
            ],
        )],
    )
    .await;
    let mut rpc = rpc(&place, &server);
    rpc.until("ready").await;
    rpc.send(json!({"type":"prompt","message":"go"})).await;
    for _ in 0..2 {
        let proposal = rpc.until("approval").await;
        rpc.send(json!({"type":"approve","call":proposal["id"]})).await;
    }
    rpc.until("approval").await;
    assert_eq!(read(&path), "baseline");
    rpc.send(json!({"type":"abort","id":"stop"})).await;
    assert_eq!(rpc.until("prompt_finished").await["status"], "cancelled");
    assert_eq!(read(&path), "baseline");
    assert!(!place.work().join("b.txt").exists());
    assert!(!place.work().join("c.txt").exists());
    let history = rpc.ask(json!({"type":"get_messages"})).await;
    let messages = history["data"].as_array().unwrap();
    assert_eq!(messages.iter().filter(|m| m["error"] == true).count(), 3);
}

struct Rpc {
    child: Child,
    lines: tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
}

impl Rpc {
    async fn send(&mut self, value: Value) {
        let line = format!("{value}\n");
        self.child.stdin.as_mut().unwrap().write_all(line.as_bytes()).await.unwrap();
    }

    async fn until(&mut self, kind: &str) -> Value {
        loop {
            let line = tokio::time::timeout(Duration::from_secs(20), self.lines.next_line())
                .await
                .unwrap_or_else(|_| panic!("no {kind}"))
                .unwrap()
                .unwrap_or_else(|| panic!("closed before {kind}"));
            let value: Value = serde_json::from_str(&line).unwrap();
            if value["type"] == kind {
                return value;
            }
        }
    }

    async fn ask(&mut self, value: Value) -> Value {
        self.send(value).await;
        self.until("response").await
    }
}

fn rpc(place: &Place, server: &Server) -> Rpc {
    start_rpc(&mut place.command(server, &[]))
}

fn start_rpc(command: &mut Command) -> Rpc {
    let mut child = command.args(["--mode", "rpc"]).stdin(Stdio::piped()).spawn().unwrap();
    let lines = BufReader::new(child.stdout.take().unwrap()).lines();
    Rpc { child, lines }
}

#[tokio::test]
async fn rpc_versions_are_explicit_and_mismatches_fail_before_side_effects() {
    let place = Place::new();
    let mut app = start_rpc(&mut place.code(&["--provider", "openai", "--no-session"]));
    let ready = app.until("ready").await;
    assert_eq!(ready["protocol_version"], 1);
    assert_eq!(ready["agent_version"], env!("CARGO_PKG_VERSION"));
    assert!(ready["capabilities"].as_array().unwrap().contains(&json!("approvals")));
    let invalid = app
        .ask(json!({"type":"bash","command":"touch incompatible",
        "id":"legacy","protocol_version":99}))
        .await;
    assert_eq!(invalid["ok"], false);
    assert_eq!(invalid["id"], "legacy");
    assert!(!place.work().join("incompatible").exists());
    assert_eq!(
        app.ask(json!({"type":"get_state","id":"ok","protocol_version":1})).await["ok"],
        true
    );
    assert_eq!(app.ask(json!({"type":"quit","id":4})).await["ok"], true);
    assert!(app.child.wait().await.unwrap().success());
}

#[tokio::test]
async fn rpc_pipelined_abort_is_not_lost_when_the_turn_starts() {
    let place = Place::new();
    let server = Server::start(100_000, vec![Reply::Hang]).await;
    let mut app = rpc(&place, &server);
    app.until("ready").await;
    let stdin = app.child.stdin.as_mut().unwrap();
    stdin
        .write_all(
            b"{\"id\":1,\"type\":\"prompt\",\"message\":\"go\"}\n{\"id\":2,\"type\":\"abort\"}\n",
        )
        .await
        .unwrap();
    let done =
        tokio::time::timeout(Duration::from_secs(5), app.until("prompt_finished")).await.unwrap();
    assert_eq!(done["status"], "cancelled");
}

#[tokio::test]
async fn pi_unconfigured_prompts_and_resuming_with_a_different_model() {
    let place = Place::new();
    let mut app = start_rpc(&mut place.code(&["--provider", "openai", "--no-session"]));
    let ready = app.until("ready").await;
    assert_eq!(ready["state"]["model"], "(no model)");
    app.send(json!({"type":"prompt","message":"unsent"})).await;
    let result = app.until("prompt_finished").await;
    assert!(result["error"].as_str().unwrap().contains("/login"));
    assert_eq!(app.ask(json!({"type":"get_messages"})).await["data"], json!([]));
    drop(app.child.stdin.take());
    assert!(app.child.wait().await.unwrap().success());

    let server = Server::start(64000, vec![Reply::Say("ok", vec![])]).await;
    place.models(json!({"lab":{"baseUrl":format!("http://127.0.0.1:{}/v1", server.port),
        "models":[{"id":"first","reasoning":true},{"id":"second","reasoning":true}]}}));
    std::fs::write(
        place.dir.path().join("home/settings.json"),
        json!({"defaultThinkingLevel":"low","modelThinkingLevels":{"lab/second":"high"}})
            .to_string(),
    )
    .unwrap();
    for (args, expected) in [
        (&["-m", "lab/first:off"][..], "off"),
        (&["-c"][..], "off"),
        (&["-c", "-m", "lab/second"][..], "high"),
    ] {
        let mut app = start_rpc(&mut place.code(args));
        assert_eq!(app.until("ready").await["state"]["thinking"], expected);
        if args[0] == "-m" {
            app.send(json!({"type":"prompt","message":"first turn"})).await;
            app.until("prompt_finished").await;
        }
        drop(app.child.stdin.take());
        assert!(app.child.wait().await.unwrap().success());
    }
}

#[tokio::test]
async fn rpc_approvals_steering_abort_and_branches() {
    let place = Place::new();
    let server = Server::start(
        100_000,
        vec![
            Reply::Say(
                "",
                vec![
                    ("bash", json!({"command":"echo one > log"})),
                    ("bash", json!({"command":"echo two >> log"})),
                ],
            ),
            Reply::Say("", vec![("bash", json!({"command":"echo three >> log"}))]),
            Reply::Say("answer", vec![]),
            Reply::Say("followed", vec![]),
            Reply::Hang,
            Reply::Say("again", vec![]),
        ],
    )
    .await;
    let mut rpc = rpc(&place, &server);
    assert_eq!(rpc.until("ready").await["state"]["context_window"], 100_000);
    rpc.send(json!({"type":"prompt","message":"go"})).await;
    let first = rpc.until("approval").await;
    assert_eq!(first["preview"], "echo one > log");
    rpc.send(json!({"type":"steer","message":"hurry"})).await;
    rpc.send(json!({"type":"follow_up","message":"and then"})).await;
    rpc.send(json!({"type":"set_name","id":7,"name":"x"})).await;
    let busy = loop {
        let response = rpc.until("response").await;
        if response["id"] == 7 {
            break response;
        }
    };
    assert_eq!(busy["ok"], false, "settings can't change while a prompt runs");
    rpc.send(json!({"type":"deny","call":first["id"],"reason":"use printf"})).await;
    let second = rpc.until("approval").await;
    rpc.send(json!({"type":"approve","call":second["id"],"always":true})).await;
    // "always" covers the third command.
    let done = rpc.until("prompt_finished").await;
    assert_eq!((&done["status"], &done["requests"]), (&json!("completed"), &json!(4)));
    assert_eq!(read(&place.work().join("log")), "two\nthree\n");
    let requests = server.requests();
    let messages = requests[1]["messages"].as_array().unwrap();
    assert!(messages.iter().any(|m| m.to_string().contains("use printf")));
    assert_eq!(messages.last().unwrap()["content"], "hurry");
    assert_eq!(requests[3]["messages"].as_array().unwrap().last().unwrap()["content"], "and then");

    rpc.send(json!({"type":"prompt","message":"slow"})).await;
    rpc.until("text").await;
    rpc.send(json!({"type":"abort"})).await;
    assert_eq!(rpc.until("prompt_finished").await["status"], "cancelled");
    while rpc.ask(json!({"type":"get_tree","id":"tree"})).await["id"] != "tree" {}
    let tree = rpc.ask(json!({"type":"get_tree"})).await["data"].clone();
    let texts: Vec<_> = tree.as_array().unwrap().iter().map(|n| n["text"].clone()).collect();
    assert_eq!(texts, ["go", "hurry", "and then", "slow"]);
    let back = rpc.ask(json!({"type":"rewind","entry":tree[3]["entry"]})).await;
    assert_eq!(back["data"]["text"], "slow");
    rpc.send(json!({"type":"prompt","message":"better"})).await;
    rpc.until("prompt_finished").await;
    let last = server.requests().pop().unwrap()["messages"].to_string();
    assert!(last.contains("better") && !last.contains("slow") && !last.contains("partial"));
    rpc.send(json!({"type":"export","path":"out.html"})).await;
    assert_eq!(rpc.until("response").await["ok"], true);
}

#[tokio::test]
async fn closing_the_connection_stops_running_commands() {
    let place = Place::new();
    let server = Server::start(
        100_000,
        vec![Reply::Say(
            "",
            vec![("bash", json!({"command":"touch started; sleep 2; touch late"}))],
        )],
    )
    .await;
    let mut rpc = rpc(&place, &server);
    rpc.until("ready").await;
    rpc.ask(json!({"type":"set_approve","mode":"all"})).await;
    rpc.send(json!({"type":"prompt","message":"go"})).await;
    rpc.until("tool_started").await;
    while !place.work().join("started").exists() {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    drop(rpc.child.stdin.take());
    tokio::time::timeout(Duration::from_secs(10), rpc.child.wait()).await.unwrap().unwrap();
    tokio::time::sleep(Duration::from_millis(2200)).await;
    assert!(!place.work().join("late").exists());
}

#[tokio::test]
async fn claude_reasoning_is_replayed_until_the_server_rejects_it() {
    let place = Place::new();
    let block = |i: u64, block: Value, delta: Value| {
        vec![
            json!({"type":"content_block_start","index":i,"content_block":block}),
            json!({"type":"content_block_delta","index":i,"delta":delta}),
            json!({"type":"content_block_stop","index":i}),
        ]
    };
    let reply = |middle: Vec<Vec<Value>>, reason: &str| {
        let mut events = vec![json!({"type":"message_start","message":{"usage":{
            "input_tokens":10,"cache_read_input_tokens":90}}})];
        events.extend(middle.into_iter().flatten());
        events.push(json!({"type":"message_delta","delta":{"stop_reason":reason},
            "usage":{"output_tokens":7}}));
        events.push(json!({"type":"message_stop"}));
        Reply::Raw(events)
    };
    let think = || {
        let mut events = block(
            0,
            json!({"type":"thinking","thinking":"","signature":""}),
            json!({"type":"thinking_delta","thinking":"why"}),
        );
        events.insert(
            2,
            json!({"type":"content_block_delta","index":0,
            "delta":{"type":"signature_delta","signature":"sig"}}),
        );
        events
    };
    let call = |i, id: &str| {
        block(
            i,
            json!({"type":"tool_use","id":id,"name":"ls","input":{}}),
            json!({"type":"input_json_delta","partial_json":"{\"path\":\".\"}"}),
        )
    };
    let text = |text: &str| {
        block(0, json!({"type":"text","text":""}), json!({"type":"text_delta","text":text}))
    };
    let bad = r#"{"type":"error","error":{"type":"invalid_request_error",
        "message":"messages.1.content.0: Invalid `signature` in `thinking` block"}}"#;
    let server = Server::start(
        1000,
        vec![
            reply(vec![think(), call(1, "toolu_1"), call(2, "toolu_2")], "tool_use"),
            reply(vec![call(0, "toolu_3")], "tool_use"),
            Reply::Status(400, bad),
            reply(vec![text("done")], "end_turn"),
            reply(vec![text("no")], "refusal"),
        ],
    )
    .await;
    place.settings(&json!({"providers":{"proxy":{"api":"anthropic-messages",
        "base_url":format!("http://127.0.0.1:{}/v1", server.port)}}}));
    let output = place.using("proxy/fake", &server, &["-p", "go"]).output().await.unwrap();
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "done\n",
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let requests = server.requests();
    let second = requests[1]["messages"].as_array().unwrap();
    assert_eq!(
        second[1]["content"][0],
        json!({"type":"thinking","thinking":"why","signature":"sig"})
    );
    assert_eq!(second.len(), 3, "both results share one message");
    assert_eq!(second[2]["content"].as_array().unwrap().len(), 2);
    assert_eq!(second[1]["content"][1]["input"], json!({"path":"."}));
    assert_eq!(requests[2]["messages"][1]["content"][0]["type"], "thinking");
    assert_eq!(requests[3]["messages"][1]["content"][0]["type"], "tool_use");
    assert_eq!(requests[3]["system"], requests[0]["system"]);
    let refused = place.using("proxy/fake", &server, &["-p", "go"]).output().await.unwrap();
    assert!(!refused.status.success());
}

#[tokio::test]
async fn responses_keep_encrypted_reasoning() {
    let place = Place::new();
    let item = json!({"type":"reasoning","id":"rs_1","summary":[],"encrypted_content":"secret"});
    let call = json!({"type":"function_call","id":"fc_1","call_id":"call_1","name":"ls",
        "arguments":"{}"});
    let done = |output: Value| {
        json!({"type":"response.completed","response":{"status":"completed","output":output,
            "usage":{"input_tokens":100,"output_tokens":5,
                "input_tokens_details":{"cached_tokens":40}}}})
    };
    let server = Server::start(
        50_000,
        vec![
            Reply::Raw(vec![
                json!({"type":"response.output_item.done","output_index":0,"item":item}),
                json!({"type":"response.output_item.added","output_index":1,"item":call}),
                json!({"type":"response.output_item.done","output_index":1,"item":call}),
                done(json!([item, call])),
            ]),
            Reply::Raw(vec![
                json!({"type":"response.output_text.delta","output_index":0,"delta":"fine"}),
                done(json!([])),
            ]),
        ],
    )
    .await;
    place.settings(&json!({"providers":{"proxy":{"api":"openai-responses",
        "base_url":format!("http://127.0.0.1:{}/v1", server.port)}}}));
    let output = place.using("proxy/fake", &server, &["-p", "go"]).output().await.unwrap();
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "fine\n",
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let input = server.requests()[1]["input"].to_string();
    assert!(input.contains("secret") && input.contains("function_call_output"), "{input}");
}

#[tokio::test]
async fn mcp_tools_need_approval_and_return_results() {
    let place = Place::new();
    let program = r#"
import sys,json
for line in sys.stdin:
    m=json.loads(line)
    if "id" not in m: continue
    r={"initialize":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"t","version":"1"}},
       "tools/list":{"tools":[{"name":"twice","description":"d","inputSchema":{"type":"object"}}]}}.get(m["method"])
    if m["method"]=="tools/call": r={"content":[{"type":"text","text":str(m["params"]["arguments"]["n"]*2)}]}
    print(json.dumps({"jsonrpc":"2.0","id":m["id"],"result":r}),flush=True)
"#;
    place.settings(&json!({"mcp":{
        "calc":{"command":["/usr/bin/env","python3","-c",program]},
        "gone":{"command":["/nonexistent/server"]}}}));
    let script =
        |name| vec![Reply::Say("", vec![(name, json!({"n":21}))]), Reply::Say("ok", vec![])];
    let server = Server::start(50_000, script("mcp__calc__twice")).await;
    let output = place.run(&server, &["-p", "--approve", "all", "go"]).await;
    let problems = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(output.status.success() && problems.contains("gone"), "{problems}");
    let requests = server.requests();
    assert!(
        requests[0]["tools"].to_string().contains("mcp__calc__twice"),
        "{}",
        requests[0]["tools"]
    );
    assert_eq!(results(&requests[1]), ["42"]);
    let server = Server::start(50_000, script("mcp__calc__twice")).await;
    place.run(&server, &["-p", "go"]).await;
    assert!(results(&server.requests()[1])[0].contains("needs approval"));
}

#[tokio::test]
async fn unsaved_conversations_leave_nothing_behind() {
    let place = Place::new();
    let server =
        Server::start(50_000, vec![Reply::Say("one", vec![]), Reply::Say("two", vec![])]).await;
    let mut command = place.command(&server, &["--mode", "rpc", "--no-session"]);
    let mut child = command.stdin(Stdio::piped()).spawn().unwrap();
    let lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut rpc = Rpc { child, lines };
    for command in [json!({"type":"fork"}), json!({"type":"new_session"})] {
        rpc.send(json!({"type":"prompt","message":"go"})).await;
        rpc.until("prompt_finished").await;
        assert_eq!(rpc.ask(command).await["ok"], true);
    }
    assert!(!place.dir.path().join("home/code-sessions").exists());
}

#[tokio::test]
async fn pi_style_models_keys_and_patterns() {
    let place = Place::new();
    let server = Server::start(
        50_000,
        vec![Reply::Say("one", vec![]), Reply::Say("two", vec![]), Reply::Say("three", vec![])],
    )
    .await;
    let models = json!({"providers":{"corp":{
        "baseUrl":format!("http://127.0.0.1:{}/v1", server.port),
        "api":"openai-completions",
        "apiKey":"$CORP_KEY_FOR_TEST",
        "models":[{"id":"fake","name":"Corp Fake Coder","reasoning":true,
            "thinkingLevelMap":{"high":"turbo"},"samplingParams":{"top_k":5}}]}}});
    let home = place.dir.path().join("home");
    place.settings(&json!({}));
    std::fs::write(home.join("models.json"), models.to_string()).unwrap();
    let run = |args: &[&str], env: Option<&str>| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_xu"));
        command
            .args(args)
            .current_dir(place.work())
            .env("XU_HOME", &home)
            .env("HOME", place.dir.path().join("user"))
            .env_remove("CORP_KEY_FOR_TEST")
            .stdin(Stdio::null())
            .kill_on_drop(true);
        if let Some(value) = env {
            command.env("CORP_KEY_FOR_TEST", value);
        }
        command.output()
    };
    // The key comes from the variable named in apiKey; the name fragment finds the model.
    let output =
        run(&["-p", "-m", "fake coder:high", "go"], Some("sk-from-env-0001")).await.unwrap();
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "one\n",
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    // A stored key wins over models.json, and --api-key over both.
    let login = Command::new(env!("CARGO_BIN_EXE_xu"))
        .args(["--login", "corp"])
        .env("XU_HOME", &home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut login = login;
    login.stdin.take().unwrap().write_all(b"sk-stored-0002\n").await.unwrap();
    assert!(login.wait().await.unwrap().success());
    run(&["-p", "-m", "corp/fake", "go"], Some("sk-from-env-0001")).await.unwrap();
    run(&["-p", "--provider", "corp", "-m", "fake", "--api-key", "sk-flag-0003", "go"], None)
        .await
        .unwrap();
    let requests = server.requests();
    let keys: Vec<&str> = requests.iter().map(|r| r["_key"].as_str().unwrap()).collect();
    assert_eq!(keys, ["Bearer sk-from-env-0001", "Bearer sk-stored-0002", "Bearer sk-flag-0003"]);
    assert_eq!(
        (&requests[0]["reasoning_effort"], &requests[0]["top_k"]),
        (&json!("turbo"), &json!(5))
    );
    let logout = run(&["--logout", "corp"], None).await.unwrap();
    assert!(String::from_utf8_lossy(&logout.stdout).contains("removed"));
    let text = std::fs::read_to_string(home.join("auth.json")).unwrap();
    assert!(!text.contains("sk-stored"));
}

#[tokio::test]
async fn pi_gemini_streams_parallel_calls_and_replays_signatures_and_usage() {
    let place = Place::new();
    let calls = json!({"candidates":[{"content":{"parts":[
        {"text":"plan","thought":true},
        {"functionCall":{"id":"a","name":"ls","args":{"path":"."}},"thoughtSignature":"YWJj"},
        {"functionCall":{"id":"b","name":"ls","args":{"path":"."}}}
    ]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":120,"cachedContentTokenCount":20,
        "thoughtsTokenCount":7,"candidatesTokenCount":3}});
    let done =
        json!({"candidates":[{"content":{"parts":[{"text":"done"}]},"finishReason":"STOP"}]});
    let server = Server::start(50_000, vec![Reply::Raw(vec![calls]), Reply::Raw(vec![done])]).await;
    place.models(json!({"google":{"baseUrl":format!("http://127.0.0.1:{}/v1beta",server.port)}}));
    let result = place
        .code(&["--mode", "json", "-m", "google/gemini-4-argon:high", "go"])
        .env("GEMINI_API_KEY", "fake-google-key")
        .output()
        .await
        .unwrap();
    let text = String::from_utf8(result.stdout).unwrap();
    assert!(result.status.success(), "{} {text}", String::from_utf8_lossy(&result.stderr));
    let replies: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .filter(|v| v["type"] == "reply")
        .collect();
    assert_eq!(
        replies[0]["message"]["usage"],
        json!({"input":100,"output":10,"cache_read":20,"cache_write":0})
    );
    assert!(!text.contains("fake-google-key"));
    let requests = server.requests();
    assert_eq!(requests.len(), 2);
    let first = &requests[0];
    assert_eq!(first["_path"], "/v1beta/models/gemini-4-argon:streamGenerateContent?alt=sse");
    assert_eq!(first["_headers"]["x-goog-api-key"], "fake-google-key");
    assert!(first["_headers"].get("authorization").is_none());
    assert!(first["systemInstruction"]["parts"][0]["text"].is_string());
    assert_eq!(first["systemInstruction"]["role"], "user");
    assert_eq!(first["generationConfig"]["thinkingConfig"]["thinkingLevel"], "HIGH");
    assert!(first["tools"][0]["functionDeclarations"][0]["parametersJsonSchema"].is_object());
    let history = &requests[1]["contents"];
    assert_eq!(history[1]["role"], "model");
    assert_eq!(history[1]["parts"][1]["thoughtSignature"], "YWJj");
    assert_eq!(history[2]["parts"][0]["functionResponse"]["id"], "a");
    assert_eq!(history[2]["parts"][1]["functionResponse"]["name"], "ls");
}

fn responses_text(text: &str) -> Reply {
    Reply::Raw(vec![
        json!({"type":"response.output_text.delta","output_index":0,"delta":text}),
        json!({"type":"response.completed","response":{"status":"completed","output":[]}}),
    ])
}

#[tokio::test]
async fn pi_openai_codex_and_copilot_use_subscription_credentials_only_for_their_provider() {
    let place = Place::new();
    let server = Server::start(
        50_000,
        vec![responses_text("one"), responses_text("two"), responses_text("three")],
    )
    .await;
    let url = format!("http://127.0.0.1:{}", server.port);
    place.models(json!({"openai-codex":{"baseUrl":format!("{url}/backend-api")},
        "github-copilot":{"baseUrl":url}, "openai":{"baseUrl":format!("{url}/v1")}}));
    let credentials = json!({
        "openai-codex":{"type":"oauth","access":"fake-sub-access","accountId":"acct-demo","refresh":"fake-sub-refresh","expires":4102444800000u64},
        "github-copilot":{"type":"oauth","access":"fake-copilot-access","refresh":"fake-copilot-refresh","expires":4102444800000u64,"availableModelIds":["gpt-6.1-sol"]},
        "openai":{"type":"oauth","access":"fake-openai-access","refresh":"fake-openai-refresh","expires":4102444800000u64}
    });
    std::fs::write(place.dir.path().join("home/auth.json"), credentials.to_string()).unwrap();
    for model in ["openai-codex/gpt-6.2-sol", "github-copilot/gpt-6.1-sol", "openai/gpt-6.2-sol"] {
        let out = place
            .code(&["-p", "-m", model, "go"])
            .env("OPENAI_API_KEY", "unused-key")
            .output()
            .await
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }
    let list = place.code(&["--list-models", "github-copilot"]).output().await.unwrap();
    assert_eq!(String::from_utf8_lossy(&list.stdout), "github-copilot/gpt-6.1-sol\n");
    let sent = server.requests();
    assert_eq!(sent[0]["_path"], "/backend-api/codex/responses");
    assert_eq!(sent[0]["_key"], "Bearer fake-sub-access");
    assert_eq!(sent[0]["_headers"]["chatgpt-account-id"], "acct-demo");
    assert_eq!(sent[0]["_headers"]["openai-beta"], "responses=experimental");
    assert_eq!(sent[0]["parallel_tool_calls"], true);
    assert_eq!(sent[1]["_key"], "Bearer fake-copilot-access");
    assert_eq!(sent[1]["_headers"]["x-initiator"], "user");
    assert!(sent[1]["_headers"].get("chatgpt-account-id").is_none());
    assert_eq!(sent[2]["_key"], "Bearer fake-openai-access");
    assert_eq!(sent[2]["_path"], "/v1/responses");
    assert!(sent[2].get("max_output_tokens").is_none());
    assert!(!serde_json::to_string(&sent).unwrap().contains("refresh"));
}

#[tokio::test]
async fn pi_login_collects_provider_fields_atomically_and_does_not_echo_them() {
    use std::os::unix::fs::PermissionsExt;
    let place = Place::new();
    let saved = place.dir.path().join("home/auth.json");
    let read = || serde_json::from_slice::<Value>(&std::fs::read(&saved).unwrap()).unwrap();
    for (provider, method, input, expected) in [
        (
            "amazon-bedrock",
            "aws-profile",
            "my-profile\n",
            json!({"type":"api_key","env":{"AWS_PROFILE":"my-profile"}}),
        ),
        (
            "google-vertex",
            "adc",
            "an-internal-project\nus-central1\n",
            json!({"type":"api_key","env":{"GOOGLE_CLOUD_PROJECT":"an-internal-project","GOOGLE_CLOUD_LOCATION":"us-central1"}}),
        ),
        (
            "google-vertex",
            "service-account",
            "another-project\nglobal\n/private/example-service-account.json\n",
            json!({"type":"api_key","env":{"GOOGLE_CLOUD_PROJECT":"another-project","GOOGLE_CLOUD_LOCATION":"global","GOOGLE_APPLICATION_CREDENTIALS":"/private/example-service-account.json"}}),
        ),
        (
            "cloudflare-ai-gateway",
            "api-key",
            "sk-not-a-real-token\nsample-account\nsample-gateway\n",
            json!({"type":"api_key","key":"sk-not-a-real-token","env":{"CLOUDFLARE_ACCOUNT_ID":"sample-account","CLOUDFLARE_GATEWAY_ID":"sample-gateway"}}),
        ),
    ] {
        let mut child = place
            .code(&["--login", provider, "--login-method", method])
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input.as_bytes()).await.unwrap();
        let output = child.wait_with_output().await.unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        for field in input.lines() {
            assert!(!String::from_utf8_lossy(&output.stdout).contains(field));
            assert!(!String::from_utf8_lossy(&output.stderr).contains(field));
        }
        assert_eq!(read()[provider], expected);
        assert_eq!(std::fs::metadata(&saved).unwrap().permissions().mode() & 0o777, 0o600);
    }
    let before = read();
    let mut partial =
        place.code(&["--login", "cloudflare-ai-gateway"]).stdin(Stdio::piped()).spawn().unwrap();
    partial.stdin.take().unwrap().write_all(b"sk-incomplete-secret\n").await.unwrap();
    assert!(!partial.wait().await.unwrap().success());
    assert!(
        !place
            .code(&["--login", "google-vertex", "--login-method", "aws-profile"])
            .output()
            .await
            .unwrap()
            .status
            .success()
    );
    assert_eq!(read(), before);
    assert!(
        place
            .code(&["--login", "amazon-bedrock", "--login-method", "credential-chain"])
            .output()
            .await
            .unwrap()
            .status
            .success()
    );
    assert_eq!(read()["amazon-bedrock"], json!({"type":"api_key"}));
}

#[tokio::test]
async fn pi_credential_commands_are_lazy_and_follow_their_source_lifetime() {
    let place = Place::new();
    let server = Server::start(
        50_000,
        vec![
            Reply::Say("one", vec![]),
            Reply::Say("two", vec![]),
            Reply::Say("three", vec![]),
            Reply::Say("four", vec![]),
        ],
    )
    .await;
    place.models(json!({"lab":{"baseUrl":format!("http://127.0.0.1:{}/v1",server.port),
        "models":[{"id":"demo"}], "apiKey":"!printf c >> calls; printf configured-demo",
        "headers":{"x-user-scope":"!printf h >> headers; printf team-demo"}}}));
    let credentials = place.dir.path().join("home/auth.json");
    std::fs::write(
        &credentials,
        json!({"lab":{"type":"api_key",
        "key":"!printf a >> calls; printf stored-demo"}})
        .to_string(),
    )
    .unwrap();
    let mut app = start_rpc(&mut place.code(&["--provider", "lab", "--no-session"]));
    app.until("ready").await;
    app.ask(json!({"type":"get_available_models"})).await;
    assert!(!place.work().join("calls").exists() && !place.work().join("headers").exists());
    for turn in 0..4 {
        if turn == 2 {
            std::fs::write(&credentials, "{}").unwrap();
        }
        app.send(json!({"type":"prompt","message":"go"})).await;
        app.until("prompt_finished").await;
    }
    drop(app.child.stdin.take());
    assert!(app.child.wait().await.unwrap().success());
    assert_eq!(std::fs::read_to_string(place.work().join("calls")).unwrap(), "acc");
    assert_eq!(std::fs::read_to_string(place.work().join("headers")).unwrap(), "hhhh");
    let seen = server.requests();
    assert_eq!(seen.len(), 4);
    for (i, request) in seen.iter().enumerate() {
        let expected = if i < 2 { "Bearer stored-demo" } else { "Bearer configured-demo" };
        assert_eq!(request["_key"], expected);
        assert_eq!(request["_headers"]["x-user-scope"], "team-demo");
    }
}

#[tokio::test]
async fn pi_radius_login_replaces_the_baseline_and_keeps_only_chat_metadata() {
    let place = Place::new();
    let model = json!({
        "id":"team-coder", "name":"Team Coder", "input":["text","image"], "reasoning":true,
        "cost":{"input":2,"output":4}, "contextWindow":66000, "maxTokens":10240,
        "thinkingLevelMap":{"high":"maximum"}, "baseUrl":"https://wrong.invalid",
        "api":"openai-completions", "headers":{"x-leak":"!echo unsafe > injected"}
    });
    let server = Server::start(
        60_000,
        vec![
            Reply::Catalog(vec![
                model.clone(),
                json!({"id":"not-a-chat-model","type":"classifier"}),
            ]),
            Reply::Raw(vec![
                json!({"type":"text_start","contentIndex":0}),
                json!({"type":"text_delta","contentIndex":0,"delta":"ok"}),
                json!({"type":"text_end","contentIndex":0,"content":"ok"}),
                json!({"type":"done","reason":"stop","usage":{"input":5,"output":1}}),
            ]),
            Reply::Catalog(vec![model.clone()]),
        ],
    )
    .await;
    let origin = format!("http://127.0.0.1:{}", server.port);
    place.models(json!({"radius":{"oauth":"radius","baseUrl":origin,
        "modelOverrides":{"team-coder":{"maxTokens":8192}}}}));
    let mut login = place
        .code(&["--login", "radius", "--login-method", "api-key"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    login.stdin.take().unwrap().write_all(b"fake-gateway-key\n").await.unwrap();
    let login = login.wait_with_output().await.unwrap();
    assert!(login.status.success(), "{}", String::from_utf8_lossy(&login.stderr));
    let path = place.dir.path().join("home/models-store.json");
    let cached = std::fs::read_to_string(&path).unwrap();
    for secret in ["fake-gateway-key", "wrong.invalid", "injected", "not-a-chat-model"] {
        assert!(!cached.contains(secret), "{secret}");
    }
    let list = place.code(&["--list-models", "radius"]).output().await.unwrap();
    assert_eq!(String::from_utf8_lossy(&list.stdout).trim(), "radius/team-coder");
    let mut app = start_rpc(&mut place.code(&["--provider", "radius", "--no-session"]));
    assert_eq!(app.until("ready").await["state"]["model"], "radius/team-coder");
    let selected =
        app.ask(json!({"type":"set_model","provider":"radius","modelId":"team-coder"})).await;
    assert_eq!(selected["data"]["maxTokens"], 8192);
    assert_eq!(selected["data"]["contextWindow"], 66000);
    assert_eq!(selected["data"]["api"], "pi-messages");
    drop(app.child.stdin.take());
    assert!(app.child.wait().await.unwrap().success());
    assert_eq!(server.requests().len(), 1);
    let hidden =
        place.code(&["-p", "-m", "radius/deepseek-v4.1-flash", "go"]).output().await.unwrap();
    assert!(!hidden.status.success());
    assert!(String::from_utf8_lossy(&hidden.stderr).contains("does not offer"));
    let response = place.code(&["-p", "--provider", "radius", "go"]).output().await.unwrap();
    assert!(response.status.success(), "{}", String::from_utf8_lossy(&response.stderr));
    let requests = server.requests();
    assert_eq!(requests[0]["_path"], "/v1/config");
    assert_eq!(requests[0]["_key"], "Bearer fake-gateway-key");
    assert_eq!(requests[1]["_path"], "/v1/messages");
    assert_eq!(requests[1]["_key"], "Bearer fake-gateway-key");
    assert_eq!(requests[1]["model"], "team-coder");
    assert!(requests[1]["options"]["maxTokens"].is_null());
    assert!(requests[1]["_headers"]["x-leak"].is_null());
    assert!(!place.work().join("injected").exists());
    let logout = place.code(&["--logout", "radius"]).output().await.unwrap();
    assert!(logout.status.success());
    assert_eq!(std::fs::read_to_string(&path).unwrap().trim(), "{}");

    // Older pi OAuth entries carry the catalog in gatewayConfig instead.
    place.models(json!({"team":{"oauth":"radius","baseUrl":origin}}));
    let path = place.dir.path().join("home/auth.json");
    let mut auth = json!({"team":{"type":"oauth","access":"gateway-token","refresh":"old-refresh",
        "expires":4102444800000_u64, "gateway":origin,
        "gatewayConfig":{"baseUrl":format!("{origin}/v1"),"models":[model]}}});
    std::fs::write(&path, auth.to_string()).unwrap();
    let list = place.code(&["--list-models", "team"]).output().await.unwrap();
    assert_eq!(String::from_utf8_lossy(&list.stdout).trim(), "team/team-coder");
    auth["team"]["gateway"] = json!("https://previous.invalid");
    std::fs::write(&path, auth.to_string()).unwrap();
    let refused = place.code(&["-p", "--provider", "team", "go"]).output().await.unwrap();
    assert!(String::from_utf8_lossy(&refused.stderr).contains("gateway changed"));
    assert_eq!(server.requests().len(), 2);
    let inline = place
        .code(&["--provider", "team", "--api-key", "runtime-gateway-key", "--list-models"])
        .output()
        .await
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&inline.stdout).trim(), "team/team-coder");
    assert_eq!(server.requests()[2]["_key"], "Bearer runtime-gateway-key");
    assert_eq!(std::fs::read_to_string(path).unwrap(), auth.to_string());
    assert_eq!(
        std::fs::read_to_string(place.dir.path().join("home/models-store.json")).unwrap().trim(),
        "{}"
    );
}

#[tokio::test]
async fn pi_device_login_refresh_and_logout_keep_tokens_out_of_model_requests() {
    use std::os::unix::fs::PermissionsExt;
    let place = Place::new();
    let server=Server::start(100_000,vec![
        Reply::Status(200,r#"{"device_code":"fake-device-secret","user_code":"DEMO-1234","interval":1,"verification_uri":"https://example.org/device","expires_in":30}"#),
        Reply::Status(400,r#"{"error":"authorization_pending"}"#),
        Reply::Status(200,r#"{"access_token":"old-access-token","refresh_token":"old-refresh-token","expires_in":3600}"#),
        Reply::Status(200,r#"{"access_token":"new-access-token","refresh_token":"new-refresh-token","expires_in":3600}"#),
        Reply::Say("refreshed",vec![]),
        Reply::Say("API key",vec![]),
    ]).await;
    let origin = format!("http://127.0.0.1:{}", server.port);
    place.models(
        json!({"team":{"api":"openai-completions","oauth":"radius","baseUrl":format!("{origin}/v1"),
        "models":[{"id":"coder"}]}}),
    );
    let path = place.dir.path().join("home/auth.json");
    let login = tokio::time::timeout(
        Duration::from_secs(10),
        place.code(&["--login", "team", "--login-method", "device-code"]).output(),
    )
    .await
    .unwrap()
    .unwrap();
    let stderr = String::from_utf8_lossy(&login.stderr);
    assert!(login.status.success(), "{stderr}");
    assert!(stderr.contains("DEMO-1234"));
    assert!(!stderr.contains("old-refresh-token") && !stderr.contains("fake-device-secret"));
    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    let mut auth: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(auth["team"]["refresh"], "old-refresh-token");
    auth["team"]["expires"] = json!(1);
    std::fs::write(&path, auth.to_string()).unwrap();
    let listing = place.code(&["--list-models", "team"]).output().await.unwrap();
    assert!(listing.status.success());
    assert_eq!(server.requests().len(), 3, "listing must not refresh tokens");
    let output = place.code(&["-p", "-m", "team/coder", "hello"]).output().await.unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let auth: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(auth["team"]["refresh"], "new-refresh-token");
    let logout = place.code(&["--logout", "team"]).output().await.unwrap();
    assert!(logout.status.success());
    let output = place
        .code(&["-p", "--provider", "team", "--api-key", "runtime-key", "hello"])
        .output()
        .await
        .unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let requests = server.requests();
    assert_eq!(requests[0]["_path"], "/v1/oauth/device");
    assert_eq!(requests[1]["device_code"], "fake-device-secret");
    assert_eq!(requests[3]["_path"], "/v1/oauth/token");
    assert_eq!(requests[3]["grant_type"], "refresh_token");
    assert_eq!(requests[3]["refresh_token"], "old-refresh-token");
    assert_eq!(requests[4]["_key"], "Bearer new-access-token");
    assert!(!requests[4].to_string().contains("refresh-token"));
    assert_eq!(requests[5]["_key"], "Bearer runtime-key");
    assert!(!std::fs::read_to_string(path).unwrap().contains("token"));
}

#[tokio::test]
async fn pi_mistral_conversations_use_native_reasoning_and_matching_tool_ids() {
    let place = Place::new();
    let server=Server::start(50_000,vec![Reply::Raw(vec![
        json!({"choices":[{"delta":{"content":[{"type":"thinking","thinking":[{"type":"text","text":"plan"}]}]}}]}),
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call-id-from-previous-service","function":{"name":"ls","arguments":"{}"}}]},"finish_reason":"tool_calls"}],
            "usage":{"prompt_tokens":77,"num_cached_tokens":7,"completion_tokens":4}}),
    ]),Reply::Raw(vec![json!({"choices":[{"delta":{"content":[{"type":"text","text":"done"}]},"finish_reason":"stop"}]})])]).await;
    place.models(json!({"mistral":{"baseUrl":format!("http://127.0.0.1:{}",server.port),
        "models":[{"id":"reasoner","reasoning":true}]}}));
    let output = place
        .code(&["--mode", "json", "-m", "mistral/reasoner:high", "go"])
        .env("MISTRAL_API_KEY", "demo-api-key")
        .output()
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success(), "{} {text}", String::from_utf8_lossy(&output.stderr));
    assert!(text.contains("\"cache_read\":7") && text.contains("done"));
    let requests = server.requests();
    let first = &requests[0];
    assert_eq!(first["_path"], "/v1/chat/completions");
    assert_eq!(first["prompt_mode"], "reasoning");
    assert!(first["prompt_cache_key"].is_string());
    assert!(first.get("stream_options").is_none());
    let history = &requests[1]["messages"];
    assert_eq!(history[2]["content"][0]["thinking"][0]["text"], "plan");
    let id = history[2]["tool_calls"][0]["id"].as_str().unwrap();
    assert_eq!(id.len(), 9);
    assert_eq!(history[3]["tool_call_id"], id);
    assert_eq!(history[3]["name"], "ls");
}

#[tokio::test]
async fn pi_chat_compat_replays_structured_reasoning_with_the_originating_model() {
    let place = Place::new();
    let server=Server::start(50_000,vec![Reply::Raw(vec![
        json!({"choices":[{"delta":{"reasoning_text":"plan","reasoning_details":[{"type":"reasoning.encrypted","index":0,"data":"one"}]}}]}),
        json!({"choices":[{"delta":{"reasoning_details":[{"type":"reasoning.encrypted","index":0,"data":"two"}],
            "tool_calls":[{"index":0,"id":"abc","function":{"name":"ls","arguments":"{}"}}]},"finish_reason":"tool_calls"}]}),
    ]),Reply::Say("finished",vec![])]).await;
    place.models(json!({"team":{"baseUrl":format!("http://127.0.0.1:{}/v1",server.port),"api":"openai-completions",
        "models":[{"id":"coder","reasoning":true}],
        "compat":{"supportsDeveloperRole":true,"supportsStrictMode":true,"requiresNonNullAssistantContent":true,
            "requiresToolResultName":true,"requiresReasoningContentOnAssistantMessages":true}}}));
    let output = place.code(&["-p", "-m", "team/coder", "go"]).output().await.unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let requests = server.requests();
    assert_eq!(requests[0]["tools"][0]["function"]["strict"], false);
    let history = &requests[1]["messages"];
    assert_eq!(history[0]["role"], "developer");
    assert_eq!(history[2]["content"], "");
    assert_eq!(history[2]["reasoning_details"][0]["data"], "onetwo");
    assert_eq!(history[2]["reasoning_content"], "");
    assert!(history[2].get("reasoning_text").is_none());
    assert_eq!(history[3]["name"], "ls");
}

#[tokio::test]
async fn pi_messages_carries_tools_results_signatures_and_resumes() {
    let place = Place::new();
    let done = || {
        Reply::Raw(vec![
            json!({"type":"text_start","contentIndex":0}),
            json!({"type":"text_delta","contentIndex":0,"delta":"ok"}),
            json!({"type":"text_end","contentIndex":0,"content":"ok","contentSignature":"txt-signature"}),
            json!({"type":"done","reason":"stop","usage":{"input":94,"output":1}}),
        ])
    };
    let server=Server::start(50_000,vec![Reply::Raw(vec![
        json!({"type":"start"}),
        json!({"type":"thinking_start","contentIndex":0}),
        json!({"type":"thinking_delta","contentIndex":0,"delta":"think"}),
        json!({"type":"thinking_end","contentIndex":0,"content":"think","contentSignature":"signed"}),
        json!({"type":"toolcall_start","contentIndex":1,"id":"a","toolName":"ls"}),
        json!({"type":"toolcall_delta","contentIndex":1,"delta":"{\"path\":\".\"}"}),
        json!({"type":"toolcall_end","contentIndex":1,"toolCall":{"type":"toolCall","id":"a","name":"ls","arguments":{"path":"."}}}),
        json!({"type":"done","reason":"toolUse","usage":{"input":90,"output":4,"cacheRead":5,"cacheWrite":6}}),
    ]),done(),done()]).await;
    place.models(json!({"radius":{"baseUrl":format!("http://127.0.0.1:{}/v1",server.port)}}));
    for args in [&["-p", "-m", "radius/deepseek-v4.1-flash:high", "go"][..], &["-p", "-c", "more"]]
    {
        let result =
            place.code(args).env("RADIUS_API_KEY", "fake-radius-key").output().await.unwrap();
        assert!(
            result.status.success(),
            "{} {}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
    }
    let requests = server.requests();
    assert_eq!(requests.len(), 3);
    assert_eq!(requests[0]["_path"], "/v1/messages");
    assert_eq!(requests[0]["_key"], "Bearer fake-radius-key");
    assert!(requests[0]["options"]["sessionId"].is_string());
    assert_eq!(requests[0]["options"]["reasoning"], "high");
    assert!(requests[0]["options"].get("maxTokens").is_none());
    let history = &requests[1]["context"]["messages"];
    assert_eq!(history[0]["role"], "system");
    assert!(history[0]["toolsAdded"][0]["parameters"].is_object());
    assert_eq!(history[1]["content"], "go");
    assert_eq!(history[2]["content"][0]["thinkingSignature"], "signed");
    assert_eq!(history[2]["usage"]["cacheRead"], 5);
    assert_eq!(history[2]["content"][1]["arguments"]["path"], ".");
    assert_eq!(history[3]["toolCallId"], "a");
    assert_eq!(
        requests[2]["context"]["messages"][4]["content"][0]["textSignature"],
        "txt-signature"
    );
}

#[tokio::test]
async fn pi_google_interactions_builds_steps_and_replays_only_signed_thoughts() {
    let place = Place::new();
    let server=Server::start(50_000,vec![Reply::Raw(vec![
        json!({"event_type":"step.start","index":0,"step":{"type":"thought","signature":"a"}}),
        json!({"event_type":"step.delta","index":0,"delta":{"type":"thought_signature","signature":"bc"}}),
        json!({"event_type":"step.delta","index":0,"delta":{"type":"thought_summary","content":{"type":"text","text":"plan"}}}),
        json!({"event_type":"step.stop","index":0}),
        json!({"event_type":"step.start","index":1,"step":{"type":"function_call","id":"a","name":"ls"}}),
        json!({"event_type":"step.delta","index":1,"delta":{"type":"arguments_delta","arguments":"{}"}}),
        json!({"event_type":"step.stop","index":1}),
        json!({"event_type":"interaction.completed","interaction":{"status":"requires_action",
            "usage":{"total_input_tokens":80,"total_cached_tokens":20,"total_output_tokens":12,"total_thought_tokens":4}}})
    ]),Reply::Raw(vec![
        json!({"event_type":"step.start","index":1,"step":{"type":"model_output"}}),
        json!({"event_type":"step.delta","index":1,"delta":{"type":"text","text":"fine"}}),
        json!({"event_type":"step.stop","index":1}),
        json!({"event_type":"interaction.completed","interaction":{"status":"completed"}})
    ])]).await;
    place.models(
        json!({"google-ai-ultra":{"baseUrl":format!("http://127.0.0.1:{}/v1beta",server.port)}}),
    );
    std::fs::write(
        place.dir.path().join("home/auth.json"),
        json!({"google-ai-ultra":{"type":"oauth",
        "access":"fake-google-ultra","refresh":"demo-refresh","expires":4102444800000u64}})
        .to_string(),
    )
    .unwrap();
    let result = place
        .code(&["--mode", "json", "-m", "google-ai-ultra/gemini-4-hydrogen:high", "go"])
        .output()
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&result.stdout);
    assert!(result.status.success(), "{} {text}", String::from_utf8_lossy(&result.stderr));
    assert!(text.contains("\"input\":60") && text.contains("\"output\":16"));
    let requests = server.requests();
    assert_eq!(requests[0]["_path"], "/v1beta/interactions:createPerUserQuota");
    assert_eq!(requests[0]["_key"], "Bearer fake-google-ultra");
    assert_eq!(requests[0]["generation_config"]["thinking_level"], "high");
    assert_eq!(requests[0]["store"], false);
    let input = &requests[1]["input"];
    assert_eq!(input[1]["signature"], "abc");
    assert_eq!(input[1]["summary"][0]["text"], "plan");
    assert_eq!(input[2]["type"], "function_call");
    assert_eq!(input[3]["call_id"], "a");
}

fn aws_frame(name: &str, data: &Value) -> Vec<u8> {
    let mut headers = vec![];
    for (key, value) in
        [(":message-type", "event"), (":event-type", name), (":content-type", "application/json")]
    {
        headers.push(key.len() as u8);
        headers.extend(key.as_bytes());
        headers.push(7);
        headers.extend((value.len() as u16).to_be_bytes());
        headers.extend(value.as_bytes());
    }
    let body = data.to_string();
    let total = 16 + headers.len() + body.len();
    let mut buf = (total as u32).to_be_bytes().to_vec();
    buf.extend((headers.len() as u32).to_be_bytes());
    buf.extend(crc32fast::hash(&buf).to_be_bytes());
    buf.extend(headers);
    buf.extend(body.as_bytes());
    buf.extend(crc32fast::hash(&buf).to_be_bytes());
    buf
}

#[tokio::test]
async fn pi_bedrock_streams_signed_reasoning_and_switches_between_bearer_and_iam() {
    let place = Place::new();
    let done = || {
        Reply::Aws(vec![
            ("contentBlockDelta", json!({"contentBlockIndex":0,"delta":{"text":"done"}})),
            ("contentBlockStop", json!({"contentBlockIndex":0})),
            ("messageStop", json!({"stopReason":"end_turn"})),
        ])
    };
    let server=Server::start(50_000,vec![Reply::Aws(vec![
        ("messageStart",json!({"role":"assistant"})),
        ("contentBlockDelta",json!({"contentBlockIndex":0,"delta":{"reasoningContent":{"text":"plan"}}})),
        ("contentBlockDelta",json!({"contentBlockIndex":0,"delta":{"reasoningContent":{"signature":"sig"}}})),
        ("contentBlockStop",json!({"contentBlockIndex":0})),
        ("contentBlockStart",json!({"contentBlockIndex":1,"start":{"toolUse":{"toolUseId":"call_1","name":"ls"}}})),
        ("contentBlockDelta",json!({"contentBlockIndex":1,"delta":{"toolUse":{"input":"{}"}}})),
        ("contentBlockStop",json!({"contentBlockIndex":1})),
        ("messageStop",json!({"stopReason":"tool_use"})),
        ("metadata",json!({"usage":{"inputTokens":26,"outputTokens":9,"cacheReadInputTokens":47,"cacheWriteInputTokens":22}})),
    ]),done(),done(),done()]).await;
    place.models(
        json!({"amazon-bedrock":{"baseUrl":format!("http://127.0.0.1:{}/aws",server.port)}}),
    );
    let result = place
        .code(&["--mode", "json", "--provider", "amazon-bedrock", "--thinking", "high", "go"])
        .env("AWS_BEARER_TOKEN_BEDROCK", "bedrock-demo")
        .output()
        .await
        .unwrap();
    let text = String::from_utf8_lossy(&result.stdout);
    assert!(result.status.success(), "{} {text}", String::from_utf8_lossy(&result.stderr));
    assert!(text.contains("\"cache_read\":47") && text.contains("\"cache_write\":22"));
    let result = place
        .code(&["-p", "-m", "amazon-bedrock/anthropic.claude-3-5-sonnet-20241022-v2:0", "go"])
        .env("AWS_ACCESS_KEY_ID", "demo-access-id")
        .env("AWS_SECRET_ACCESS_KEY", "demo-private-secret")
        .env("AWS_REGION", "us-west-2")
        .env("AWS_SESSION_TOKEN", "demo-iam-session")
        .output()
        .await
        .unwrap();
    assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
    let home = place.dir.path().join("home");
    std::fs::write(
        home.join("auth.json"),
        json!({"amazon-bedrock":{"type":"api_key","env":{"AWS_PROFILE":"project"}}}).to_string(),
    )
    .unwrap();
    let config = place.dir.path().join("user/.aws");
    std::fs::create_dir(&config).unwrap();
    std::fs::write(
        config.join("credentials"),
        "[project]\naws_access_key_id=profile-id\naws_secret_access_key=profile-secret\n",
    )
    .unwrap();
    std::fs::write(config.join("config"), "[profile project]\nregion=us-east-2\n").unwrap();
    let result = place
        .code(&["-p", "--provider", "amazon-bedrock", "go"])
        .env("AWS_ACCESS_KEY_ID", "other-access-id")
        .env("AWS_SECRET_ACCESS_KEY", "another-key")
        .output()
        .await
        .unwrap();
    assert!(result.status.success(), "{}", String::from_utf8_lossy(&result.stderr));
    let requests = server.requests();
    assert_eq!(requests[0]["_key"], "Bearer bedrock-demo");
    assert_eq!(requests[0]["_path"], "/aws/model/us.anthropic.claude-opus-5-5/converse-stream");
    assert_eq!(requests[0]["additionalModelRequestFields"]["thinking"]["type"], "adaptive");
    assert_eq!(requests[0]["system"][1]["cachePoint"]["type"], "default");
    assert!(requests[0]["toolConfig"]["tools"][0]["toolSpec"]["inputSchema"]["json"].is_object());
    assert_eq!(
        requests[1]["messages"][1]["content"][0]["reasoningContent"]["reasoningText"]["signature"],
        "sig"
    );
    assert_eq!(requests[1]["messages"][2]["content"][0]["toolResult"]["toolUseId"], "call_1");
    assert_eq!(
        requests[2]["_path"],
        "/aws/model/anthropic.claude-3-5-sonnet-20241022-v2%3A0/converse-stream"
    );
    let auth = requests[2]["_key"].as_str().unwrap();
    assert!(auth.contains("Credential=demo-access-id/") && auth.contains("/us-west-2/bedrock/"));
    assert_eq!(requests[2]["_headers"]["x-amz-security-token"], "demo-iam-session");
    assert!(!requests[2].to_string().contains("demo-private-secret"));
    let auth = requests[3]["_key"].as_str().unwrap();
    assert!(auth.contains("Credential=profile-id/") && auth.contains("/us-east-2/bedrock/"));
}

#[tokio::test]
async fn pi_cloud_platforms_keep_scoped_settings_and_auth_headers_separate() {
    let place = Place::new();
    let server = Server::start(100_000, vec![
        responses_text("azure"),
        Reply::Say("workers", vec![]),
        Reply::Say("gateway", vec![]),
        Reply::Raw(vec![
            json!({"candidates":[{"content":{"parts":[{"text":"vertex"}]},"finishReason":"STOP"}]}),
        ]),
    ])
    .await;
    let origin = format!("http://127.0.0.1:{}", server.port);
    place.models(json!({
        "cloudflare-workers-ai":{"baseUrl":format!("{origin}/accounts/{{CLOUDFLARE_ACCOUNT_ID}}/ai/v1")},
        "cloudflare-ai-gateway":{"baseUrl":format!("{origin}/v1/{{CLOUDFLARE_ACCOUNT_ID}}/{{CLOUDFLARE_GATEWAY_ID}}/compat")},
        "google-vertex":{"baseUrl":origin}
    }));
    let auth = json!({
        "azure":{"type":"api_key","key":"azure-token","env":{"AZURE_OPENAI_BASE_URL":format!("{origin}/openai/v1"),
            "AZURE_OPENAI_DEPLOYMENT_NAME_MAP":"other=no, gpt-6.2-sol=company-gpt","AZURE_OPENAI_API_VERSION":"preview"}},
        "cloudflare-workers-ai":{"type":"api_key","key":"workers-key","env":{"CLOUDFLARE_ACCOUNT_ID":"team-1"}},
        "cloudflare-ai-gateway":{"type":"api_key","key":"gateway-key","env":{"CLOUDFLARE_GATEWAY_ID":"my-gateway"}}
    });
    std::fs::write(place.dir.path().join("home/auth.json"), auth.to_string()).unwrap();
    for provider in ["azure", "cloudflare-workers-ai", "cloudflare-ai-gateway", "google-vertex"] {
        let output = place
            .code(&["-p", "--provider", provider, "go"])
            .env("CLOUDFLARE_ACCOUNT_ID", "team-2")
            .env("GOOGLE_CLOUD_API_KEY", "vertex-token")
            .output()
            .await
            .unwrap();
        assert!(output.status.success(), "{provider} {}", String::from_utf8_lossy(&output.stderr));
    }
    let req = server.requests();
    assert_eq!(req[0]["_path"], "/openai/v1/responses?api-version=preview");
    assert_eq!(req[0]["model"], "company-gpt");
    assert_eq!(req[0]["_headers"]["api-key"], "azure-token");
    assert!(req[0]["_headers"].get("authorization").is_none());
    assert_eq!(req[1]["_path"], "/accounts/team-1/ai/v1/chat/completions");
    assert_eq!(req[1]["_headers"]["authorization"], "Bearer workers-key");
    assert_eq!(req[2]["_path"], "/v1/team-2/my-gateway/compat/chat/completions");
    assert_eq!(req[2]["_headers"]["cf-aig-authorization"], "Bearer gateway-key");
    assert!(req[2]["_headers"].get("authorization").is_none());
    assert_eq!(
        req[3]["_path"],
        "/v1/publishers/google/models/gemini-4-argon:streamGenerateContent?alt=sse"
    );
    assert_eq!(req[3]["_headers"]["x-goog-api-key"], "vertex-token");
    assert!(req[3]["_headers"].get("authorization").is_none());
}

async fn exists(path: &Path) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("created in time");
}

/// Send `command` and wait for the response with the same id.
async fn reply_to(rpc: &mut Rpc, mut command: Value) -> Value {
    let id = json!(format!("reply-{}", command["type"]));
    command["id"] = id.clone();
    rpc.send(command).await;
    loop {
        let response = rpc.until("response").await;
        if response["id"] == id {
            return response;
        }
    }
}

/// The next task must be one ordinary request without anything queued for an earlier one.
async fn next_task_is_clean(rpc: &mut Rpc, server: &Server) {
    let state = reply_to(rpc, json!({"type":"get_state"})).await["data"].clone();
    assert_eq!((&state["steering"], &state["following"]), (&json!([]), &json!([])));
    let before = server.requests().len();
    rpc.send(json!({"type":"prompt","message":"B_TASK"})).await;
    let done = rpc.until("prompt_finished").await;
    assert_eq!((&done["status"], &done["requests"]), (&json!("completed"), &json!(1)));
    assert!(done.get("undelivered").is_none());
    let requests = server.requests();
    assert_eq!(requests.len(), before + 1);
    assert!(!requests[before]["messages"].to_string().contains("QUEUED"));
    let messages = reply_to(rpc, json!({"type":"get_messages"})).await.to_string();
    assert!(messages.contains("B_TASK") && !messages.contains("QUEUED"));
}

#[tokio::test]
async fn cancelled_queues_go_back_to_the_host_and_never_reach_another_task() {
    for path in ["new_session", "open_session", "fork", "rewind", "same_session"] {
        let place = Place::new();
        let write = vec![("write", json!({"path":"a.txt","content":"changed"}))];
        let server = Server::start(
            100_000,
            vec![Reply::Say("other", vec![]), Reply::Say("", write), Reply::Say("done", vec![])],
        )
        .await;
        let mut rpc = rpc(&place, &server);
        rpc.until("ready").await;
        rpc.send(json!({"type":"prompt","message":"OTHER"})).await;
        rpc.until("prompt_finished").await;
        let state = reply_to(&mut rpc, json!({"type":"get_state"})).await;
        let other = state["data"]["session"].clone();
        reply_to(&mut rpc, json!({"type":"new_session"})).await;

        rpc.send(json!({"type":"prompt","message":"A_TASK"})).await;
        rpc.until("approval").await;
        reply_to(&mut rpc, json!({"type":"steer","message":"QUEUED one"})).await;
        reply_to(&mut rpc, json!({"type":"follow_up","message":"QUEUED three"})).await;
        reply_to(&mut rpc, json!({"type":"steer","message":"QUEUED two"})).await;
        rpc.send(json!({"type":"abort"})).await;
        let done = rpc.until("prompt_finished").await;
        assert_eq!(done["status"], "cancelled");
        assert_eq!(
            done["undelivered"],
            json!({"steering":["QUEUED one","QUEUED two"],"follow_up":["QUEUED three"]}),
        );
        assert!(!place.work().join("a.txt").exists());

        let switched = match path {
            "same_session" => json!({"ok":true}),
            "open_session" => {
                reply_to(&mut rpc, json!({"type":"open_session","session":other})).await
            },
            "rewind" => {
                let tree = reply_to(&mut rpc, json!({"type":"get_tree"})).await;
                reply_to(&mut rpc, json!({"type":"rewind","entry":tree["data"][0]["entry"]})).await
            },
            path => reply_to(&mut rpc, json!({"type":path})).await,
        };
        assert_eq!(switched["ok"], true, "{path}: {switched}");
        next_task_is_clean(&mut rpc, &server).await;
    }
}

#[tokio::test]
async fn messages_queued_during_the_required_check_are_returned() {
    let place = Place::new();
    let server = Server::start(100_000, vec![Reply::Say("done", vec![])]).await;
    let check = ["--check", "test -e started || { touch started; sleep 1; }"];
    let mut rpc = start_rpc(&mut place.command(&server, &check));
    rpc.until("ready").await;
    rpc.send(json!({"type":"prompt","message":"A_TASK"})).await;
    exists(&place.work().join("started")).await;
    rpc.send(json!({"type":"steer","message":"QUEUED"})).await;
    let done = rpc.until("prompt_finished").await;
    assert_eq!((&done["status"], &done["verification"]), (&json!("completed"), &json!("passed")));
    assert_eq!(done["undelivered"], json!({"steering":["QUEUED"],"follow_up":[]}));
    reply_to(&mut rpc, json!({"type":"new_session"})).await;
    next_task_is_clean(&mut rpc, &server).await;
}

#[tokio::test]
async fn steering_during_a_finish_hook_continues_the_same_task() {
    let place = Place::new();
    place.settings(&json!({"hooks":{"before_finish":[{"command":["/bin/sh","-c",
        "test -e started || { touch started; sleep 1; }"]}]}}));
    let server = Server::start(
        100_000,
        vec![
            Reply::Say("early", vec![]),
            Reply::Say("steered", vec![]),
            Reply::Say("last", vec![]),
        ],
    )
    .await;
    let mut rpc = rpc(&place, &server);
    rpc.until("ready").await;
    rpc.send(json!({"type":"prompt","message":"A_TASK"})).await;
    exists(&place.work().join("started")).await;
    rpc.send(json!({"type":"follow_up","message":"QUEUED later"})).await;
    rpc.send(json!({"type":"steer","message":"QUEUED now"})).await;
    let done = rpc.until("prompt_finished").await;
    assert_eq!((&done["status"], &done["requests"]), (&json!("completed"), &json!(3)));
    assert!(done.get("undelivered").is_none());
    let requests = server.requests();
    let last = |n: usize| requests[n]["messages"].as_array().unwrap().last().unwrap().clone();
    assert_eq!(last(1)["content"], "QUEUED now");
    assert_eq!(last(2)["content"], "QUEUED later");
    assert_eq!(requests[2]["messages"].to_string().matches("QUEUED").count(), 2);
    reply_to(&mut rpc, json!({"type":"new_session"})).await;
    next_task_is_clean(&mut rpc, &server).await;
}

#[tokio::test]
async fn direct_commands_and_compaction_return_their_queues() {
    let place = Place::new();
    let server = Server::start(
        100_000,
        vec![Reply::Say("one", vec![]), Reply::Say("two", vec![]), Reply::Hang],
    )
    .await;
    let mut rpc = rpc(&place, &server);
    rpc.until("ready").await;
    rpc.send(json!({"type":"bash","command":"touch started; sleep 1"})).await;
    exists(&place.work().join("started")).await;
    assert_eq!(
        reply_to(&mut rpc, json!({"type":"follow_up","message":"QUEUED shell"})).await["ok"],
        true
    );
    let response = rpc.until("response").await;
    assert_eq!((&response["ok"], &response["data"]), (&json!(true), &Value::Null));
    assert_eq!(response["undelivered"], json!({"steering":[],"follow_up":["QUEUED shell"]}));

    let long = "word ".repeat(3000);
    for _ in 0..2 {
        rpc.send(json!({"type":"prompt","message":long})).await;
        assert!(rpc.until("prompt_finished").await.get("undelivered").is_none());
    }
    rpc.send(json!({"type":"compact","id":"compact"})).await;
    rpc.until("compaction_started").await;
    tokio::time::timeout(Duration::from_secs(10), async {
        while server.requests().len() < 3 {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("summary requested in time");
    reply_to(&mut rpc, json!({"type":"steer","message":"QUEUED compact"})).await;
    reply_to(&mut rpc, json!({"type":"abort"})).await;
    let response = rpc.until("response").await;
    assert_eq!((&response["id"], &response["ok"]), (&json!("compact"), &json!(false)));
    assert_eq!(response["undelivered"], json!({"steering":["QUEUED compact"],"follow_up":[]}));
    next_task_is_clean(&mut rpc, &server).await;
}

#[tokio::test]
async fn limits_failures_and_eof_return_what_was_not_delivered() {
    // Neither queue may enter the transcript when no request is left to carry it.
    let shell = || Reply::Say("", vec![("bash", json!({"command":"true"}))]);
    for (turns, steer, status) in
        [("1", true, "limit"), ("2", false, "limit"), ("9", false, "failed")]
    {
        let place = Place::new();
        let second = if status == "failed" {
            Reply::Status(400, r#"{"error":{"message":"bad request"}}"#)
        } else {
            Reply::Say("answer", vec![])
        };
        let server = Server::start(100_000, vec![shell(), second]).await;
        let mut rpc = start_rpc(&mut place.command(&server, &["--max-turns", turns]));
        rpc.until("ready").await;
        rpc.send(json!({"type":"prompt","message":"A_TASK"})).await;
        let call = rpc.until("approval").await["id"].clone();
        let steering = if steer { vec!["QUEUED steer"] } else { vec![] };
        for message in &steering {
            reply_to(&mut rpc, json!({"type":"steer","message":message})).await;
        }
        reply_to(&mut rpc, json!({"type":"follow_up","message":"QUEUED follow"})).await;
        rpc.send(json!({"type":"approve","call":call})).await;
        let done = rpc.until("prompt_finished").await;
        assert_eq!(done["status"], status);
        assert_eq!(done["undelivered"], json!({"steering":steering,"follow_up":["QUEUED follow"]}),);
        let messages = reply_to(&mut rpc, json!({"type":"get_messages"})).await;
        assert!(!messages.to_string().contains("QUEUED"));
    }

    let place = Place::new();
    let server = Server::start(100_000, vec![shell()]).await;
    let mut rpc = rpc(&place, &server);
    rpc.until("ready").await;
    rpc.send(json!({"type":"prompt","message":"A_TASK"})).await;
    rpc.until("approval").await;
    reply_to(&mut rpc, json!({"type":"steer","message":"QUEUED"})).await;
    drop(rpc.child.stdin.take());
    let done = rpc.until("prompt_finished").await;
    assert_eq!(done["status"], "cancelled");
    assert_eq!(done["undelivered"]["steering"], json!(["QUEUED"]));
}

fn finish(text: &str, reason: &str) -> Reply {
    let delta = if text.is_empty() { json!({}) } else { json!({"content":text}) };
    Reply::Raw(vec![
        json!({"choices":[{"index":0,"delta":delta}]}),
        json!({"choices":[{"index":0,"delta":{},"finish_reason":reason}],
            "usage":{"prompt_tokens":101,"completion_tokens":8}}),
    ])
}

fn summary_requests(server: &Server) -> usize {
    server.requests().iter().filter(|request| request["tools"].is_null()).count()
}

#[tokio::test]
async fn incomplete_summaries_never_replace_the_conversation() {
    let long = "word ".repeat(3000);
    let call = || {
        Reply::Raw(vec![
            json!({"choices":[{"delta":{"content":"CUT","tool_calls":[{"index":0,"id":"x",
                "function":{"name":"ls","arguments":"{}"}}]}}]}),
            json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
        ])
    };
    for bad in
        [finish("CUT", "length"), finish("CUT", "content_filter"), finish("", "stop"), call()]
    {
        let place = Place::new();
        let script = vec![
            Reply::Say("one", vec![]),
            Reply::Say("two", vec![]),
            bad,
            Reply::Say("three", vec![]),
            Reply::Say("GOOD", vec![]),
            Reply::Say("four", vec![]),
        ];
        let server = Server::start(100_000, script).await;
        let mut app = rpc(&place, &server);
        app.until("ready").await;
        for message in [format!("KEEP_RULE {long}"), long.clone()] {
            app.send(json!({"type":"prompt","message":message})).await;
            app.until("prompt_finished").await;
        }
        let refused = reply_to(&mut app, json!({"type":"compact"})).await;
        assert_eq!(refused["ok"], false, "{refused}");
        assert!(refused["error"].as_str().unwrap().contains("Nothing was changed"));
        reply_to(&mut app, json!({"type":"quit"})).await;
        app.child.wait().await.unwrap();
        // The same history is used after a restart, and a later summary still works.
        let mut app = start_rpc(&mut place.command(&server, &["-c"]));
        app.until("ready").await;
        app.send(json!({"type":"prompt","message":"next"})).await;
        app.until("prompt_finished").await;
        let sent = server.requests()[3]["messages"].to_string();
        assert!(sent.contains("KEEP_RULE") && !sent.contains("CUT"));
        app.send(json!({"type":"prompt","message":"unused"})).await;
        app.until("prompt_finished").await;
    }
}

#[tokio::test]
async fn a_rejected_automatic_summary_is_tried_once_per_task() {
    let place = Place::new();
    place.settings(&json!({"compaction":{"keep_recent_tokens":40}}));
    // The reported usage keeps every request above the threshold.
    let full = |text: &str, calls: &[(&str, Value)]| {
        let mut events = chunks(text, calls, 1);
        events.last_mut().unwrap()["usage"]["prompt_tokens"] = 8000.into();
        Reply::Raw(events)
    };
    let ls = || full("", &[("ls", json!({}))]);
    let server = Server::start(
        10_000,
        vec![
            full("one", &[]),
            finish("CUT", "length"),
            ls(),
            ls(),
            full("two", &[]),
            Reply::Say("GOOD", vec![]),
            Reply::Say("three", vec![]),
        ],
    )
    .await;
    let mut app = rpc(&place, &server);
    app.until("ready").await;
    app.send(json!({"type":"prompt","message":format!("KEEP_RULE {}", "a ".repeat(300))})).await;
    app.until("prompt_finished").await;
    app.send(json!({"type":"prompt","message":"go"})).await;
    assert_eq!(app.until("prompt_finished").await["status"], "completed");
    assert_eq!((summary_requests(&server), server.requests().len()), (1, 5));
    assert!(server.requests()[4]["messages"].to_string().contains("KEEP_RULE"));
    // The next task may try again.
    app.send(json!({"type":"prompt","message":"more"})).await;
    app.until("prompt_finished").await;
    assert_eq!(summary_requests(&server), 2);
    assert!(server.requests()[6]["messages"].to_string().contains("GOOD"));

    // After an overflow there is no usable context, so the task fails without looping.
    let place = Place::new();
    place.settings(&json!({"compaction":{"keep_recent_tokens":40}}));
    let server = Server::start(
        100_000,
        vec![
            Reply::Say("one", vec![]),
            Reply::Status(413, r#"{"error":{"message":"prompt is too long"}}"#),
            finish("CUT", "length"),
        ],
    )
    .await;
    let mut app = rpc(&place, &server);
    app.until("ready").await;
    app.send(json!({"type":"prompt","message":"word ".repeat(300)})).await;
    app.until("prompt_finished").await;
    app.send(json!({"type":"prompt","message":"go"})).await;
    let done = app.until("prompt_finished").await;
    assert_eq!((&done["status"], server.requests().len()), (&json!("failed"), 3));
    assert!(done["error"].as_str().unwrap().contains("output limit"));
}

#[tokio::test]
async fn announced_but_missing_calls_are_retried_and_never_pass_a_check() {
    for text in ["", "I will edit the file."] {
        let place = Place::new();
        place.settings(&json!({"retry":{"max":1,"base_ms":1}}));
        let bad = || finish(text, "tool_calls");
        let server =
            Server::start(100_000, vec![bad(), bad(), bad(), Reply::Say("ok", vec![])]).await;
        let mut app = start_rpc(&mut place.command(&server, &["--check", "true"]));
        app.until("ready").await;
        app.send(json!({"type":"prompt","message":"go"})).await;
        let done = app.until("prompt_finished").await;
        assert_eq!((&done["status"], &done["verification"]), (&json!("failed"), &json!("skipped")));
        assert_eq!(server.requests().len(), 2);
        // One such reply is recovered from.
        app.send(json!({"type":"prompt","message":"again"})).await;
        let done = app.until("prompt_finished").await;
        assert_eq!(
            (&done["status"], &done["verification"]),
            (&json!("completed"), &json!("passed"))
        );
        assert_eq!(server.requests().len(), 4);
    }
}

#[tokio::test]
async fn summaries_are_priced_and_unknown_prices_are_marked() {
    let place = Place::new();
    let long = "word ".repeat(3000);
    let script = vec![
        finish("one", "stop"),
        finish("two", "stop"),
        finish("GOOD", "stop"),
        finish("three", "stop"),
        Reply::Hang,
    ];
    let server = Server::start(100_000, script).await;
    place.models(json!({"lab":{"baseUrl":format!("http://127.0.0.1:{}/v1", server.port),
        "apiKey":"k","api":"openai-completions","models":[{"id":"priced","contextWindow":100_000,
        "maxTokens":4000,"cost":{"input":1,"output":4,"cacheRead":0,"cacheWrite":0}}]}}));
    let near = |value: &Value, replies: f64| {
        let cost = value.as_f64().unwrap();
        assert!((cost - replies * 0.000_133).abs() < 1e-9, "{cost}");
    };
    let mut app = start_rpc(&mut place.using("lab/priced", &server, &[]));
    app.until("ready").await;
    for _ in 0..2 {
        app.send(json!({"type":"prompt","message":long})).await;
        near(&app.until("prompt_finished").await["cost"], 1.0);
    }
    app.send(json!({"type":"compact","id":"c"})).await;
    near(&app.until("compaction_finished").await["cost"], 1.0);
    let state = reply_to(&mut app, json!({"type":"get_state"})).await["data"].clone();
    assert_eq!((&state["usage"]["input"], &state["usage"]["output"]), (&json!(303), &json!(24)));
    near(&state["cost"], 3.0);
    assert!(state.get("cost_incomplete").is_none());
    reply_to(&mut app, json!({"type":"quit"})).await;
    app.child.wait().await.unwrap();

    let mut app = start_rpc(&mut place.using("lab/priced", &server, &["-c"]));
    near(&app.until("ready").await["state"]["cost"], 3.0);
    app.send(json!({"type":"prompt","message":"go"})).await;
    near(&app.until("prompt_finished").await["cost"], 1.0);
    // The provider never reported what an interrupted reply used.
    app.send(json!({"type":"prompt","message":"stop"})).await;
    app.until("text").await;
    app.send(json!({"type":"abort"})).await;
    app.until("prompt_finished").await;
    let state = reply_to(&mut app, json!({"type":"get_state"})).await["data"].clone();
    near(&state["cost"], 4.0);
    assert_eq!(state["cost_incomplete"], true);
}

#[tokio::test]
async fn piped_input_over_the_limit_is_refused_before_anything_is_sent() {
    const LIMIT: usize = 16 * 1024 * 1024;
    let place = Place::new();
    let server = Server::start(100_000, vec![]).await;
    let run = async |args: &[&str], input: Vec<u8>| {
        let mut child = place.command(&server, args).stdin(Stdio::piped()).spawn().unwrap();
        let mut stdin = child.stdin.take().unwrap();
        tokio::spawn(async move {
            let _ = stdin.write_all(&input).await;
        });
        tokio::time::timeout(Duration::from_secs(40), child.wait_with_output())
            .await
            .unwrap()
            .unwrap()
    };
    let mut split = vec![b'a'; LIMIT - 1];
    split.extend("序".as_bytes());
    for (args, input) in [
        (vec!["-p", "review", "--name", "x"], vec![b'a'; LIMIT + 1]),
        (vec!["--mode", "json"], vec![b'a'; LIMIT + 64]),
        (vec!["-p"], split),
    ] {
        let output = run(&args, input).await;
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
        assert!(String::from_utf8_lossy(&output.stderr).contains("16 MiB"));
    }
    assert!(server.requests().is_empty());
    let sessions = place.dir.path().join("home/code-sessions");
    let saved = std::fs::read_dir(sessions).into_iter().flatten().flatten();
    assert_eq!(saved.flat_map(|d| std::fs::read_dir(d.path()).unwrap()).count(), 0);

    let mut full = vec![b'a'; LIMIT - 3];
    full.extend("序".as_bytes());
    assert!(run(&["--no-session", "-p", "review"], full).await.status.success());
    let sent = server.requests()[0]["messages"].as_array().unwrap().last().unwrap()["content"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(sent.len() == LIMIT + "\n\nreview".len() && sent.ends_with("a序\n\nreview"));
    assert!(run(&["--no-session", "-p", "review"], vec![]).await.status.success());
    assert_eq!(run(&["-p"], b"\xff".to_vec()).await.status.code(), Some(1));
    assert_eq!(server.requests().len(), 2);
}
