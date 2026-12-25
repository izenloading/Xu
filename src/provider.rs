//! Translate the coding transcript to the selected provider's streaming API.

mod anthropic;
use anthropic::{anthropic_beta, anthropic_body, anthropic_event, claude_id, claude_tool};
mod responses;
use responses::{effort, responses_body, responses_event};
mod chat;
mod compat;
use chat::{completions_body, completions_event};
mod bedrock;
mod google;
mod interactions;
mod pi;

use std::collections::BTreeMap;
use std::time::Duration;

use reqwest::{Client, RequestBuilder, redirect, retry};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::config::{Api, Auth, Model, Registry, Thinking, ThinkingStyle};
use super::message::{Assistant, Block, Fault, Message, Outcome, StopReason, Usage, text_of};

const MAX_REPLY: usize = 64 * 1024 * 1024;
const NO_IMAGES: &str = "[image omitted: this model does not accept images]";

fn consecutive_results(left: &Message, right: &Message) -> bool {
    matches!(left, Message::ToolResult { .. }) && matches!(right, Message::ToolResult { .. })
}

/// pi-ai's shortHash for wire identifiers. Iterate UTF-16 units just as the
/// JavaScript client does, including for ids with non-ASCII characters.
fn short_id(text: &str) -> String {
    fn base36(mut number: u32) -> String {
        let mut digits = Vec::new();
        loop {
            digits.push(char::from_digit(number % 36, 36).unwrap());
            number /= 36;
            if number == 0 {
                return digits.into_iter().rev().collect();
            }
        }
    }
    let mut a = 0xdead_beef_u32;
    let mut b = 0x41c6_ce57_u32;
    for unit in text.encode_utf16().map(u32::from) {
        a = (a ^ unit).wrapping_mul(2_654_435_761);
        b = (b ^ unit).wrapping_mul(1_597_334_677);
    }
    let mix = |x: u32, y: u32| {
        (x ^ (x >> 16)).wrapping_mul(2_246_822_507) ^ (y ^ (y >> 13)).wrapping_mul(3_266_489_909)
    };
    a = mix(a, b);
    b = mix(b, a);
    base36(b) + &base36(a)
}

#[derive(Clone, Copy)]
pub struct Request<'a> {
    pub session: &'a str,
    pub system: &'a str,
    pub messages: &'a [Message],
    pub tools: &'a [Value],
    pub thinking: Thinking,
    pub max_output: u64,
    /// See [`Assistant::prefix`].
    pub prefix: &'a str,
    /// Leave out the model's own earlier reasoning.
    pub forget_thinking: bool,
}

#[derive(Clone, Debug)]
pub enum Delta {
    Text(String),
    Thinking(String),
    /// A call has started. Its arguments are still arriving.
    Call {
        name: String,
        bytes: usize,
    },
}

pub fn client() -> Outcome<Client> {
    Client::builder()
        .retry(retry::never())
        .redirect(redirect::Policy::none())
        .connect_timeout(Duration::from_secs(15))
        // A server that stops sending is retried. Local models may think for minutes before
        // their first token, so the wait is long.
        .read_timeout(Duration::from_secs(600))
        .build()
        .map_err(|_| Fault::failed("failed to initialize the HTTP client"))
}

pub fn authorize(mut request: RequestBuilder, model: &Model) -> RequestBuilder {
    if let Some(key) = &model.key {
        let (name, value) = match model.auth {
            Auth::Bearer => ("authorization", format!("Bearer {key}")),
            Auth::XApiKey => ("x-api-key", key.clone()),
            Auth::ApiKey => ("api-key", key.clone()),
            Auth::Google => ("x-goog-api-key", key.clone()),
            Auth::CloudflareGateway => ("cf-aig-authorization", format!("Bearer {key}")),
        };
        if !model.headers.contains_key(name) {
            request = request.header(name, value);
        }
    }
    if model.api == Api::AnthropicMessages && !model.headers.contains_key("anthropic-version") {
        request = request.header("anthropic-version", "2023-06-01");
    }
    for (name, value) in &model.headers {
        request = request.header(name, value);
    }
    request
}

