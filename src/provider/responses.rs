//! OpenAI Responses
use super::*;

pub(super) fn effort(level: Thinking) -> &'static str {
    match level {
        Thinking::Off => "none",
        Thinking::Max => "xhigh",
        other => other.name(),
    }
}

pub(super) fn responses_body(model: &Model, request: &Request<'_>) -> Value {
    let mut input: Vec<Value> = Vec::new();
    let codex = model.api == Api::OpenaiCodexResponses;
    let subscription = chatgpt_sign_in(model);
    let active_effort = native_effort(model, request.thinking);
    let mut initial = None;
    let mut previous = None;
    let mut update = |items: &mut Vec<Value>, level: &str| {
        if codex {
            if previous.as_deref() == Some(level) {
                return;
            }
            previous = Some(level.to_owned());
            if initial.is_none() {
                initial = Some(level.to_owned());
                return;
            }
        }
        items.push(json!({"type":"configuration_update","reasoning":{"effort":level}}));
    };
    if !request.system.is_empty() {
        let role = if model.thinking != ThinkingStyle::None
            && model.supports("supportsDeveloperRole", true)
        {
            "developer"
        } else {
            "system"
        };
        input.push(json!({"role":role,"content":request.system}));
    }
    let parts = |content: &[Block]| -> Vec<Value> {
        content
            .iter()
            .filter_map(|block| match block {
                Block::Text { text } => Some(json!({"type":"input_text","text":text})),
                Block::Image { mime, data } if model.images => Some(json!({"type":"input_image",
                    "detail":"auto","image_url":format!("data:{mime};base64,{data}")})),
                Block::Image { .. } => Some(json!({"type":"input_text","text":NO_IMAGES})),
                _ => None,
            })
            .collect()
    };
    for (n, message) in request.messages.iter().enumerate() {
        match message {
            Message::User { content } => {
                input.push(json!({"role":"user","content":parts(content)}));
            },
            Message::Assistant(reply) => {
                let keep = replays(reply, model, request);
                if keep
                    && active_effort.is_some()
                    && let Some(level) = &reply.provider_thinking_level
                {
                    update(&mut input, level);
                }
                let mut text_index = 0;
                for (i, block) in reply.content.iter().enumerate() {
                    let signature = reply.signatures.get(&i).filter(|_| keep);
                    match block {
                        Block::Text { text } => {
                            let meta = signature
                                .and_then(|s| serde_json::from_str::<Value>(s).ok())
                                .unwrap_or_default();
                            let id = match meta["id"].as_str().filter(|id| !id.is_empty()) {
                                Some(id) if id.encode_utf16().count() > 64 => {
                                    format!("msg_{}", short_id(id))
                                },
                                Some(id) => id.to_owned(),
                                None if text_index == 0 => format!("msg_pi_{n}"),
                                None => format!("msg_pi_{n}_{text_index}"),
                            };
                            text_index += 1;
                            let mut item = json!({"type":"message","id":id,"status":"completed",
                                "role":"assistant","content":[{"type":"output_text","text":text,"annotations":[]}]});
                            if let Some(phase) = meta["phase"].as_str() {
                                item["phase"] = phase.into();
                            }
                            input.push(item);
                        },
                        Block::Thinking { opaque: Some(raw), .. } if keep => {
                            input.push(raw.clone());
                        },
                        Block::ToolCall { id, name, arguments, .. } => {
                            let mut call = json!({"type":"function_call","call_id":id,"name":name,
                                "status":"completed","arguments":arguments.to_string()});
                            if let Some(item_id) = signature.filter(|id| id.starts_with("fc_")) {
                                call["id"] = item_id.clone().into();
                            }
                            input.push(call);
                        },
                        _ => (),
                    }
                }
            },
            Message::ToolResult { id, content, .. } => {
                let images = content.iter().any(|b| matches!(b, Block::Image { .. }));
                let output =
                    if images { parts(content).into() } else { Value::from(text_of(content)) };
                input.push(json!({"type":"function_call_output","call_id":id,"output":output}));
            },
        }
    }
    if let Some(level) = &active_effort {
        update(&mut input, level);
    }
    let mut tools: Vec<Value> = request
        .tools
        .iter()
        .map(|tool| {
            let mut function=json!({"type":"function","name":tool["name"],"description":tool["description"],
                "parameters":tool["parameters"]});
            if model.supports("supportsStrictMode",codex || model.api==Api::AzureOpenaiResponses) {
                function["strict"]=if codex {Value::Null}else{false.into()};
            }
            function
        })
        .collect();
    if !tools.is_empty()
        && model.supports("supportsAdditionalTools", false)
        && model.supports("supportsMidConvoSystemMessages", false)
    {
        input.insert(0,json!({"type":"additional_tools","role":"developer","tools":std::mem::take(&mut tools)}));
    }
    let mut body = json!({"model":model.wire(),"input":input,"stream":true,"store":false});
    if !tools.is_empty() {
        body["tools"] = tools.into();
    }
    if model.compat.get("promptCacheKeyMode").is_none_or(|mode| mode != "disabled") {
        body["prompt_cache_key"] = request.session.into();
    }
    if !subscription && model.supports("supportsMaxOutputTokens", true) {
        body["max_output_tokens"] = request.max_output.max(16).into();
    }
    if model.api == Api::OpenaiResponses && !subscription && compat::long_cache(model, true) {
        if model.supports("supportsExplicitPromptCacheMode", false) {
            body["prompt_cache_options"] = json!({"ttl":"30m"});
        } else {
            body["prompt_cache_retention"] = "24h".into();
        }
    }
    if codex {
        body["text"] = json!({"verbosity":"low"});
        body["tool_choice"] = "auto".into();
        body["parallel_tool_calls"] = true.into();
    }
    if model.thinking == ThinkingStyle::Effort
        && let Some(value) = model.level(request.thinking, Some(effort(request.thinking)))
    {
        if active_effort.is_some() {
            body["reasoning"] =
                json!({"effort":initial.as_deref().unwrap_or("medium"),"summary":"auto"});
        } else if codex || request.thinking != Thinking::Off {
            body["reasoning"] = json!({"effort":value,"summary":"auto"});
        } else if model.provider != "github-copilot" {
            body["reasoning"] = json!({"effort":value});
        }
    }
    if codex || model.provider == "xai" || body["reasoning"]["summary"].is_string() {
        body["include"] = json!(["reasoning.encrypted_content"]);
    }
    if !codex {
        compat::sample(&mut body, model, request.thinking);
    }
    if subscription && let Some(fields) = body.as_object_mut() {
        for name in
            ["temperature", "max_output_tokens", "prompt_cache_options", "prompt_cache_retention"]
        {
            fields.remove(name);
        }
    }
    body
}

