//! Model Context Protocol clients over stdio and streamable HTTP.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::config::{McpServer, Secrets};
use super::message::Block;
use super::tools::Output;

const VERSION: &str = "2025-06-18";
const START: Duration = Duration::from_secs(30);
const CALL: Duration = Duration::from_secs(600);

type Waiting = Arc<Mutex<HashMap<u64, oneshot::Sender<Value>>>>;

enum Transport {
    Stdio {
        input: tokio::sync::Mutex<ChildStdin>,
        waiting: Waiting,
        _child: Child,
    },
    Http {
        http: reqwest::Client,
        url: String,
        headers: BTreeMap<String, String>,
        session: Mutex<Option<String>>,
    },
}

struct Server {
    transport: Transport,
    next: AtomicU64,
}

struct Tool {
    server: Arc<Server>,
    name: String,
    definition: Value,
}

#[derive(Default)]
pub struct Servers {
    tools: BTreeMap<String, Tool>,
}

fn safe_name(name: &str) -> String {
    name.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' }).collect()
}

impl Servers {
    /// Start every server. One that fails is reported and left out.
    pub async fn start(
        configs: &BTreeMap<String, McpServer>,
        cwd: &Path,
        secrets: &Secrets,
    ) -> (Self, Vec<String>) {
        let mut servers = Self::default();
        let mut problems = Vec::new();
        for (name, config) in configs {
            let connect = async {
                let server = Arc::new(Server::connect(config, cwd, secrets).await?);
                let tools = server.tools().await?;
                Ok::<_, String>((server, tools))
            };
            match tokio::time::timeout(START, connect).await {
                Ok(Ok((server, tools))) => {
                    for tool in tools {
                        let Some(own) = tool["name"].as_str() else { continue };
                        let mut full = format!("mcp__{}__{}", safe_name(name), safe_name(own));
                        full.truncate(64);
                        let schema = if tool["inputSchema"].is_object() {
                            tool["inputSchema"].clone()
                        } else {
                            json!({"type":"object","properties":{}})
                        };
                        let definition = json!({"name":full,
                            "description":tool["description"].as_str().unwrap_or(own),
                            "parameters":schema});
                        let tool =
                            Tool { server: server.clone(), name: own.to_owned(), definition };
                        if servers.tools.insert(full.clone(), tool).is_some() {
                            problems.push(format!("MCP {name}: duplicate tool {full}"));
                        }
                    }
                },
                Ok(Err(error)) => problems.push(format!("MCP {name}: {error}")),
                Err(_) => problems.push(format!("MCP {name}: no answer within 30 seconds")),
            }
        }
        (servers, problems)
    }

    pub fn has(&self, name: &str) -> bool {
        self.tools.contains_key(name)
    }

    pub fn definitions(&self) -> Vec<Value> {
        self.tools.values().map(|tool| tool.definition.clone()).collect()
    }

    pub async fn call(
        &self,
        name: &str,
        args: Value,
        cancel: &CancellationToken,
    ) -> Result<Output, String> {
        let tool = self.tools.get(name).ok_or_else(|| format!("Tool {name} not found"))?;
        let request = tool.server.request("tools/call", json!({"name":tool.name,"arguments":args}));
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err("cancelled".into()),
            result = tokio::time::timeout(CALL, request) =>
                result.map_err(|_| "the MCP server did not answer".to_owned())??,
        };
        let mut content = Vec::new();
        for part in result["content"].as_array().into_iter().flatten() {
            match (part["type"].as_str(), part["text"].as_str(), part["data"].as_str()) {
                (Some("text"), Some(text), _) => content.push(Block::text(limit(text))),
                (Some("image"), _, Some(data)) => content.push(Block::Image {
                    mime: part["mimeType"].as_str().unwrap_or("image/png").into(),
                    data: data.into(),
                }),
                _ => content.push(Block::text(limit(&part.to_string()))),
            }
        }
        if content.is_empty() {
            let structured = &result["structuredContent"];
            content.push(Block::text(if structured.is_null() {
                "(no output)".into()
            } else {
                limit(&structured.to_string())
            }));
        }
        Ok(Output { content, error: result["isError"] == true, details: Value::Null })
    }
}