fn request_headers(model: &mut Model, request: &Request<'_>) {
    let router = compat::detect(model) == "openrouter";
    let format = model
        .compat
        .get("sessionAffinityFormat")
        .and_then(Value::as_str)
        .unwrap_or(if router { "openrouter" } else { "openai" });
    let send_affinity = model.supports("sendSessionAffinityHeaders", router);
    let beta = if model.api == Api::AnthropicMessages {
        anthropic_beta(model, request)
    } else {
        String::new()
    };
    let mut set = |name: &str, value: &str| {
        model.headers.entry(name.into()).or_insert_with(|| value.into());
    };
    set("content-type", "application/json");
    set(
        "accept",
        if model.api == Api::BedrockConverseStream {
            "application/vnd.amazon.eventstream"
        } else {
            "text/event-stream"
        },
    );
    if model.api == Api::OpenaiCodexResponses {
        set("originator", env!("CARGO_PKG_NAME"));
        set("openai-beta", "responses=experimental");
    }
    if !beta.is_empty() {
        set("anthropic-beta", &beta);
    }
    if model.api == Api::AnthropicMessages && model.oauth {
        set("x-app", "cli");
    }
    if model.api == Api::MistralConversations {
        set("x-affinity", request.session);
    }
    if matches!(model.api, Api::OpenaiResponses | Api::OpenaiCodexResponses) {
        match format {
            "openrouter" => set("x-session-id", request.session),
            "openai-nosession" => set("x-client-request-id", request.session),
            _ => {
                set("session-id", request.session);
                set("x-client-request-id", request.session);
            },
        }
    } else if send_affinity {
        if format == "openrouter" {
            set("x-session-id", request.session);
        } else {
            if model.api == Api::OpenaiCompletions {
                if format == "openai" {
                    set("session_id", request.session);
                }
                set("x-client-request-id", request.session);
            }
            set("x-session-affinity", request.session);
        }
    }
    match model.provider.as_str() {
        "github-copilot" => {
            set(
                "x-initiator",
                if matches!(request.messages.last(), Some(Message::User { .. })) {
                    "user"
                } else {
                    "agent"
                },
            );
            set("openai-intent", "conversation-edits");
            if request
                .messages
                .iter()
                .flat_map(Message::content)
                .any(|b| matches!(b, Block::Image { .. }))
            {
                set("copilot-vision-request", "true");
            }
        },
        "opencode" | "opencode-go" => set("x-opencode-session", request.session),
        _ => (),
    }
}

fn overflow(text: &str) -> bool {
    let text = text.to_lowercase();
    [
        "prompt is too long",
        "prompt too long",
        "prompt exceeds max length",
        "context_length_exceeded",
        "context length",
        "context window",
        "maximum context",
        "exceeds the maximum number of tokens",
        "input token count",
        "reduce the length of the messages",
        "too many tokens in the prompt",
        "input is too long",
        "available context size",
    ]
    .iter()
    .any(|pattern| text.contains(pattern))
}

fn error_text(body: &str) -> String {
    let value: Value = serde_json::from_str(body).unwrap_or_default();
    let message =
        [&value["error"]["message"], &value["message"], &value["error"], &value["detail"]]
            .into_iter()
            .find_map(Value::as_str)
            .unwrap_or(body)
            .trim();
    message.chars().take(1000).collect()
}

fn retry_after(
    headers: &reqwest::header::HeaderMap,
    now: std::time::SystemTime,
) -> Option<Duration> {
    let header = |name: &str| headers.get(name)?.to_str().ok();
    let seconds = |text: &str, divisor: f64| {
        Duration::try_from_secs_f64(text.trim().parse::<f64>().ok()? / divisor).ok()
    };
    if let Some(delay) = header("retry-after-ms").and_then(|v| seconds(v, 1000.0)) {
        return Some(delay);
    }
    let value = header("retry-after")?;
    seconds(value, 1.0).or_else(|| {
        Some(httpdate::parse_http_date(value).ok()?.duration_since(now).unwrap_or_default())
    })
}

fn http_fault(status: u16, body: &str, after: Option<Duration>) -> Fault {
    let message = format!("HTTP {status}: {}", error_text(body));
    if status == 413 || (status == 400 || status == 422 || status == 500) && overflow(body) {
        Fault::Overflow(message)
    } else if matches!(status, 408 | 409 | 425 | 429) || status >= 500 {
        Fault::Transient { message, after }
    } else {
        Fault::Failed(message)
    }
}

/// Server-sent events: the `event` name and the joined `data` lines.
#[derive(Default)]
struct Events {
    buffer: Vec<u8>,
    name: String,
    data: String,
}

