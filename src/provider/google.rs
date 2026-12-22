//! Gemini GenerateContent, including signed tool calls and parallel function responses.

use reqwest::Url;
use serde_json::{Value, json};

use super::{
    Api, Block, Draft, Fault, Message, Model, NO_IMAGES, Outcome, Part, Request, Sink, StopReason,
    Thinking, ThinkingStyle, Usage, claude_id, replays, stream_fault, text_of,
};

pub(super) fn endpoint(url: &mut Url, model: &Model) -> Outcome<()> {
    let vertex = model.api == Api::GoogleVertex;
    let append_version =
        vertex && !url.path().split('/').any(|s| matches!(s, "v1" | "v1beta" | "v1beta1"));
    let id = model.id.strip_prefix("models/").unwrap_or(&model.id);
    let mut segments = url.path_segments_mut().map_err(|_| Fault::failed("invalid Google URL"))?;
    segments.pop_if_empty();
    if append_version {
        segments.push("v1");
    }
    if vertex {
        segments.extend(["publishers", "google"]);
    }
    segments.push("models").push(&format!("{id}:streamGenerateContent"));
    drop(segments);
    url.query_pairs_mut().append_pair("alt", "sse");
    Ok(())
}

fn to_part(block: &Block, images: bool) -> Option<Value> {
    match block {
        Block::Text { text } => Some(json!({"text":text})),
        Block::Image { mime, data } if images => {
            Some(json!({"inlineData":{"mimeType":mime,"data":data}}))
        },
        Block::Image { .. } => Some(json!({"text":NO_IMAGES})),
        _ => None,
    }
}

fn history(model: &Model, request: &Request<'_>, major: Option<u32>) -> Vec<Value> {
    let ids = major.is_some_and(|v| v >= 3)
        || model.id.starts_with("claude-")
        || model.id.starts_with("gpt-oss-");
    let nested_images = major.is_none_or(|v| v >= 3);
    let mut contents: Vec<Value> = Vec::new();
    for message in request.messages {
        match message {
            Message::User { content } => {
                let parts: Vec<_> =
                    content.iter().filter_map(|b| to_part(b, model.images)).collect();
                contents.push(json!({"role":"user","parts":parts}));
            },
            Message::Assistant(reply) => {
                let keep = replays(reply, model, request);
                let mut parts = Vec::new();
                for (i, block) in reply.content.iter().enumerate() {
                    let mut part = match block {
                        Block::Thinking { text, .. } if keep => json!({"thought":true,"text":text}),
                        Block::ToolCall { id, name, arguments, .. } => {
                            let mut call = json!({"name":name,"args":arguments});
                            if ids {
                                call["id"] = claude_id(id).into();
                            }
                            json!({"functionCall":call})
                        },
                        Block::Text { text } => json!({"text":text}),
                        _ => continue,
                    };
                    if keep && let Some(signature) = reply.signatures.get(&i) {
                        part["thoughtSignature"] = signature.clone().into();
                    }
                    parts.push(part);
                }
                if !parts.is_empty() {
                    contents.push(json!({"role":"model","parts":parts}));
                }
            },
            Message::ToolResult { id, name, error, content, .. } => {
                let images: Vec<_> = content
                    .iter()
                    .filter(|b| matches!(b, Block::Image { .. }) && model.images)
                    .filter_map(|b| to_part(b, true))
                    .collect();
                let mut text = text_of(content);
                if text.trim().is_empty() && !images.is_empty() {
                    text = "(see attached image)".into();
                }
                let mut response = json!({"name":name,"response":{}});
                response["response"][if *error { "error" } else { "output" }] = text.into();
                if ids {
                    response["id"] = claude_id(id).into();
                }
                if nested_images && !images.is_empty() {
                    response["parts"] = json!(images);
                }
                let part = json!({"functionResponse":response});
                if let Some(last) =
                    contents.last_mut().filter(|v| v["parts"][0]["functionResponse"].is_object())
                    && let Some(parts) = last["parts"].as_array_mut()
                {
                    parts.push(part);
                } else {
                    contents.push(json!({"role":"user","parts":[part]}));
                }
                if !nested_images && !images.is_empty() {
                    let mut parts = vec![json!({"text":"Tool result image:"})];
                    parts.extend(images);
                    contents.push(json!({"role":"user","parts":parts}));
                }
            },
        }
    }
    contents
}

// Google accepts enum but ignores const. Property names, including "const", are data.
fn schema(mut node: Value, names: bool) -> Value {
    if let Some(fields) = node.as_object_mut() {
        if !names && let Some(value) = fields.remove("const") {
            fields.entry("enum").or_insert(json!([value]));
        }
        for (key, value) in fields {
            let map = matches!(
                key.as_str(),
                "properties" | "patternProperties" | "$defs" | "definitions" | "dependentSchemas"
            );
            if names
                || map
                || matches!(
                    key.as_str(),
                    "items"
                        | "allOf"
                        | "anyOf"
                        | "oneOf"
                        | "additionalProperties"
                        | "not"
                        | "if"
                        | "then"
                        | "else"
                )
            {
                *value = schema(value.take(), !names && map);
            }
        }
    } else if let Some(items) = node.as_array_mut() {
        for item in items {
            *item = schema(item.take(), false);
        }
    }
    node
}

