//! Radius and other gateways speaking pi's transcript and assistant-event protocol.
use super::*;

fn content(blocks: &[Block]) -> Vec<Value> {
    blocks
        .iter()
        .filter_map(|b| match b {
            Block::Text { text } => Some(json!({"type":"text","text":text})),
            Block::Image { mime, data } => {
                Some(json!({"type":"image","mimeType":mime,"data":data}))
            },
            _ => None,
        })
        .collect()
}

fn assistant(reply: &Assistant, model: &Model, request: &Request<'_>) -> Value {
    let replay = replays(reply, model, request);
    let mut parts = Vec::new();
    for (i, block) in reply.content.iter().enumerate() {
        let (mut part, signature) = match block {
            Block::Text { text } => (json!({"type":"text","text":text}), "textSignature"),
            Block::ToolCall { id, name, arguments, .. } => (
                json!({"type":"toolCall","id":id,"name":name,"arguments":arguments}),
                "thoughtSignature",
            ),
            Block::Thinking { text, opaque } if replay => {
                let mut thought = json!({"type":"thinking","thinking":text});
                if opaque.as_ref().is_some_and(|v| v["redacted"] == true) {
                    thought["redacted"] = true.into();
                }
                (thought, "thinkingSignature")
            },
            _ => continue,
        };
        if replay && let Some(value) = reply.signatures.get(&i) {
            part[signature] = json!(value);
        }
        parts.push(part);
    }
    let (provider, id) = reply.model.split_once('/').unwrap_or(("", &reply.model));
    let u = reply.usage;
    let reason = match reply.stop {
        StopReason::End => "stop",
        StopReason::Tools => "toolUse",
        StopReason::Length => "length",
        StopReason::Aborted => "aborted",
        _ => "error",
    };
    json!({"role":"assistant","content":parts,"model":id,"provider":provider,
        "api":reply.api.unwrap_or(Api::PiMessages),
        "stopReason":reason,"timestamp":0,"usage":{"input":u.input,"output":u.output,"cacheRead":u.cache_read,
        "cacheWrite":u.cache_write,"totalTokens":u.context(),"cost":{"input":0,"output":0,"cacheRead":0,
        "cacheWrite":0,"total":reply.cost.unwrap_or_default()}}})
}

pub(super) fn body(model: &Model, request: &Request<'_>) -> Value {
    let mut system = json!({"role":"system","content":request.system,"timestamp":0});
    if !request.tools.is_empty() {
        system["toolsAdded"] = json!(request.tools);
    }
    let mut messages = vec![system];
    for message in request.messages {
        let wire = match message {
            Message::User { content: blocks } => {
                let parts = match blocks.as_slice() {
                    [Block::Text { text }] => json!(text),
                    _ => json!(content(blocks)),
                };
                json!({"role":"user","content":parts,"timestamp":0})
            },
            Message::ToolResult { id, name, content: blocks, error, .. } => {
                json!({"role":"toolResult","toolCallId":id,"toolName":name,
                "content":content(blocks),"isError":error,"timestamp":0})
            },
            Message::Assistant(reply) => assistant(reply, model, request),
        };
        messages.push(wire);
    }
    let mut options = json!({"sessionId":request.session});
    if request.max_output < model.max_output {
        options["maxTokens"] = request.max_output.into();
    }
    if std::env::var("PI_CACHE_RETENTION").as_deref() == Ok("long") {
        options["cacheRetention"] = "long".into();
    }
    if request.thinking != Thinking::Off {
        options["reasoning"] = request.thinking.name().into();
    }
    if let Some(temperature) = model.sampling.get("temperature") {
        options["temperature"] = temperature.clone();
    }
    json!({"model":model.wire(),"context":{"messages":messages},"options":options})
}

pub(super) fn event(draft: &mut Draft, v: &Value, sink: Sink<'_>) -> Outcome<()> {
    let kind = v["type"].as_str().unwrap_or_default();
    match kind {
        "start" => return Ok(()),
        "done" => {
            draft.stop = Some(match v["reason"].as_str() {
                Some("toolUse") => StopReason::Tools,
                Some("length") => StopReason::Length,
                Some("stop") => StopReason::End,
                _ => return Err(Fault::failed("unknown pi-messages stop reason")),
            });
            let count = |key: &str| v["usage"][key].as_u64().unwrap_or_default();
            draft.usage = Usage {
                input: count("input"),
                output: count("output"),
                cache_read: count("cacheRead"),
                cache_write: count("cacheWrite"),
            };
            draft.done = true;
            return Ok(());
        },
        "error" if v["reason"] == "aborted" => return Err(Fault::Aborted),
        "error" => return Err(stream_fault(&json!({"message":v["errorMessage"]}))),
        _ => {},
    }
    let invalid = || Fault::failed("malformed pi-messages event");
    let i = v["contentIndex"].as_u64().ok_or_else(invalid)?;
    if kind.ends_with("_start") {
        if i != draft.blocks.len() as u64 {
            return Err(invalid());
        }
    } else if !draft.blocks.contains_key(&i) {
        return Err(invalid());
    }
    let delta = v["delta"].as_str().unwrap_or_default();
    match kind {
        "text_start" => {
            draft.blocks.insert(i, Part::Text(String::new()));
        },
        "text_delta" => draft.text(i, delta, sink),
        "thinking_start" => draft.thinking(i, "", sink),
        "thinking_delta" => draft.thinking(i, delta, sink),
        "text_end" | "thinking_end" => {
            let full = v["content"].as_str().ok_or_else(invalid)?;
            let text = match draft.blocks.get_mut(&i) {
                Some(Part::Text(s)) if kind == "text_end" => s,
                Some(Part::Thinking { text, opaque }) if kind == "thinking_end" => {
                    if v["redacted"] == true {
                        *opaque = Some(json!({"redacted":true}));
                    }
                    text
                },
                _ => return Err(invalid()),
            };
            if let Some(more) = full.strip_prefix(text.as_str()).filter(|s| !s.is_empty()) {
                sink(if kind == "text_end" {
                    Delta::Text(more.into())
                } else {
                    Delta::Thinking(more.into())
                });
            }
            *text = full.into();
            if let Some(signature) = v["contentSignature"].as_str() {
                draft.signatures.insert(i, signature.into());
            }
        },
        "toolcall_start" => {
            draft.pending_calls.insert(i);
            draft.call(
                i,
                v["id"].as_str().ok_or_else(invalid)?,
                v["toolName"].as_str().ok_or_else(invalid)?,
                "",
                sink,
            );
        },
        "toolcall_delta" => draft.call(i, "", "", delta, sink),
        "toolcall_end" => {
            if !draft.pending_calls.remove(&i) {
                return Err(invalid());
            }
            let call = &v["toolCall"];
            let Some(Part::Call { id, name, arguments }) = draft.blocks.get_mut(&i) else {
                return Err(invalid());
            };
            if call["id"] != *id || call["name"] != *name {
                return Err(invalid());
            }
            if let Some(raw) = call["invalidArguments"].as_str() {
                *arguments = raw.into();
            } else if let Some(value) = call.get("arguments") {
                *arguments = value.to_string();
            }
            if let Some(signature) = call["thoughtSignature"].as_str() {
                draft.signatures.insert(i, signature.into());
            }
        },
        _ => return Err(invalid()),
    }
    Ok(())
}
