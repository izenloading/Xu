//! Bedrock ConverseStream uses AWS EventStream frames, not server-sent events.
use super::*;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;

pub(super) fn endpoint(url: &mut reqwest::Url, model: &Model) {
    let id = crate::config::aws::encode(model.wire());
    url.set_path(&format!("{}/model/{id}/converse-stream", url.path().trim_end_matches('/')));
}

fn content(blocks: &[Block], images: bool) -> Vec<Value> {
    let mut parts = Vec::new();
    for block in blocks {
        match block {
            Block::Text { text } if !text.trim().is_empty() => parts.push(json!({"text":text})),
            Block::Image { mime, data } => {
                let format = mime.strip_prefix("image/").unwrap_or_default();
                if images && matches!(format, "png" | "jpeg" | "webp" | "gif") {
                    parts.push(json!({"image":{"format":format,"source":{"bytes":data}}}));
                } else {
                    parts.push(json!({"text":NO_IMAGES}));
                }
            },
            _ => (),
        }
    }
    if parts.is_empty() {
        parts.push(json!({"text":"(empty)"}));
    }
    parts
}

fn reasoning(model: &Model, request: &Request<'_>, family: &str) -> Option<Value> {
    if model.thinking == ThinkingStyle::None {
        return None;
    }
    let level = request.thinking;
    let mapped = model.level(level, None);
    if !family.contains("claude") && !family.contains("gpt-") {
        return mapped.map(|v| json!({"reasoning_effort":v}));
    }
    if level == Thinking::Off {
        return None;
    }
    let simple = match level {
        Thinking::Minimal | Thinking::Low => "low",
        Thinking::Medium => "medium",
        _ => "high",
    };
    if family.contains("gpt-oss") {
        return Some(json!({"reasoning_effort":simple}));
    }
    if family.contains("gpt-") {
        return Some(json!({"reasoning":{"effort":mapped.as_deref().unwrap_or(simple)}}));
    }
    let adaptive = [
        "opus-4-6",
        "opus-4-7",
        "opus-4-8",
        "opus-5",
        "sonnet-4-6",
        "sonnet-5",
        "haiku-5",
        "fable-5",
    ]
    .iter()
    .any(|s| family.contains(s));
    let gov = model.base_url.contains("us-gov-");
    let mut extra = if adaptive {
        let effort = mapped.as_deref().unwrap_or(simple);
        let mut fields = json!({"thinking":{"type":"adaptive"},"output_config":{"effort":effort}});
        if !gov && !family.contains("-4-6") {
            fields["thinking"]["block_binding"] = json!({"prefix_mismatch_behavior":"drop_block"});
            fields["anthropic_beta"] = json!(["thinking-binding-controls-2026-08-01"]);
        }
        fields
    } else {
        let budget = compat::budget(level, request.max_output);
        if budget < 1024 {
            return None;
        }
        json!({"thinking":{"type":"enabled","budget_tokens":budget},"anthropic_beta":["interleaved-thinking-2025-05-14"]})
    };
    if !gov {
        extra["thinking"]["display"] = "summarized".into();
    }
    Some(extra)
}