impl Events {
    fn feed(
        &mut self,
        bytes: &[u8],
        mut each: impl FnMut(&str, &str) -> Outcome<()>,
    ) -> Outcome<()> {
        self.buffer.extend_from_slice(bytes);
        let mut start = 0;
        while let Some(n) = self.buffer[start..].iter().position(|b| *b == b'\n') {
            let line = String::from_utf8_lossy(&self.buffer[start..start + n]).into_owned();
            start += n + 1;
            self.line(line.trim_end_matches('\r'), &mut each)?;
        }
        self.buffer.drain(..start);
        Ok(())
    }

    fn line(
        &mut self,
        line: &str,
        each: &mut impl FnMut(&str, &str) -> Outcome<()>,
    ) -> Outcome<()> {
        if line.is_empty() {
            if !self.data.is_empty() {
                each(&self.name, &self.data)?;
            }
            self.name.clear();
            self.data.clear();
            return Ok(());
        }
        let (field, value) = line.split_once(':').unwrap_or((line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "event" => self.name = value.into(),
            "data" => {
                if !self.data.is_empty() {
                    self.data.push('\n');
                }
                self.data.push_str(value);
            },
            _ => (),
        }
        Ok(())
    }

    fn finish(&mut self, mut each: impl FnMut(&str, &str) -> Outcome<()>) -> Outcome<()> {
        let rest = String::from_utf8_lossy(&std::mem::take(&mut self.buffer)).into_owned();
        self.line(rest.trim_end_matches('\r'), &mut each)?;
        self.line("", &mut each)
    }
}

/// A reply under construction, in the order the blocks appeared.
#[derive(Default)]
struct Draft {
    blocks: BTreeMap<u64, Part>,
    pending_calls: std::collections::BTreeSet<u64>,
    redacted: BTreeMap<u64, Vec<u8>>,
    signatures: BTreeMap<u64, String>,
    usage: Usage,
    stop: Option<StopReason>,
    /// The server said that the reply is complete.
    done: bool,
}

enum Part {
    Text(String),
    Thinking { text: String, opaque: Option<Value> },
    Call { id: String, name: String, arguments: String },
}

type Sink<'a> = &'a mut (dyn FnMut(Delta) + Send);

impl Draft {
    fn text(&mut self, index: u64, text: &str, sink: Sink<'_>) {
        if text.is_empty() {
            return;
        }
        if let Part::Text(all) =
            self.blocks.entry(index).or_insert_with(|| Part::Text(String::new()))
        {
            all.push_str(text);
            sink(Delta::Text(text.into()));
        }
    }

    fn thinking(&mut self, index: u64, text: &str, sink: Sink<'_>) {
        let part = self
            .blocks
            .entry(index)
            .or_insert_with(|| Part::Thinking { text: String::new(), opaque: None });
        if let Part::Thinking { text: all, .. } = part
            && !text.is_empty()
        {
            all.push_str(text);
            sink(Delta::Thinking(text.into()));
        }
    }

    fn call(&mut self, index: u64, id: &str, name: &str, more: &str, sink: Sink<'_>) {
        let part = self.blocks.entry(index).or_insert_with(|| Part::Call {
            id: String::new(),
            name: String::new(),
            arguments: String::new(),
        });
        if let Part::Call { id: all_id, name: all_name, arguments } = part {
            if all_id.is_empty() {
                all_id.push_str(id);
            }
            if all_name.is_empty() {
                all_name.push_str(name);
            }
            arguments.push_str(more);
            sink(Delta::Call { name: all_name.clone(), bytes: arguments.len() });
        }
    }