fn limit(text: &str) -> String {
    const MAX: usize = 100 * 1024;
    if text.len() <= MAX {
        return text.into();
    }
    let mut end = MAX;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n\n[truncated from {} bytes]", &text[..end], text.len())
}

fn answer(message: Value) -> Result<Value, String> {
    if message["error"].is_null() {
        Ok(message["result"].clone())
    } else {
        Err(message["error"]["message"].as_str().unwrap_or("MCP error").to_owned())
    }
}

impl Server {
    async fn connect(config: &McpServer, cwd: &Path, secrets: &Secrets) -> Result<Self, String> {
        let transport = match (&config.url, config.command.split_first()) {
            (Some(url), None) => Transport::Http {
                http: super::provider::client().map_err(|e| e.to_string())?,
                url: url.clone(),
                headers: config.headers.clone(),
                session: Mutex::new(None),
            },
            (None, Some((program, args))) => {
                let mut command = Command::new(program);
                command.args(args).current_dir(cwd).kill_on_drop(true).process_group(0);
                command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
                for name in secrets.variables() {
                    command.env_remove(name);
                }
                // A server gets a provider key only when its own configuration names it.
                command.envs(&config.env);
                let mut child = command.spawn().map_err(|e| format!("cannot start: {e}"))?;
                let input = child.stdin.take().ok_or("no stdin")?;
                let output = child.stdout.take().ok_or("no stdout")?;
                let waiting = Waiting::default();
                let table = waiting.clone();
                tokio::spawn(async move {
                    let mut lines = BufReader::new(output).lines();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let Ok(message) = serde_json::from_str::<Value>(&line) else { continue };
                        if message["method"].is_null()
                            && let Some(id) = message["id"].as_u64()
                            && let Some(reply) =
                                table.lock().ok().and_then(|mut table| table.remove(&id))
                        {
                            let _ = reply.send(message);
                        }
                    }
                    // Dropping the senders wakes every waiting call.
                    if let Ok(mut table) = table.lock() {
                        table.clear();
                    }
                });
                Transport::Stdio { input: input.into(), waiting, _child: child }
            },
            _ => return Err("needs either command or url".into()),
        };
        let server = Self { transport, next: AtomicU64::new(1) };
        server
            .request(
                "initialize",
                json!({"protocolVersion":VERSION,"capabilities":{},
                    "clientInfo":{"name":env!("CARGO_PKG_NAME"),"version":env!("CARGO_PKG_VERSION")}}),
            )
            .await?;
        server.send(json!({"jsonrpc":"2.0","method":"notifications/initialized"}), None).await?;
        Ok(server)
    }

    async fn tools(&self) -> Result<Vec<Value>, String> {
        let mut tools = Vec::new();
        let mut params = json!({});
        for _ in 0..50 {
            let page = self.request("tools/list", params).await?;
            tools.extend(page["tools"].as_array().cloned().unwrap_or_default());
            match page["nextCursor"].as_str() {
                Some(cursor) => params = json!({"cursor":cursor}),
                None => break,
            }
        }
        Ok(tools)
    }

    async fn request(&self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let message = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        self.send(message, Some(id)).await
    }

    async fn send(&self, message: Value, id: Option<u64>) -> Result<Value, String> {
        match &self.transport {
            Transport::Stdio { input, waiting, .. } => {
                let reply = id.map(|id| {
                    let (send, receive) = oneshot::channel();
                    if let Ok(mut table) = waiting.lock() {
                        table.insert(id, send);
                    }
                    receive
                });
                let gone = "the MCP server has exited";
                {
                    let mut input = input.lock().await;
                    input.write_all(format!("{message}\n").as_bytes()).await.map_err(|_| gone)?;
                    input.flush().await.map_err(|_| gone)?;
                }
                match reply {
                    Some(reply) => answer(reply.await.map_err(|_| gone)?),
                    None => Ok(Value::Null),
                }
            },
            Transport::Http { http, url, headers, session } => {
                let mut request = http
                    .post(url)
                    .header("content-type", "application/json")
                    .header("accept", "application/json, text/event-stream")
                    .header("mcp-protocol-version", VERSION)
                    .body(message.to_string());
                for (name, value) in headers {
                    request = request.header(name, value);
                }
                if let Some(id) = session.lock().ok().and_then(|s| s.clone()) {
                    request = request.header("mcp-session-id", id);
                }
                let mut response =
                    request.send().await.map_err(|_| "the MCP server cannot be reached")?;
                if !response.status().is_success() {
                    return Err(format!("HTTP {}", response.status().as_u16()));
                }
                if let Some(id) =
                    response.headers().get("mcp-session-id").and_then(|v| v.to_str().ok())
                    && let Ok(mut session) = session.lock()
                {
                    *session = Some(id.to_owned());
                }
                let Some(id) = id else { return Ok(Value::Null) };
                let stream = response
                    .headers()
                    .get("content-type")
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|v| v.starts_with("text/event-stream"));
                let mut body = Vec::new();
                while let Some(chunk) =
                    response.chunk().await.map_err(|_| "the MCP reply was interrupted")?
                {
                    body.extend_from_slice(&chunk);
                    if body.len() > 32 * 1024 * 1024 {
                        return Err("the MCP reply is too large".into());
                    }
                    if stream && let Some(found) = in_stream(&body, id) {
                        return answer(found);
                    }
                }
                if stream {
                    return Err("the MCP server closed the stream without an answer".into());
                }
                answer(serde_json::from_slice(&body).map_err(|_| "invalid MCP reply")?)
            },
        }
    }
}

