//! Google AI Ultra's Interactions API streams steps instead of Gemini candidates.
use super::*;

fn parts(blocks: &[Block], images: bool) -> Vec<Value> {
    blocks
        .iter()
        .filter_map(|b| match b {
            Block::Text { text } => Some(json!({"type":"text","text":text})),
            Block::Image { mime, data } if images => {
                Some(json!({"type":"image","mime_type":mime,"data":data}))
            },
            Block::Image { .. } => Some(json!({"type":"text","text":NO_IMAGES})),
            _ => None,
        })
        .collect()
}

pub(super) fn body(model: &Model, request: &Request<'_>) -> Outcome<Value> {
    let mut steps: Vec<Value> = Vec::new();
    for message in request.messages {
        match message {
            Message::User { content } => {
                steps.push(json!({"type":"user_input","content":parts(content,model.images)}))
            },
            Message::Assistant(reply) => {
                let mut signed = false;
                for (i, block) in reply.content.iter().enumerate() {
                    match block {
                        Block::Thinking { text, .. } if replays(reply, model, request) => {
                            let mut part = json!({"type":"thought"});
                            if let Some(value) = reply.signatures.get(&i) {
                                signed = true;
                                part["signature"] = json!(value);
                            }
                            if !text.is_empty() {
                                part["summary"] = json!([{"type":"text","text":text}]);
                            }
                            steps.push(part);
                        },
                        Block::Text { text } if !text.is_empty() => {
                            let text = json!({"type":"text","text":text});
                            if let Some(prev) = steps
                                .last_mut()
                                .filter(|v| v["type"] == "model_output")
                                .and_then(|v| v["content"].as_array_mut())
                            {
                                prev.push(text);
                            } else {
                                steps.push(json!({"type":"model_output","content":[text]}));
                            }
                        },
                        Block::ToolCall { id, name, arguments, .. } => {
                            if !signed {
                                steps.push(json!({"type":"thought","signature":"skip_thought_signature_validator"}));
                                signed = true;
                            }
                            steps.push(json!({"type":"function_call","id":id,"name":name,"arguments":arguments}));
                        },
                        _ => (),
                    }
                }
            },
            Message::ToolResult { id, name, content, error, .. } => {
                let result = if content.iter().any(|b| matches!(b, Block::Image { .. })) {
                    Value::Array(parts(content, model.images))
                } else {
                    text_of(content).into()
                };
                let mut step =
                    json!({"type":"function_result","call_id":id,"name":name,"result":result});
                if *error {
                    step["is_error"] = true.into();
                }
                steps.push(step);
            },
        }
    }
    let mut generation = json!({"max_output_tokens":request.max_output});
    let level = request.thinking;
    if level != Thinking::Off {
        let mapped = model.level(level, Some(level.name())).unwrap_or_default().to_lowercase();
        if !matches!(mapped.as_str(), "minimal" | "low" | "medium" | "high" | "xhigh") {
            return Err(Fault::failed("unsupported Google thinking level"));
        }
        generation["thinking_level"] = mapped.into();
        generation["thinking_summaries"] = "auto".into();
    }
    let mut body = json!({"model":model.wire(),"stream":true,"store":false,"generation_config":generation,"input":steps});
    if !request.system.is_empty() {
        body["system_instruction"] = request.system.into();
    }
    if !request.tools.is_empty() {
        body["tools"] = request
            .tools
            .iter()
            .map(|t| {
                json!({"type":"function","name":t["name"],
            "description":t["description"],"parameters":t["parameters"]})
            })
            .collect();
    }
    Ok(body)
}

pub(super) fn event(draft: &mut Draft, v: &Value, sink: Sink<'_>) -> Outcome<()> {
    let index = || v["index"].as_u64().ok_or_else(|| Fault::failed("missing Google step index"));
    let step = &v["step"];
    let delta = &v["delta"];
    match v["event_type"].as_str() {
        Some("step.start") => {
            let i = index()?;
            match step["type"].as_str() {
                Some("thought") => {
                    draft.thinking(i, "", sink);
                    if let Some(sig) = step["signature"].as_str() {
                        draft.signatures.insert(i, sig.into());
                    }
                },
                Some("model_output") => {
                    draft.blocks.insert(i, Part::Text(String::new()));
                },
                Some("function_call") => {
                    draft.pending_calls.insert(i);
                    draft.call(
                        i,
                        step["id"].as_str().unwrap_or_default(),
                        step["name"].as_str().unwrap_or_default(),
                        "",
                        sink,
                    );
                },
                _ => (),
            }
        },
        Some("step.delta") => {
            let i = index()?;
            match (delta["type"].as_str(), draft.blocks.get(&i)) {
                (Some("text"), Some(Part::Text(_))) => {
                    draft.text(i, delta["text"].as_str().unwrap_or_default(), sink)
                },
                (Some("thought_summary"), Some(Part::Thinking { .. })) => {
                    draft.thinking(i, delta["content"]["text"].as_str().unwrap_or_default(), sink)
                },
                (Some("thought_signature"), Some(Part::Thinking { .. })) => draft
                    .signatures
                    .entry(i)
                    .or_default()
                    .push_str(delta["signature"].as_str().unwrap_or_default()),
                (Some("arguments_delta"), Some(Part::Call { .. }))
                    if draft.pending_calls.contains(&i) =>
                {
                    draft.call(i, "", "", delta["arguments"].as_str().unwrap_or_default(), sink)
                },
                _ => (),
            }
        },
        Some("step.stop") => {
            draft.pending_calls.remove(&index()?);
        },
        Some("interaction.completed") => {
            let result = &v["interaction"];
            let tokens = |key: &str| result["usage"][key].as_u64().unwrap_or_default();
            draft.usage = Usage {
                input: tokens("total_input_tokens").saturating_sub(tokens("total_cached_tokens")),
                output: tokens("total_output_tokens")
                    .saturating_add(tokens("total_thought_tokens")),
                cache_read: tokens("total_cached_tokens"),
                cache_write: 0,
            };
            draft.stop = Some(match result["status"].as_str() {
                Some("completed") => StopReason::End,
                Some("requires_action") => StopReason::Tools,
                Some("incomplete") => StopReason::Length,
                _ => return Err(Fault::failed("Google interaction failed")),
            });
            draft.done = true;
        },
        Some("error") => return Err(stream_fault(&v["error"])),
        _ => (),
    }
    Ok(())
}