    fn finish(self, request: &Request<'_>, model: &Model) -> Outcome<Assistant> {
        if !self.done || !self.pending_calls.is_empty() && self.stop != Some(StopReason::Length) {
            return Err(Fault::Transient {
                message: "the model stream ended early".into(),
                after: None,
            });
        }
        let mut content = Vec::new();
        let mut signatures = BTreeMap::new();
        for (index, part) in self.blocks {
            let signature = self.signatures.get(&index);
            if let Some(s) = signature {
                signatures.insert(content.len(), s.clone());
            }
            match part {
                Part::Text(text) if text.trim().is_empty() && signature.is_none() => (),
                Part::Text(text) => content.push(Block::Text { text }),
                Part::Thinking { text, opaque } => {
                    if !text.is_empty() || opaque.is_some() || signature.is_some() {
                        content.push(Block::Thinking { text, opaque });
                    }
                },
                Part::Call { id, name, arguments } => {
                    let id = if id.is_empty() {
                        format!("call_{}_{index}", crate::state::nonce()?.get(..12).unwrap_or(""))
                    } else {
                        id
                    };
                    let (arguments, invalid) = parse_arguments(&arguments);
                    content.push(Block::ToolCall { id, name, arguments, invalid });
                },
            }
        }
        let calls = content.iter().any(|b| matches!(b, Block::ToolCall { .. }));
        if self.stop == Some(StopReason::Tools) && !calls {
            // Something was lost. Nothing has run yet, so asking again is safe.
            return Err(Fault::Transient {
                message: "the model announced a tool call but sent none".into(),
                after: None,
            });
        }
        let stop = match self.stop {
            // Some servers report `stop` beside complete calls.
            Some(StopReason::End) | None if calls => StopReason::Tools,
            Some(stop) => stop,
            None => StopReason::End,
        };
        Ok(Assistant {
            signatures,
            api: Some(model.api),
            provider_thinking_level: native_effort(model, request.thinking),
            content,
            model: model.name(),
            usage: self.usage,
            stop,
            error: None,
            prefix: request.prefix.into(),
            cost: None,
        })
    }
}

fn parse_arguments(raw: &str) -> (Value, Option<String>) {
    if raw.trim().is_empty() {
        return (json!({}), None);
    }
    match serde_json::from_str::<Value>(raw) {
        Ok(value @ Value::Object(_)) => (value, None),
        // A few servers encode the object twice.
        Ok(Value::String(inner)) => match serde_json::from_str(&inner) {
            Ok(value @ Value::Object(_)) => (value, None),
            _ => (json!({}), Some("arguments must be a JSON object".into())),
        },
        Ok(_) => (json!({}), Some("arguments must be a JSON object".into())),
        Err(error) => (json!({}), Some(format!("arguments are not valid JSON: {error}"))),
    }
}

/// Send one request and stream its reply.
pub async fn stream(
    http: &Client,
    registry: &Registry,
    selected: &Model,
    original: &Request<'_>,
    cancel: &CancellationToken,
    sink: Sink<'_>,
) -> Outcome<Assistant> {
    send_stream(http, registry, selected, original, cancel, sink).await.map_err(|mut error| {
        match &mut error {
            Fault::Failed(message)
            | Fault::Overflow(message)
            | Fault::Transient { message, .. } => {
                *message = registry.secrets.hide(message);
            },
            Fault::Aborted => (),
        }
        error
    })
}

async fn send_stream(
    http: &Client,
    registry: &Registry,
    selected: &Model,
    original: &Request<'_>,
    cancel: &CancellationToken,
    sink: Sink<'_>,
) -> Outcome<Assistant> {
    let mut resolved = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(Fault::Aborted),
        result = registry.for_request(selected) => result?,
    };
    let messages = super::images::prepare(&resolved, original.messages)?;
    let request =
        &Request { messages: &messages, thinking: resolved.clamp(original.thinking), ..*original };
    request_headers(&mut resolved, request);
    let model = &resolved;
    let (path, body) = match model.api {
        Api::AnthropicMessages => ("messages", anthropic_body(model, request)),
        Api::PiMessages => ("messages", pi::body(model, request)),
        Api::GoogleInteractions => {
            ("interactions:createPerUserQuota", interactions::body(model, request)?)
        },
        Api::OpenaiResponses | Api::AzureOpenaiResponses => {
            ("responses", responses_body(model, request))
        },
        Api::OpenaiCodexResponses => ("codex/responses", responses_body(model, request)),
        Api::OpenaiCompletions => ("chat/completions", completions_body(model, request)),
        Api::MistralConversations => (
            if model.base_url.ends_with("/v1") {
                "chat/completions"
            } else {
                "v1/chat/completions"
            },
            completions_body(model, request),
        ),
        Api::GoogleGenerativeAi | Api::GoogleVertex => ("", google::body(model, request)?),
        Api::BedrockConverseStream => ("", bedrock::body(model, request)),
    };
    let mut url =
        reqwest::Url::parse(&model.base_url).map_err(|_| Fault::failed("invalid model URL"))?;
    if model.api == Api::BedrockConverseStream {
        bedrock::endpoint(&mut url, model);
    } else if matches!(model.api, Api::GoogleGenerativeAi | Api::GoogleVertex) {
        google::endpoint(&mut url, model)?;
    } else {
        let base = url.path().trim_end_matches('/');
        let path = if model.api == Api::OpenaiCodexResponses && base.ends_with("/codex") {
            "responses"
        } else {
            path
        };
        if !base.ends_with(&format!("/{path}")) {
            url.set_path(&format!("{base}/{path}"));
        }
    }
    if model.api == Api::AzureOpenaiResponses {
        url.query_pairs_mut()
            .append_pair("api-version", model.api_version.as_deref().unwrap_or("v1"));
    }
    if model.api == Api::AnthropicMessages && !url.query_pairs().any(|(k, _)| k == "beta") {
        url.query_pairs_mut().append_pair("beta", "true");
    }
    let body = body.to_string();
    if let Some(limit) = model.input_limits["maxRequestBytes"].as_u64()
        && body.len() as u64 > limit
    {
        return Err(Fault::Overflow(format!(
            "{} request is {} bytes, limit {limit}",
            model.name(),
            body.len()
        )));
    }
    if let Some(iam) = &resolved.iam {
        iam.sign(&url, &body, &mut resolved.headers, std::time::SystemTime::now())?;
    }
    let model = &resolved;
    let send = authorize(http.post(url), model).body(body).send();
    let transport = |e: reqwest::Error| Fault::Transient {
        message: format!(
            "cannot reach {}{}",
            model.provider,
            if e.is_timeout() { " (timed out)" } else { "" }
        ),
        after: None,
    };
    let mut response = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(Fault::Aborted),
        response = send => response.map_err(transport)?,
    };
    let status = response.status().as_u16();
    if status != 200 {
        let after = retry_after(response.headers(), std::time::SystemTime::now());
        let mut body = Vec::new();
        const MAX_ERROR: usize = 1024 * 1024;
        while body.len() < MAX_ERROR {
            let chunk = tokio::select! {
                _=cancel.cancelled()=>return Err(Fault::Aborted),
                chunk=response.chunk()=>chunk,
            };
            let Ok(Some(chunk)) = chunk else {
                break;
            };
            body.extend_from_slice(&chunk[..chunk.len().min(MAX_ERROR - body.len())]);
        }
        return Err(http_fault(
            status,
            &registry.secrets.hide(&String::from_utf8_lossy(&body)),
            after,
        ));
    }
    let mut draft = Draft::default();
    let mut events = Events::default();
    let mut frames = bedrock::Frames::default();
    let mut total = 0;
    let mut handle = |name: &str, data: &str| -> Outcome<()> {
        if data.trim() == "[DONE]" {
            return Ok(());
        }
        let value: Value = serde_json::from_str(data).map_err(|_| Fault::Transient {
            message: "malformed event in the model stream".into(),
            after: None,
        })?;
        match model.api {
            Api::AnthropicMessages => anthropic_event(&mut draft, name, &value, sink),
            Api::PiMessages => pi::event(&mut draft, &value, sink),
            Api::GoogleInteractions => interactions::event(&mut draft, &value, sink),
            Api::OpenaiResponses | Api::AzureOpenaiResponses | Api::OpenaiCodexResponses => {
                responses_event(&mut draft, &value, sink)
            },
            Api::OpenaiCompletions | Api::MistralConversations => {
                completions_event(&mut draft, &value, sink)
            },
            Api::GoogleGenerativeAi | Api::GoogleVertex => google::event(&mut draft, &value, sink),
            Api::BedrockConverseStream => bedrock::event(&mut draft, name, &value, sink),
        }
    };
    loop {
        let chunk = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(Fault::Aborted),
            chunk = response.chunk() => chunk.map_err(|e| Fault::Transient {
                message: if e.is_timeout() {
                    "the model stopped sending for 10 minutes".into()
                } else {
                    "the model stream was interrupted".into()
                },
                after: None,
            })?,
        };
        let Some(chunk) = chunk else { break };
        total += chunk.len();
        if total > MAX_REPLY {
            return Err(Fault::failed("the model reply is too large"));
        }
        if model.api == Api::BedrockConverseStream {
            frames.feed(&chunk, &mut handle)?;
        } else {
            events.feed(&chunk, &mut handle)?;
        }
    }
    if model.api == Api::BedrockConverseStream {
        frames.finish()?;
    } else {
        events.finish(&mut handle)?;
    }
    if model.api == Api::OpenaiCompletions
        && !model.supports("supportsFinishReason", true)
        && !draft.blocks.is_empty()
    {
        draft.done = true;
    }
    let mut reply = draft.finish(request, model)?;
    if model.api == Api::AnthropicMessages && model.oauth {
        for block in &mut reply.content {
            if let Block::ToolCall { name, .. } = block
                && let Some(original) = request
                    .tools
                    .iter()
                    .filter_map(|t| t["name"].as_str())
                    .find(|n| claude_tool(model, n) == name)
            {
                *name = original.into();
            }
        }
    }
    Ok(reply)
}