pub(super) fn responses_event(draft: &mut Draft, value: &Value, sink: Sink<'_>) -> Outcome<()> {
    let index = value["output_index"].as_u64().unwrap_or(0);
    let delta = value["delta"].as_str().unwrap_or_default();
    match value["type"].as_str().unwrap_or_default() {
        "response.output_text.delta" | "response.refusal.delta" => draft.text(index, delta, sink),
        "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
            draft.thinking(index, delta, sink);
        },
        "response.output_item.added" if value["item"]["type"] == "function_call" => {
            let item = &value["item"];
            if let Some(id) = item["id"].as_str() {
                draft.signatures.insert(index, id.into());
            }
            draft.pending_calls.insert(index);
            draft.call(
                index,
                item["call_id"].as_str().unwrap_or_default(),
                item["name"].as_str().unwrap_or_default(),
                "",
                sink,
            );
        },
        "response.function_call_arguments.delta" => draft.call(index, "", "", delta, sink),
        "response.function_call_arguments.done" => {
            if let Some(Part::Call { arguments, .. }) = draft.blocks.get_mut(&index)
                && let Some(complete) = value["arguments"].as_str()
            {
                *arguments = complete.into();
                draft.pending_calls.remove(&index);
            }
        },
        "response.output_item.done" => {
            let item = &value["item"];
            match item["type"].as_str() {
                Some("function_call") => {
                    if let Some(id) = item["id"].as_str() {
                        draft.signatures.insert(index, id.into());
                    }
                    draft.pending_calls.remove(&index);
                    let arguments = match &item["arguments"] {
                        Value::String(text) => text.clone(),
                        other => other.to_string(),
                    };
                    draft.blocks.insert(
                        index,
                        Part::Call {
                            id: item["call_id"].as_str().unwrap_or_default().into(),
                            name: item["name"].as_str().unwrap_or_default().into(),
                            arguments,
                        },
                    );
                },
                Some("reasoning") => {
                    let mut raw = item.clone();
                    if let Some(fields) = raw.as_object_mut() {
                        fields.remove("status");
                    }
                    // Without the ciphertext an unstored item can't be replayed.
                    let sealed = item["encrypted_content"].is_string().then_some(raw);
                    draft.thinking(index, "", sink);
                    if let Some(Part::Thinking { opaque, .. }) = draft.blocks.get_mut(&index) {
                        *opaque = sealed;
                    }
                },
                Some("message") => {
                    let meta = json!({"id":item["id"],"phase":item["phase"]});
                    if item["id"].is_string() || item["phase"].is_string() {
                        draft.signatures.insert(index, meta.to_string());
                    }
                    if !draft.blocks.contains_key(&index) {
                        for part in item["content"].as_array().into_iter().flatten() {
                            if let Some(text) =
                                part["text"].as_str().or_else(|| part["refusal"].as_str())
                            {
                                draft.text(index, text, sink);
                            }
                        }
                    }
                },
                _ => (),
            }
        },
        "response.completed" | "response.incomplete" | "response.done" => {
            let response = &value["response"];
            if response["status"] == "failed" || response["error"].is_object() {
                return Err(stream_fault(&response["error"]));
            }
            for (i, item) in response["output"].as_array().into_iter().flatten().enumerate() {
                if !draft.blocks.contains_key(&(i as u64))
                    || draft.pending_calls.contains(&(i as u64))
                {
                    responses_event(
                        draft,
                        &json!({"type":"response.output_item.done","output_index":i,"item":item}),
                        sink,
                    )?;
                }
            }
            let usage = &response["usage"];
            let cached = usage["input_tokens_details"]["cached_tokens"].as_u64().unwrap_or(0);
            draft.usage = Usage {
                input: usage["input_tokens"].as_u64().unwrap_or(0).saturating_sub(cached),
                output: usage["output_tokens"].as_u64().unwrap_or(0),
                cache_read: cached,
                cache_write: 0,
            };
            draft.stop = Some(match response["incomplete_details"]["reason"].as_str() {
                Some("content_filter") => StopReason::Refusal,
                Some(_) => StopReason::Length,
                None if response["status"] == "incomplete"
                    || value["type"] == "response.incomplete" =>
                {
                    StopReason::Length
                },
                None => StopReason::End,
            });
            draft.done = true;
        },
        "response.failed" => return Err(stream_fault(&value["response"]["error"])),
        "error" => {
            let nested = &value["error"];
            return Err(stream_fault(if nested.is_object() { nested } else { value }));
        },
        _ => (),
    }
    Ok(())
}