pub(super) fn body(model: &Model, request: &Request<'_>) -> Outcome<Value> {
    let id = model.id.to_lowercase();
    let major = id.split_once("gemini-").and_then(|(_, s)| {
        s.trim_start_matches("live-").split(['.', '-']).next()?.parse::<u32>().ok()
    });
    let modern = major.is_some_and(|v| v >= 3);
    let mut body = json!({"contents":history(model,request,major),
        "generationConfig":{"maxOutputTokens":request.max_output}});
    if !request.system.is_empty() {
        body["systemInstruction"] = json!({"role":"user","parts":[{"text":request.system}]});
    }
    if !request.tools.is_empty() {
        let declarations:Vec<Value>=request.tools.iter().map(|tool|json!({"name":tool["name"],
            "description":tool["description"],"parametersJsonSchema":schema(tool["parameters"].clone(),false)})).collect();
        body["tools"] = json!([{"functionDeclarations":declarations}]);
        if model.supports("supportsStrictMode", modern)
            && request.tools.iter().all(|t| t["strict"] == true)
        {
            body["toolConfig"] = json!({"functionCallingConfig":{"mode":"VALIDATED"}});
        }
    }
    if model.thinking != ThinkingStyle::None {
        let level = request.thinking;
        let mapped = model.level(level, Some(level.name())).unwrap_or_default().to_lowercase();
        let config = if level == Thinking::Off {
            json!({"thinkingBudget":0})
        } else if modern
            || id.contains("gemma-4")
            || id.contains("gemma4")
            || id.starts_with("gemini-flash") && id.ends_with("-latest")
        {
            if !matches!(mapped.as_str(), "minimal" | "low" | "medium" | "high" | "xhigh") {
                return Err(Fault::failed("unsupported Google thinking level"));
            }
            json!({"includeThoughts":true,"thinkingLevel":mapped.to_uppercase()})
        } else {
            let budget = match mapped.as_str() {
                _ if !id.contains("2.5-") => -1,
                "minimal" if id.contains("flash-lite") => 512,
                "minimal" => 128,
                "low" => 2048,
                "medium" => 8192,
                _ if id.contains("2.5-pro") => 32768,
                _ => 24576,
            };
            json!({"includeThoughts":true,"thinkingBudget":budget})
        };
        body["generationConfig"]["thinkingConfig"] = config;
    }
    Ok(body)
}

pub(super) fn event(draft: &mut Draft, value: &Value, sink: Sink<'_>) -> Outcome<()> {
    if value["error"].is_object() {
        return Err(stream_fault(&value["error"]));
    }
    let candidate = &value["candidates"][0];
    for part in candidate["content"]["parts"].as_array().into_iter().flatten() {
        let call = &part["functionCall"];
        let thought = part["thought"] == true;
        let signature = part["thoughtSignature"].as_str().filter(|s| !s.is_empty());
        let mut index = draft.blocks.len() as u64;
        if call.is_object() {
            let id = call["id"].as_str().unwrap_or_default();
            let duplicate =
                draft.blocks.values().any(|b| matches!(b,Part::Call{id:prior,..} if prior==id));
            let args = &call["args"];
            draft.call(
                index,
                if duplicate { "" } else { id },
                call["name"].as_str().unwrap_or_default(),
                &if args.is_null() { "{}".into() } else { args.to_string() },
                sink,
            );
        } else if let Some(text) = part["text"].as_str() {
            if matches!(
                (thought, draft.blocks.values().next_back()),
                (true, Some(Part::Thinking { .. })) | (false, Some(Part::Text(_)))
            ) {
                index -= 1;
            }
            if thought {
                draft.thinking(index, text, sink);
            } else if text.is_empty() && signature.is_some() {
                draft.blocks.entry(index).or_insert_with(|| Part::Text(String::new()));
            } else {
                draft.text(index, text, sink);
            }
        } else if signature.is_some() && index > 0 {
            index -= 1;
        }
        if let Some(s) = signature {
            draft.signatures.insert(index, s.into());
        }
    }
    let usage = &value["usageMetadata"];
    if usage.is_object() {
        let n = |key: &str| usage[key].as_u64().unwrap_or_default();
        let cached = n("cachedContentTokenCount");
        draft.usage = Usage {
            input: n("promptTokenCount").saturating_sub(cached),
            output: n("candidatesTokenCount").saturating_add(n("thoughtsTokenCount")),
            cache_read: cached,
            cache_write: 0,
        };
    }
    if let Some(reason) =
        candidate["finishReason"].as_str().or(value["promptFeedback"]["blockReason"].as_str())
    {
        draft.stop = Some(match reason {
            "STOP" => StopReason::End,
            "MAX_TOKENS" | "CONTINUATION" => StopReason::Length,
            "SAFETY" | "RECITATION" | "BLOCKLIST" | "PROHIBITED_CONTENT" | "SPII"
            | "IMAGE_SAFETY" => StopReason::Refusal,
            _ => return Err(Fault::failed(format!("Google stopped generation: {reason}"))),
        });
        draft.done = true;
    }
    Ok(())
}
