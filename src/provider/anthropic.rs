//! Anthropic Messages
use super::*;

pub(super) fn claude_tool<'a>(model: &Model, name: &'a str) -> &'a str {
    if !model.oauth {
        return name;
    }
    [
        "Read",
        "Write",
        "Edit",
        "Bash",
        "Grep",
        "Glob",
        "AskUserQuestion",
        "EnterPlanMode",
        "ExitPlanMode",
        "KillShell",
        "NotebookEdit",
        "Skill",
        "Task",
        "TaskOutput",
        "TodoWrite",
        "WebFetch",
        "WebSearch",
    ]
    .into_iter()
    .find(|c| c.eq_ignore_ascii_case(name))
    .unwrap_or(name)
}

fn inline_tools(model: &Model, request: &Request<'_>) -> bool {
    !request.tools.is_empty()
        && model.supports("supportsMidConvoSystemMessages", false)
        && model.supports("supportsMidConvoToolChanges", false)
}

pub(super) fn anthropic_beta(model: &Model, request: &Request<'_>) -> String {
    let mut features = Vec::new();
    if model.oauth {
        features.extend(["claude-code-20250219", "oauth-2025-04-20"]);
    }
    if !request.tools.is_empty() && !model.supports("supportsEagerToolInputStreaming", true) {
        features.push("fine-grained-tool-streaming-2025-05-14");
    }
    if model.thinking == ThinkingStyle::ClaudeBudget && request.thinking != Thinking::Off {
        features.push("interleaved-thinking-2025-05-14");
    }
    if model
        .compat
        .get("allowedFallbackModels")
        .and_then(Value::as_array)
        .is_some_and(|a| !a.is_empty())
    {
        features.push("server-side-fallback-2026-07-01");
    }
    if model.supports("supportsMidConvoEffort", false) {
        features.extend([
            "mid-conversation-output-config-2026-07-01",
            "thinking-binding-controls-2026-08-01",
        ]);
    }
    if inline_tools(model, request) {
        features.push("inline-tools-2026-09-15");
    }
    // Even stateless requests negotiate this on the direct endpoint. A proxy opts in.
    let direct = reqwest::Url::parse(&model.base_url)
        .is_ok_and(|url| url.host_str() == Some("api.anthropic.com"));
    if model.supports("supportsMessageThreads", direct) {
        features.push("message-threads-2026-08-12");
    }
    features.join(",")
}

fn anthropic_content(content: &[Block], images: bool) -> Vec<Value> {
    content
        .iter()
        .filter_map(|block| match block {
            Block::Text { text } if text.trim().is_empty() => None,
            Block::Text { text } => Some(json!({"type":"text","text":text})),
            Block::Image { mime, data } if images => Some(json!({"type":"image",
                "source":{"type":"base64","media_type":mime,"data":data}})),
            Block::Image { .. } => Some(json!({"type":"text","text":NO_IMAGES})),
            _ => None,
        })
        .collect()
}

