//! Chat Completions and Mistral share tool-call deltas but have different replay formats.
use super::*;

const REASONING_FIELDS: [&str; 3] = ["reasoning_content", "reasoning", "reasoning_text"];

/// Mistral only accepts nine alphanumeric characters. Keep matching call/result ids
/// even when the history was produced by a different model.
#[derive(Default)]
struct ToolIds(BTreeMap<String, String>);

impl ToolIds {
    fn wire(&mut self, id: &str, mistral: bool) -> String {
        if !mistral {
            return id.to_owned();
        }
        if let Some(existing) = self.0.get(id) {
            return existing.clone();
        }
        let normalized: String = id.chars().filter(|c| c.is_ascii_alphanumeric()).collect();
        let seed = if normalized.is_empty() { id } else { &normalized };
        let mut attempt = 0;
        loop {
            let wire = if attempt == 0 && normalized.len() == 9 {
                normalized.clone()
            } else {
                let mut short = if attempt == 0 {
                    short_id(seed)
                } else {
                    short_id(&format!("{seed}:{attempt}"))
                };
                short.truncate(9);
                short
            };
            if !self.0.values().any(|v| v == &wire) {
                self.0.insert(id.into(), wire.clone());
                return wire;
            }
            attempt += 1;
        }
    }
}

fn assistant_content(item: &mut Value, reply: &Assistant, model: &Model, request: &Request<'_>) {
    let replay = replays(reply, model, request) && model.supports("supportsReasoningReplay", true);
    let thought = reply.content.iter().filter_map(|b| match b {
        Block::Thinking { text, opaque } if replay => Some((text, opaque.as_ref())),
        _ => None,
    });
    let text = reply.text();
    if model.api == Api::MistralConversations {
        let mut content = Vec::new();
        for block in &reply.content {
            match block {
                Block::Text { text } if !text.is_empty() => {
                    content.push(json!({"type":"text","text":text}))
                },
                Block::Thinking { text, .. } if replay && !text.is_empty() => content
                    .push(json!({"type":"thinking","thinking":[{"type":"text","text":text}]})),
                _ => (),
            }
        }
        item["prefix"] = false.into();
        if !content.is_empty() {
            item["content"] = content.into();
        }
        return;
    }
    if !text.is_empty()
        || model.supports("requiresAssistantAfterToolResult", false)
        || model.supports("requiresNonNullAssistantContent", false)
    {
        item["content"] = text.clone().into();
    } else {
        item["content"] = Value::Null;
    }
    let thoughts = thought.clone().map(|(s, _)| s.as_str()).collect::<Vec<_>>().join("\n");
    let replay_data = thought.filter_map(|(_, v)| v).next();
    if let Some(data) = replay_data {
        if data["reasoning_details"].is_array() {
            item["reasoning_details"] = data["reasoning_details"].clone();
        } else if data["reasoning_opaque"].is_string() {
            item["reasoning_opaque"] = data["reasoning_opaque"].clone();
        }
    }
    if !thoughts.is_empty() && model.supports("requiresThinkingAsText", false) {
        let mut parts = vec![json!({"type":"text","text":thoughts})];
        if !text.is_empty() {
            parts.push(json!({"type":"text","text":text}));
        }
        item["content"] = parts.into();
    } else if !thoughts.is_empty() && item["reasoning_details"].is_null() {
        let field = replay_data
            .and_then(|v| v["field"].as_str())
            .filter(|f| REASONING_FIELDS.contains(f))
            .unwrap_or("reasoning_content");
        let field = if model.provider == "opencode-go" && field == "reasoning" {
            "reasoning_content"
        } else {
            field
        };
        item[field] = thoughts.into();
    }
    if model.thinking != ThinkingStyle::None
        && item["reasoning_content"].is_null()
        && model.supports(
            "requiresReasoningContentOnAssistantMessages",
            compat::detect(model) == "deepseek",
        )
    {
        item["reasoning_content"] = "".into();
    }
}