pub(super) fn body(model: &Model, request: &Request<'_>) -> Value {
    let family = format!("{} {}", model.id, model.label.as_deref().unwrap_or_default())
        .to_lowercase()
        .replace(['.', '_', ':', ' '], "-");
    let mut messages: Vec<Value> = Vec::new();
    for group in request.messages.chunk_by(consecutive_results) {
        match &group[0] {
            Message::User { content: blocks } => {
                messages.push(json!({"role":"user","content":content(blocks,model.images)}))
            },
            Message::Assistant(reply) => {
                let mut parts = Vec::new();
                for (i, block) in reply.content.iter().enumerate() {
                    match block {
                        Block::Text { text } if !text.trim().is_empty() => {
                            parts.push(json!({"text":text}))
                        },
                        Block::ToolCall { id, name, arguments, .. } => {
                            parts.push(json!({"toolUse":{
                                "toolUseId":claude_id(id),"name":name,"input":arguments
                            }}))
                        },
                        Block::Thinking { text, opaque } if replays(reply, model, request) => {
                            if let Some(bytes) =
                                opaque.as_ref().and_then(|v| v.get("redactedContent"))
                            {
                                parts.push(json!({"reasoningContent":{"redactedContent":bytes}}));
                            } else if !text.trim().is_empty() {
                                let mut reason = json!({"text":text});
                                if family.contains("claude") {
                                    if let Some(signature) = reply.signatures.get(&i) {
                                        reason["signature"] = json!(signature);
                                    } else {
                                        parts.push(json!({"text":text}));
                                        continue;
                                    }
                                }
                                parts.push(json!({"reasoningContent":{"reasoningText":reason}}));
                            }
                        },
                        _ => (),
                    }
                }
                if !parts.is_empty() {
                    messages.push(json!({"role":"assistant","content":parts}));
                }
            },
            Message::ToolResult { .. } => {
                let mut results = Vec::new();
                let mut after = Vec::new();
                for result in group {
                    let Message::ToolResult { id, name, error, content: blocks, .. } = result
                    else {
                        continue;
                    };
                    let id = claude_id(id);
                    let blocks = super::super::images::result_blocks(
                        blocks,
                        &id,
                        name,
                        *error && model.images && family.contains("claude"),
                        &mut after,
                    );
                    results.push(
                        json!({"toolResult":{"toolUseId":id,"content":content(&blocks,model.images),
                        "status":if *error {"error"}else{"success"}}}),
                    );
                }
                if !after.is_empty() {
                    results.extend(content(&after, model.images));
                }
                messages.push(json!({"role":"user","content":results}));
            },
        }
    }
    let mut system = Vec::new();
    if !request.system.is_empty() {
        system.push(json!({"text":request.system}));
    }
    let cache = family.contains("claude")
        && ["-4-", "-5-", "claude-3-7-sonnet", "claude-3-5-haiku"]
            .iter()
            .any(|s| family.contains(s))
        || std::env::var("AWS_BEDROCK_FORCE_CACHE").as_deref() == Ok("1");
    if cache {
        let mut point = json!({"cachePoint":{"type":"default"}});
        if std::env::var("PI_CACHE_RETENTION").as_deref() == Ok("long") {
            point["cachePoint"]["ttl"] = "1h".into();
        }
        if !system.is_empty() {
            system.push(point.clone());
        }
        if let Some(parts) = messages
            .last_mut()
            .filter(|v| v["role"] == "user")
            .and_then(|v| v["content"].as_array_mut())
        {
            parts.push(point);
        }
    }
    let mut body = json!({"messages":messages,"inferenceConfig":{"maxTokens":request.max_output}});
    if !system.is_empty() {
        body["system"] = system.into();
    }
    if !request.tools.is_empty() {
        let tools: Vec<Value> = request
            .tools
            .iter()
            .map(|tool| {
                json!({"toolSpec":{"name":tool["name"],
            "description":tool["description"],"inputSchema":{"json":tool["parameters"]}}})
            })
            .collect();
        body["toolConfig"] = json!({"tools":tools});
    }
    if let Some(value) = reasoning(model, request, &family) {
        body["additionalModelRequestFields"] = value;
    }
    if let Some(t) = model.sampling.get("temperature") {
        body["inferenceConfig"]["temperature"] = t.clone();
    }
    body
}

pub(super) fn event(draft: &mut Draft, name: &str, v: &Value, sink: Sink<'_>) -> Outcome<()> {
    let index = || {
        v["contentBlockIndex"].as_u64().ok_or_else(|| Fault::failed("invalid Bedrock block index"))
    };
    match name {
        "contentBlockStart" if v["start"]["toolUse"].is_object() => {
            let i = index()?;
            let call = &v["start"]["toolUse"];
            draft.pending_calls.insert(i);
            draft.call(
                i,
                call["toolUseId"].as_str().unwrap_or_default(),
                call["name"].as_str().unwrap_or_default(),
                "",
                sink,
            );
        },
        "contentBlockDelta" => {
            let i = index()?;
            let delta = &v["delta"];
            if let Some(text) = delta["text"].as_str() {
                draft.text(i, text, sink);
            }
            if let Some(input) = delta["toolUse"]["input"].as_str() {
                if !draft.pending_calls.contains(&i) {
                    return Err(Fault::failed("Bedrock tool input without a start event"));
                }
                draft.call(i, "", "", input, sink);
            }
            let thinking = &delta["reasoningContent"];
            if thinking.is_object() {
                draft.thinking(i, thinking["text"].as_str().unwrap_or_default(), sink);
                if let Some(value) = thinking["signature"].as_str() {
                    draft.signatures.entry(i).or_default().push_str(value);
                }
                if let Some(value) = thinking["redactedContent"].as_str() {
                    let bytes = STANDARD
                        .decode(value)
                        .map_err(|_| Fault::failed("invalid redacted Bedrock content"))?;
                    draft.redacted.entry(i).or_default().extend(bytes);
                }
            }
        },
        "contentBlockStop" => {
            let i = index()?;
            draft.pending_calls.remove(&i);
            if let Some(bytes) = draft.redacted.remove(&i)
                && let Some(Part::Thinking { opaque, .. }) = draft.blocks.get_mut(&i)
            {
                *opaque = Some(json!({"redactedContent":STANDARD.encode(bytes)}));
            }
        },
        "messageStop" => {
            draft.stop = Some(match v["stopReason"].as_str() {
                Some("end_turn" | "stop_sequence") => StopReason::End,
                Some("tool_use") => StopReason::Tools,
                Some("max_tokens" | "model_context_window_exceeded") => StopReason::Length,
                Some("guardrail_intervened" | "content_filtered") => StopReason::Refusal,
                _ => return Err(Fault::failed("unrecognized Bedrock stop reason")),
            });
            draft.done = true;
        },
        "metadata" => {
            let count = |key: &str| v["usage"][key].as_u64().unwrap_or(0);
            draft.usage = Usage {
                input: count("inputTokens"),
                output: count("outputTokens"),
                cache_read: count("cacheReadInputTokens"),
                cache_write: count("cacheWriteInputTokens"),
            };
        },
        "messageStart" | "contentBlockStart" => (),
        _ if name.ends_with("Exception") || name == "error" => {
            if name == "validationException" {
                return Err(http_fault(400, &v.to_string(), None));
            }
            return Err(stream_fault(&json!({"type":name,"message":v["message"]})));
        },
        _ => (),
    }
    Ok(())
}