pub(super) fn anthropic_body(model: &Model, request: &Request<'_>) -> Value {
    let mut messages: Vec<Value> = Vec::new();
    let mut cache = json!({"type":"ephemeral"});
    if compat::long_cache(model, true) {
        cache["ttl"] = "1h".into();
    }
    let active_effort = native_effort(model, request.thinking);
    let effort_item =
        |effort: &str| json!({"role":"system","content":[],"output_config":{"effort":effort}});
    for group in request.messages.chunk_by(consecutive_results) {
        match &group[0] {
            Message::User { content } => {
                let blocks = anthropic_content(content, model.images);
                if !blocks.is_empty() {
                    let parts = match content.as_slice() {
                        [Block::Text { text }] => json!(text),
                        _ => Value::Array(blocks),
                    };
                    messages.push(json!({"role":"user","content":parts}));
                }
            },
            Message::Assistant(reply) => {
                let keep = replays(reply, model, request);
                if keep
                    && active_effort.is_some()
                    && let Some(historical) = &reply.provider_thinking_level
                {
                    messages.push(effort_item(historical));
                }
                let content: Vec<_> = reply
                    .content
                    .iter()
                    .filter_map(|block| match block {
                        Block::Text { text } if text.trim().is_empty() => None,
                        Block::Text { text } => Some(json!({"type":"text","text":text})),
                        Block::Thinking { text, opaque: Some(raw) } if keep => {
                            if raw["type"] == "redacted_thinking"
                                || raw["signature"].as_str().is_some_and(|s| !s.is_empty())
                            {
                                Some(raw.clone())
                            } else if text.trim().is_empty() {
                                None
                            } else if model.supports("allowEmptySignature", false) {
                                Some(json!({"type":"thinking","thinking":text,"signature":""}))
                            } else {
                                Some(json!({"type":"text","text":text}))
                            }
                        },
                        Block::ToolCall { id, name, arguments, .. } => Some(json!({
                            "type":"tool_use","id":claude_id(id),"name":claude_tool(model,name),"input":arguments})),
                        _ => None,
                    })
                    .collect();
                if !content.is_empty() {
                    messages.push(json!({"role":"assistant","content":content}));
                }
            },
            Message::ToolResult { .. } => {
                let mut results = Vec::new();
                let mut after = Vec::new();
                for result in group {
                    let Message::ToolResult { id, name, content, error, .. } = result else {
                        continue;
                    };
                    let id = claude_id(id);
                    let blocks = super::super::images::result_blocks(
                        content,
                        &id,
                        name,
                        *error && model.images,
                        &mut after,
                    );
                    let content = if blocks.iter().any(|b| matches!(b, Block::Image { .. })) {
                        Value::Array(anthropic_content(&blocks, model.images))
                    } else {
                        Value::String(text_of(&blocks))
                    };
                    results.push(json!({"type":"tool_result","tool_use_id":id,
                        "content":content,"is_error":error}));
                }
                results.extend(anthropic_content(&after, model.images));
                messages.push(json!({"role":"user","content":results}));
            },
        }
    }
    if let Some(last) = messages.last_mut().filter(|m| m["role"] == "user") {
        if let Some(text) = last["content"].as_str() {
            last["content"] = json!([{"type":"text","text":text,"cache_control":cache}]);
        } else if let Some(block) = last["content"].as_array_mut().and_then(|v| v.last_mut()) {
            block["cache_control"] = cache.clone();
        }
    }
    if let Some(active) = &active_effort {
        messages.push(effort_item(active));
    }
    let mut tools: Vec<Value> = request
        .tools
        .iter()
        .map(|tool| {
            let mut tool = json!({"name":claude_tool(model,tool["name"].as_str().unwrap_or_default()),"description":tool["description"],
                "input_schema":tool["parameters"]});
            if tool["input_schema"]["type"]=="object" && tool["input_schema"]["required"].is_null() {
                tool["input_schema"]["required"]=json!([]);
            }
            if model.supports("supportsEagerToolInputStreaming",true) {
                tool["eager_input_streaming"] = true.into();
            }
            tool
        })
        .collect();
    let mut body = json!({
        "model":model.wire(), "stream":true, "max_tokens":request.max_output,
        "system":[{"type":"text","text":request.system,"cache_control":cache}],
        "messages":messages,
    });
    if let Some(last) = tools.last_mut() {
        if model.supports("supportsCacheControlOnTools", true) {
            last["cache_control"] = cache;
        }
        // pi reserves a deferred slot after the cache breakpoint. The service hides it
        // from the model and keeps the cached tool prefix stable.
        if inline_tools(model, request) {
            tools.push(json!({"name":"__pi_deferred_placeholder__",
                "description":"Reserved placeholder. Never available. Never call this.",
                "input_schema":{"type":"object","properties":{},"required":[]},
                "defer_loading":true}));
        }
        body["tools"] = tools.into();
    }
    if let Some(list) = model
        .compat
        .get("allowedFallbackModels")
        .and_then(Value::as_array)
        .filter(|a| !a.is_empty())
    {
        body["fallbacks"] =
            list.iter().filter_map(|m| m["model"].as_str()).map(|id| json!({"model":id})).collect();
    }
    let level = request.thinking;
    let effort = match level {
        Thinking::Off | Thinking::Minimal | Thinking::Low => "low",
        Thinking::Xhigh if model.thinking == ThinkingStyle::ClaudeAdaptiveBasic => "high",
        other => other.name(),
    };
    let effort = model.level(level, Some(effort)).unwrap_or_else(|| effort.into());
    let adaptive = json!({"type":"adaptive","display":"summarized"});
    if active_effort.is_some() {
        body["thinking"] = adaptive;
        body["thinking"]["block_binding"] = json!({"prefix_mismatch_behavior":"drop_block"});
        body["output_config"] = json!({"effort":"low"});
        return body;
    }
    match model.thinking {
        ThinkingStyle::ClaudeAlways => {
            body["thinking"] = adaptive;
            body["output_config"] = json!({"effort":effort});
        },
        ThinkingStyle::ClaudeBetween
        | ThinkingStyle::ClaudeAdaptive
        | ThinkingStyle::ClaudeAdaptiveBasic => {
            body["thinking"] = match (level, model.thinking) {
                (Thinking::Off, ThinkingStyle::ClaudeBetween) => json!({"type":"between_tools"}),
                (Thinking::Off, _) => json!({"type":"disabled"}),
                _ => adaptive,
            };
            if level != Thinking::Off {
                body["output_config"] = json!({"effort":effort});
            }
        },
        ThinkingStyle::ClaudeBudget if level != Thinking::Off => {
            let budget = compat::budget(level, request.max_output);
            // pi's Messages adapter uses its default budget when context clamping
            // leaves zero tokens for thinking (e.g. a 4096-token gateway model).
            let budget = if budget == 0 { 1024 } else { budget };
            body["thinking"] =
                json!({"type":"enabled","budget_tokens":budget,"display":"summarized"});
        },
        ThinkingStyle::ClaudeBudget if !matches!(model.levels.get("off"), Some(None)) => {
            body["thinking"] = json!({"type":"disabled"})
        },
        _ => (),
    }
    body
}