pub(super) fn completions_body(model: &Model, request: &Request<'_>) -> Value {
    let mistral = model.api == Api::MistralConversations;
    let developer = model.thinking != ThinkingStyle::None
        && model.supports("supportsDeveloperRole", compat::detect(model) == "openai");
    let mut messages =
        vec![json!({"role":if developer {"developer"}else{"system"},"content":request.system})];
    let mut ids = ToolIds::default();
    let bridge = |messages: &mut Vec<Value>| {
        if model.supports("requiresAssistantAfterToolResult", false)
            && messages.last().is_some_and(|m| m["role"] == "tool")
        {
            messages
                .push(json!({"role":"assistant","content":"I have processed the tool results."}));
        }
    };
    let parts = |content: &[Block]| -> Value {
        if let [Block::Text { text }] = content {
            return text.clone().into();
        }
        content
            .iter()
            .filter_map(|block| match block {
                Block::Text { text } => Some(json!({"type":"text","text":text})),
                Block::Image { mime, data } if model.images && mistral => Some(
                    json!({"type":"image_url","image_url":format!("data:{mime};base64,{data}")}),
                ),
                Block::Image { mime, data } if model.images => Some(json!({"type":"image_url",
                    "image_url":{"url":format!("data:{mime};base64,{data}")}})),
                Block::Image { .. } => Some(json!({"type":"text","text":NO_IMAGES})),
                _ => None,
            })
            .collect()
    };
    let mut pictures: Vec<Block> = Vec::new();
    for message in request.messages {
        // Tool messages take text only, so their images follow as a user message.
        if !pictures.is_empty() && !matches!(message, Message::ToolResult { .. }) {
            bridge(&mut messages);
            messages.push(json!({"role":"user","content":parts(&pictures)}));
            pictures.clear();
        }
        match message {
            Message::User { content } => {
                bridge(&mut messages);
                messages.push(json!({"role":"user","content":parts(content)}));
            },
            Message::Assistant(reply) => {
                let calls: Vec<Value> = reply
                    .calls()
                    .map(|(id, name, arguments, _)| {
                        let mut call = json!({"id":ids.wire(id,mistral),"type":"function",
                            "function":{"name":name,"arguments":arguments.to_string()}});
                        if mistral {
                            call["index"] = 0.into();
                        }
                        call
                    })
                    .collect();
                if reply.text().is_empty() && calls.is_empty() {
                    continue;
                }
                let mut item = json!({"role":"assistant"});
                assistant_content(&mut item, reply, model, request);
                if !calls.is_empty() {
                    item["tool_calls"] = calls.into();
                }
                messages.push(item);
            },
            Message::ToolResult { id, name, content, error, .. } => {
                let mut text = text_of(content);
                let images: Vec<Block> =
                    content.iter().filter(|b| matches!(b, Block::Image { .. })).cloned().collect();
                if text.trim().is_empty() {
                    text =
                        if images.is_empty() { "(no tool output)" } else { "(see attached image)" }
                            .into();
                }
                if mistral {
                    let prefix = if *error { "[tool error] " } else { "" };
                    let mut chunks =
                        vec![json!({"type":"text","text":format!("{prefix}{}", text.trim())})];
                    if let Value::Array(images) = parts(&images) {
                        chunks.extend(images);
                    }
                    messages.push(json!({"role":"tool","name":name,"tool_call_id":ids.wire(id,true),"content":chunks}));
                    continue;
                }
                if !images.is_empty() {
                    if pictures.is_empty() {
                        pictures.push(Block::text("Attached image(s) from tool result:"));
                    }
                    pictures.extend(images);
                }
                let mut item = json!({"role":"tool","tool_call_id":id,"content":text});
                if model.supports("requiresToolResultName", false) {
                    item["name"] = name.clone().into();
                }
                messages.push(item);
            },
        }
    }
    if !pictures.is_empty() {
        bridge(&mut messages);
        messages.push(json!({"role":"user","content":parts(&pictures)}));
    }
    let tools: Vec<Value> = request
        .tools
        .iter()
        .map(|tool| {
            let mut spec = json!({"type":"function","function":{"name":tool["name"],
                "description":tool["description"],"parameters":tool["parameters"]}});
            if model.supports("supportsStrictMode", mistral) {
                spec["function"]["strict"] = tool["strict"].as_bool().unwrap_or(false).into();
            }
            spec
        })
        .collect();
    let mut body = json!({"model":model.wire(),"messages":messages,"stream":true});
    if !tools.is_empty()
        || model.supports("requiresToolsWithToolHistory", false)
            && request.messages.iter().any(|m| matches!(m, Message::ToolResult { .. }))
    {
        body["tools"] = tools.into();
    }
    if mistral {
        body["max_tokens"] = request.max_output.into();
        body["prompt_cache_key"] = request.session.into();
        let level = request.thinking;
        if model.thinking != ThinkingStyle::None {
            if model.levels.is_empty() && level != Thinking::Off {
                body["prompt_mode"] = "reasoning".into();
            } else if !model.levels.is_empty()
                && let Some(effort) = model.level(level, (level != Thinking::Off).then_some("high"))
            {
                body["reasoning_effort"] = effort.into();
            }
        }
        compat::sample(&mut body, model, level);
    } else {
        compat::chat_options(&mut body, model, request);
    }
    body
}

/// Reasoning first, then text, then calls in their own order.
const TEXT_INDEX: u64 = 1;
const CALL_INDEX: u64 = 2;