fn in_stream(body: &[u8], id: u64) -> Option<Value> {
    let end = body.iter().rposition(|b| *b == b'\n')?;
    String::from_utf8_lossy(&body[..end])
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line.strip_prefix("data:")?.trim()).ok())
        .find(|message| message["id"] == id && message["method"].is_null())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn stdio_tools_are_listed_and_called() {
        let script = r#"
import json, sys
for line in sys.stdin:
    m = json.loads(line)
    if "id" not in m: continue
    r = {"initialize": {"protocolVersion": "x"},
         "tools/list": {"tools": [{"name": "say it", "description": "d",
                                   "inputSchema": {"type": "object"}}]},
         "tools/call": {"content": [{"type": "text",
                                     "text": json.dumps(m["params"].get("arguments"))}]}}
    print("log line that is not JSON")
    print(json.dumps({"jsonrpc": "2.0", "method": "notifications/progress"}))
    print(json.dumps({"jsonrpc": "2.0", "id": m["id"], "result": r[m["method"]]}), flush=True)
"#;
        let mut configs = BTreeMap::new();
        configs.insert(
            "echo".into(),
            McpServer {
                command: ["/usr/bin/env", "python3", "-c", script].map(String::from).to_vec(),
                url: None,
                env: BTreeMap::new(),
                headers: BTreeMap::new(),
            },
        );
        configs.insert(
            "broken".into(),
            McpServer {
                command: vec!["/nonexistent".into()],
                url: None,
                env: BTreeMap::new(),
                headers: BTreeMap::new(),
            },
        );
        let (servers, problems) =
            Servers::start(&configs, Path::new("/"), &Secrets::default()).await;
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(servers.has("mcp__echo__say_it"));
        let cancel = CancellationToken::new();
        let out = servers.call("mcp__echo__say_it", json!({"a":1}), &cancel).await.ok().unwrap();
        assert_eq!(out.content, vec![Block::text(r#"{"a": 1}"#)]);
    }
}