/// Claude accepts only these characters, and other providers use more.
pub(super) fn claude_id(id: &str) -> String {
    id.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
        .take(64)
        .collect()
}

pub(super) fn anthropic_event(
    draft: &mut Draft,
    name: &str,
    value: &Value,
    sink: Sink<'_>,
) -> Outcome<()> {
    let kind = value["type"].as_str().unwrap_or(name);
    let index = value["index"].as_u64().unwrap_or(0);
    let usage = |usage: &mut Usage, from: &Value| {
        for (key, field) in [
            ("input_tokens", &mut usage.input),
            ("output_tokens", &mut usage.output),
            ("cache_read_input_tokens", &mut usage.cache_read),
            ("cache_creation_input_tokens", &mut usage.cache_write),
        ] {
            if let Some(n) = from[key].as_u64() {
                *field = n;
            }
        }
    };
    match kind {
        "message_start" => usage(&mut draft.usage, &value["message"]["usage"]),
        "content_block_start" => {
            let block = &value["content_block"];
            match block["type"].as_str() {
                Some("text") => {
                    draft.text(index, block["text"].as_str().unwrap_or_default(), sink);
                },
                Some("thinking" | "redacted_thinking") => {
                    draft.blocks.insert(
                        index,
                        Part::Thinking {
                            text: block["thinking"].as_str().unwrap_or_default().into(),
                            opaque: Some(block.clone()),
                        },
                    );
                },
                Some("tool_use") => draft.call(
                    index,
                    block["id"].as_str().unwrap_or_default(),
                    block["name"].as_str().unwrap_or_default(),
                    "",
                    sink,
                ),
                _ => (),
            }
        },
        "content_block_delta" => {
            let delta = &value["delta"];
            match delta["type"].as_str() {
                Some("text_delta") => {
                    draft.text(index, delta["text"].as_str().unwrap_or_default(), sink);
                },
                Some("input_json_delta") => {
                    draft.call(
                        index,
                        "",
                        "",
                        delta["partial_json"].as_str().unwrap_or_default(),
                        sink,
                    );
                },
                Some("thinking_delta") => {
                    let text = delta["thinking"].as_str().unwrap_or_default();
                    draft.thinking(index, text, sink);
                    if let Some(Part::Thinking { text, opaque: Some(raw) }) =
                        draft.blocks.get_mut(&index)
                    {
                        raw["thinking"] = text.as_str().into();
                    }
                },
                Some("signature_delta") => {
                    if let Some(Part::Thinking { opaque: Some(raw), .. }) =
                        draft.blocks.get_mut(&index)
                    {
                        let mut all = raw["signature"].as_str().unwrap_or_default().to_owned();
                        all.push_str(delta["signature"].as_str().unwrap_or_default());
                        raw["signature"] = all.into();
                    }
                },
                _ => (),
            }
        },
        "message_delta" => {
            usage(&mut draft.usage, &value["usage"]);
            draft.stop = match value["delta"]["stop_reason"].as_str() {
                Some("tool_use") => Some(StopReason::Tools),
                Some("max_tokens") => Some(StopReason::Length),
                Some("refusal") => Some(StopReason::Refusal),
                Some("model_context_window_exceeded") => Some(StopReason::Length),
                Some(_) => Some(StopReason::End),
                None => draft.stop,
            };
        },
        "message_stop" => draft.done = true,
        "error" => return Err(stream_fault(&value["error"])),
        _ => (),
    }
    Ok(())
}