fn reasoning(draft: &mut Draft, delta: &Value, sink: Sink<'_>) {
    let field = REASONING_FIELDS
        .iter()
        .copied()
        .find(|&key| delta[key].as_str().is_some_and(|s| !s.is_empty()));
    let details = delta["reasoning_details"].as_array().filter(|v| !v.is_empty());
    let signature = delta["reasoning_opaque"].as_str();
    if field.is_none() && details.is_none() && signature.is_none() {
        return;
    }
    draft.thinking(0, field.and_then(|k| delta[k].as_str()).unwrap_or_default(), sink);
    let Some(Part::Thinking { opaque, .. }) = draft.blocks.get_mut(&0) else {
        return;
    };
    let data = opaque.get_or_insert_with(|| json!({}));
    if let Some(field) = field {
        data["field"] = field.into();
    }
    if let Some(value) = signature {
        data["reasoning_opaque"] = value.into();
    }
    if let Some(details) = details {
        if data["reasoning_details"].is_null() {
            data["reasoning_details"] = json!([]);
        }
        let saved = data["reasoning_details"].as_array_mut().unwrap();
        for detail in details.iter().filter(|d| d.is_object()) {
            if let Some(previous) = saved.last_mut().filter(|prev| {
                prev["type"] == detail["type"]
                    && prev["index"] == detail["index"]
                    && prev["id"] == detail["id"]
            }) {
                for (key, value) in detail.as_object().unwrap() {
                    if matches!(key.as_str(), "text" | "data" | "summary" | "signature")
                        && let (Value::String(text), Some(delta)) =
                            (&mut previous[key], value.as_str())
                    {
                        text.push_str(delta);
                    } else {
                        previous[key] = value.clone();
                    }
                }
            } else {
                saved.push(detail.clone());
            }
        }
    }
}

pub(super) fn completions_event(draft: &mut Draft, value: &Value, sink: Sink<'_>) -> Outcome<()> {
    if !value["error"].is_null() {
        return Err(stream_fault(&value["error"]));
    }
    let usage = &value["usage"];
    if let Some(prompt) = usage["prompt_tokens"].as_u64() {
        let cached = [
            &usage["prompt_tokens_details"]["cached_tokens"],
            &usage["prompt_token_details"]["cached_tokens"],
            &usage["promptTokensDetails"]["cachedTokens"],
            &usage["promptTokenDetails"]["cachedTokens"],
            &usage["num_cached_tokens"],
            &usage["numCachedTokens"],
            &usage["prompt_cache_hit_tokens"],
        ]
        .into_iter()
        .find_map(Value::as_u64)
        .unwrap_or(0)
        .min(prompt);
        draft.usage = Usage {
            input: prompt.saturating_sub(cached),
            output: usage["completion_tokens"].as_u64().unwrap_or(0),
            cache_read: cached,
            cache_write: 0,
        };
    }
    let choice = &value["choices"][0];
    let delta = if choice["delta"].is_object() { &choice["delta"] } else { &choice["message"] };
    reasoning(draft, delta, sink);
    draft.text(TEXT_INDEX, delta["content"].as_str().unwrap_or_default(), sink);
    for item in delta["content"].as_array().into_iter().flatten() {
        match item["type"].as_str() {
            Some("text") => draft.text(TEXT_INDEX, item["text"].as_str().unwrap_or_default(), sink),
            Some("thinking") => {
                for part in item["thinking"].as_array().into_iter().flatten() {
                    draft.thinking(0, part["text"].as_str().unwrap_or_default(), sink);
                }
            },
            _ => (),
        }
    }
    for (position, call) in delta["tool_calls"].as_array().into_iter().flatten().enumerate() {
        let index = CALL_INDEX
            .checked_add(call["index"].as_u64().unwrap_or(position as u64))
            .ok_or_else(|| Fault::failed("invalid tool call index"))?;
        let function = &call["function"];
        let arguments = match &function["arguments"] {
            Value::String(text) => text.clone(),
            Value::Null => String::new(),
            other => other.to_string(),
        };
        draft.call(
            index,
            call["id"].as_str().unwrap_or_default(),
            function["name"].as_str().unwrap_or_default(),
            &arguments,
            sink,
        );
    }
    if let Some(reason) = choice["finish_reason"].as_str() {
        draft.done = true;
        draft.stop = Some(match reason {
            "length" | "model_length" => StopReason::Length,
            "error" => return Err(stream_fault(&choice["error"])),
            "content_filter" => StopReason::Refusal,
            "tool_calls" | "function_call" => StopReason::Tools,
            _ => StopReason::End,
        });
    }
    Ok(())
}