/// An error reported inside a stream that started with HTTP 200.
fn stream_fault(error: &Value) -> Fault {
    let kind = error["type"].as_str().or(error["code"].as_str()).unwrap_or_default();
    let text = error["message"].as_str().unwrap_or("the model reported an error");
    let message = format!("{kind} {text}").trim().to_owned();
    if overflow(&message) {
        Fault::Overflow(message)
    } else if ["invalid_request", "authentication", "permission", "not_found", "billing"]
        .iter()
        .any(|k| kind.contains(k))
    {
        Fault::Failed(message)
    } else {
        Fault::Transient { message, after: None }
    }
}

/// Reasoning returns only to the model, prompt and history that produced it.
fn replays(reply: &Assistant, model: &Model, request: &Request<'_>) -> bool {
    !request.forget_thinking
        && reply.model == model.name()
        && reply.prefix == request.prefix
        && reply.api.is_none_or(|api| api == model.api)
}

fn chatgpt_sign_in(model: &Model) -> bool {
    model.provider == "openai"
        && (model.oauth
            || model.base_url == "https://api.openai.com/v1"
                && model.key.as_deref().is_some_and(|k| !k.starts_with("sk-")))
}

fn native_effort(model: &Model, level: Thinking) -> Option<String> {
    if !model.supports("supportsMidConvoEffort", false)
        || model.thinking == ThinkingStyle::None
        || chatgpt_sign_in(model)
    {
        return None;
    }
    match model.api {
        Api::AnthropicMessages if level != Thinking::Off => {
            model.level(level, Some(if level == Thinking::Minimal { "low" } else { level.name() }))
        },
        Api::OpenaiResponses | Api::OpenaiCodexResponses
            if level != Thinking::Off || model.api == Api::OpenaiCodexResponses =>
        {
            model.level(level, Some(effort(level)))
        },
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(api: Api, thinking: ThinkingStyle) -> Model {
        Model {
            provider: "p".into(),
            id: "m".into(),
            api,
            base_url: "https://api.anthropic.com/v1".into(),
            context_window: 100_000,
            max_output: 8000,
            thinking,
            ..Model::default()
        }
    }

    fn history() -> Vec<Message> {
        let call = |id: &str| Block::ToolCall {
            id: id.into(),
            name: "read".into(),
            arguments: json!({"path":"a"}),
            invalid: None,
        };
        let result = |id: &str| Message::ToolResult {
            id: id.into(),
            name: "read".into(),
            content: vec![Block::text("data")],
            error: false,
            details: Value::Null,
        };
        vec![
            Message::user("go"),
            Message::Assistant(Assistant {
                signatures: Default::default(),
                api: None,
                provider_thinking_level: None,
                content: vec![
                    Block::Thinking {
                        text: "hm".into(),
                        opaque: Some(json!({"type":"thinking","thinking":"hm","signature":"s"})),
                    },
                    call("a|1"),
                    call("b"),
                ],
                model: "p/m".into(),
                usage: Usage::default(),
                stop: StopReason::Tools,
                error: None,
                prefix: "x".into(),
                cost: None,
            }),
            result("a|1"),
            result("b"),
            Message::user("also"),
        ]
    }

    fn request<'a>(messages: &'a [Message], prefix: &'a str) -> Request<'a> {
        Request {
            session: "sid",
            system: "sys",
            messages,
            tools: &[],
            thinking: Thinking::Off,
            max_output: 4000,
            prefix,
            forget_thinking: false,
        }
    }

    #[test]
    fn claude_results_share_one_message_and_stale_reasoning_is_left_out() {
        let history = history();
        let model = model(Api::AnthropicMessages, ThinkingStyle::ClaudeAlways);
        let body = anthropic_body(&model, &request(&history, "x"));
        let messages = body["messages"].as_array().unwrap();
        assert_eq!(messages.len(), 4);
        assert_eq!(messages[0]["content"], "go");
        assert_eq!(messages[1]["content"][0]["signature"], "s");
        assert_eq!(messages[1]["content"][1]["id"], "a_1");
        assert_eq!(messages[2]["content"][0]["tool_use_id"], "a_1");
        assert_eq!(messages[2]["content"][0]["content"], "data");
        assert_eq!(messages[2]["content"][0]["is_error"], false);
        assert_eq!(messages[2]["content"][1]["tool_use_id"], "b");
        assert_eq!(messages[3]["content"][0]["text"], "also");
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert_eq!(body["output_config"]["effort"], "low");
        let body = anthropic_body(&model, &request(&history, "changed"));
        assert_eq!(body["messages"][1]["content"][0]["type"], "tool_use");
    }

    #[test]
    fn claude_keeps_error_images_after_all_tool_results() {
        let mut history = history();
        let Message::ToolResult { content, error, .. } = &mut history[2] else { panic!() };
        *error = true;
        content.push(Block::Image { mime: "image/png".into(), data: "YWJj".into() });
        let mut model = model(Api::AnthropicMessages, ThinkingStyle::ClaudeAdaptive);
        model.images = true;
        let req = request(&history[..4], "x");
        let body = anthropic_body(&model, &req);
        let result = &body["messages"][2]["content"];
        assert_eq!(result[0]["is_error"], true);
        assert_eq!(result[0]["content"], "data\n(image attached after the tool results)");
        assert_eq!(result[1]["tool_use_id"], "b");
        assert_eq!(result[2]["text"], "Images from the error result of tool call a_1 (read):");
        assert_eq!(result[3]["type"], "image");
        assert_eq!(result[3]["cache_control"]["type"], "ephemeral");
        model.api = Api::BedrockConverseStream;
        model.id = "anthropic.claude-3-7-sonnet".into();
        let bedrock = bedrock::body(&model, &req);
        let content = &bedrock["messages"][2]["content"];
        assert_eq!(content[0]["toolResult"]["status"], "error");
        assert_eq!(content[1]["toolResult"]["toolUseId"], "b");
        assert_eq!(content[3]["image"]["source"]["bytes"], "YWJj");
    }

    #[test]
    fn pi_negotiates_anthropic_capabilities_and_codex_summary() {
        let mut claude = model(Api::AnthropicMessages, ThinkingStyle::ClaudeAdaptive);
        for flag in ["supportsMidConvoSystemMessages", "supportsMidConvoToolChanges"] {
            claude.compat.insert(flag.into(), true.into());
        }
        let tools = [json!({"name":"read","parameters":{"type":"object","properties":{}}})];
        let req = Request { tools: &tools, ..request(&[], "") };
        let beta = anthropic_beta(&claude, &req);
        assert!(beta.contains("message-threads-"));
        assert!(beta.contains("inline-tools-"));
        let body = anthropic_body(&claude, &req);
        assert_eq!(body["tools"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(body["tools"][1]["defer_loading"], true);
        assert!(body["tools"][1].get("cache_control").is_none());
        claude.base_url = "https://proxy.example/v1".into();
        assert!(!anthropic_beta(&claude, &req).contains("message-threads-"));
        assert!(anthropic_beta(&claude, &request(&[], "")).is_empty());
        let mut codex = model(Api::OpenaiCodexResponses, ThinkingStyle::Effort);
        let body = responses_body(&codex, &req);
        assert_eq!(body["reasoning"], json!({"effort":"none","summary":"auto"}));
        assert_eq!(body["max_output_tokens"], req.max_output);
        codex.compat.insert("supportsMaxOutputTokens".into(), false.into());
        assert!(responses_body(&codex, &req).get("max_output_tokens").is_none());
    }

    #[test]
    fn every_thinking_style_sends_only_what_the_model_accepts() {
        let kind = |style| {
            let body = anthropic_body(&model(Api::AnthropicMessages, style), &request(&[], ""));
            (body["thinking"]["type"].clone(), body["output_config"].is_null())
        };
        assert_eq!(kind(ThinkingStyle::ClaudeBetween), (json!("between_tools"), true));
        assert_eq!(kind(ThinkingStyle::ClaudeAdaptive), (json!("disabled"), true));
        assert_eq!(kind(ThinkingStyle::ClaudeBudget), (json!("disabled"), true));
        assert_eq!(kind(ThinkingStyle::None), (Value::Null, true));
        let local = completions_body(
            &model(Api::OpenaiCompletions, ThinkingStyle::Template),
            &request(&[], ""),
        );
        assert_eq!(local["chat_template_kwargs"]["enable_thinking"], false);
    }

    #[test]
    fn streams_several_calls_and_reports_broken_arguments() {
        let model = model(Api::OpenaiCompletions, ThinkingStyle::None);
        let mut draft = Draft::default();
        let mut events = Events::default();
        let data = [
            json!({"choices":[{"delta":{"reasoning_content":"think"}}]}),
            json!({"choices":[{"delta":{"content":"on it"}}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"a","function":
                {"name":"read","arguments":"{\"path\":"}}]}}]}),
            json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":
                {"arguments":"\"苹果\"}"}},{"index":1,"function":
                {"name":"bash","arguments":"{oops"}}]}}]}),
            json!({"choices":[{"delta":{},"finish_reason":"stop"}]}),
            json!({"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":5,
                "prompt_tokens_details":{"cached_tokens":4}}}),
        ];
        let text: String = data.iter().map(|v| format!("data: {v}\r\n\r\n")).collect();
        let mut seen = String::new();
        // Every byte boundary, including ones inside a character.
        for byte in text.as_bytes() {
            events
                .feed(&[*byte], |_, data| {
                    completions_event(&mut draft, &serde_json::from_str(data).unwrap(), &mut |d| {
                        if let Delta::Text(t) = d {
                            seen.push_str(&t);
                        }
                    })
                })
                .unwrap();
        }
        let reply = draft.finish(&request(&[], "p"), &model).unwrap();
        assert_eq!(seen, "on it");
        assert_eq!((reply.usage.input, reply.usage.cache_read), (6, 4));
        assert_eq!(reply.stop, StopReason::Tools);
        let calls: Vec<_> = reply.calls().collect();
        assert_eq!(calls[0].2["path"], "苹果");
        assert!(calls[0].3.is_none() && calls[1].3.is_some() && !calls[1].0.is_empty());
    }

    #[test]
    fn provider_backoff_understands_milliseconds_seconds_and_dates() {
        let now = std::time::UNIX_EPOCH + Duration::from_secs(100_000);
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("retry-after", "1.5".parse().unwrap());
        assert_eq!(retry_after(&headers, now), Some(Duration::from_millis(1500)));
        headers.insert("retry-after-ms", "250".parse().unwrap());
        assert_eq!(retry_after(&headers, now), Some(Duration::from_millis(250)));
        headers.insert("retry-after-ms", "NaN".parse().unwrap());
        headers.insert(
            "retry-after",
            httpdate::fmt_http_date(now + Duration::from_secs(13)).parse().unwrap(),
        );
        assert_eq!(retry_after(&headers, now), Some(Duration::from_secs(13)));
    }

    #[test]
    fn an_early_end_is_retried_and_an_overflow_is_not() {
        let model = model(Api::OpenaiCompletions, ThinkingStyle::None);
        let early = Draft::default().finish(&request(&[], ""), &model);
        assert!(matches!(early, Err(Fault::Transient { .. })));
        let long = r#"{"error":{"message":"prompt is too long: 9 tokens"}}"#;
        assert!(matches!(http_fault(400, long, None), Fault::Overflow(_)));
        assert!(matches!(http_fault(429, "slow", None), Fault::Transient { .. }));
        assert!(matches!(http_fault(401, "no", None), Fault::Failed(_)));
    }

    #[test]
    fn claude_stream_rebuilds_signed_reasoning() {
        let mut draft = Draft::default();
        for event in [
            json!({"type":"message_start","message":{"usage":{"input_tokens":3,
                "cache_read_input_tokens":7}}}),
            json!({"type":"content_block_start","index":0,"content_block":
                {"type":"thinking","thinking":"","signature":""}}),
            json!({"type":"content_block_delta","index":0,"delta":
                {"type":"thinking_delta","thinking":"why"}}),
            json!({"type":"content_block_delta","index":0,"delta":
                {"type":"signature_delta","signature":"sig"}}),
            json!({"type":"content_block_start","index":1,"content_block":
                {"type":"tool_use","id":"t","name":"ls","input":{}}}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},
                "usage":{"output_tokens":9}}),
            json!({"type":"message_stop"}),
        ] {
            anthropic_event(&mut draft, "", &event, &mut |_| ()).unwrap();
        }
        let model = model(Api::AnthropicMessages, ThinkingStyle::ClaudeAlways);
        let reply = draft.finish(&request(&[], ""), &model).unwrap();
        assert_eq!(reply.usage.context(), 19);
        assert!(matches!(&reply.content[0], Block::Thinking { opaque: Some(raw), .. }
            if raw["signature"] == "sig" && raw["thinking"] == "why"));
        assert_eq!(reply.calls().next().unwrap().2, &json!({}));
    }
}