/// Validate both checksums and all lengths before passing a frame to a tool-call parser.
#[derive(Default)]
pub(super) struct Frames(Vec<u8>);

fn invalid_frame() -> Fault {
    Fault::Transient { message: "invalid Bedrock event stream".into(), after: None }
}

fn header_name(mut headers: &[u8]) -> Outcome<&str> {
    let mut event = None;
    while !headers.is_empty() {
        let length = headers[0] as usize;
        let (key, rest) = headers[1..].split_at_checked(length).ok_or_else(invalid_frame)?;
        let (&kind, mut rest) = rest.split_first().ok_or_else(invalid_frame)?;
        let size = match kind {
            0 | 1 => 0,
            2 => 1,
            3 => 2,
            4 => 4,
            5 | 8 => 8,
            9 => 16,
            6 | 7 => {
                let (bytes, tail) = rest.split_first_chunk::<2>().ok_or_else(invalid_frame)?;
                rest = tail;
                u16::from_be_bytes(*bytes) as usize
            },
            _ => return Err(invalid_frame()),
        };
        let (value, tail) = rest.split_at_checked(size).ok_or_else(invalid_frame)?;
        if kind == 7 && matches!(key, b":event-type" | b":exception-type" | b":error-code") {
            event = Some(std::str::from_utf8(value).map_err(|_| invalid_frame())?);
        }
        headers = tail;
    }
    event.ok_or_else(invalid_frame)
}

impl Frames {
    pub(super) fn feed(
        &mut self,
        chunk: &[u8],
        each: &mut impl FnMut(&str, &str) -> Outcome<()>,
    ) -> Outcome<()> {
        self.0.extend_from_slice(chunk);
        let mut rest = self.0.as_slice();
        while rest.len() >= 12 {
            let number = |start| u32::from_be_bytes(rest[start..start + 4].try_into().unwrap());
            let total = number(0) as usize;
            let headers = number(4) as usize;
            if !(16..=MAX_REPLY).contains(&total)
                || headers > total - 16
                || crc32fast::hash(&rest[..8]) != number(8)
            {
                return Err(invalid_frame());
            }
            if rest.len() < total {
                break;
            }
            if crc32fast::hash(&rest[..total - 4]) != number(total - 4) {
                return Err(invalid_frame());
            }
            let name = header_name(&rest[12..12 + headers])?;
            let payload =
                std::str::from_utf8(&rest[12 + headers..total - 4]).map_err(|_| invalid_frame())?;
            each(name, payload)?;
            rest = &rest[total..];
        }
        self.0.drain(..self.0.len() - rest.len());
        Ok(())
    }

    pub(super) fn finish(self) -> Outcome<()> {
        if self.0.is_empty() { Ok(()) } else { Err(invalid_frame()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_checksums_and_truncation_never_emit_an_event() {
        let mut frame = vec![0, 0, 0, 18, 0, 0, 0, 0];
        frame.extend(crc32fast::hash(&frame).to_be_bytes());
        frame.extend(b"{}");
        frame.extend((crc32fast::hash(&frame) ^ 1).to_be_bytes());
        let mut frames = Frames::default();
        for byte in &frame[..17] {
            frames.feed(&[*byte], &mut |_, _| panic!("invalid frame")).unwrap();
        }
        assert!(frames.finish().is_err());
        assert!(Frames::default().feed(&frame, &mut |_, _| panic!("invalid frame")).is_err());
        frame[8] ^= 1;
        assert!(
            Frames::default().feed(&frame[..12], &mut |_, _| panic!("invalid prelude")).is_err()
        );
    }
}
