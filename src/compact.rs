//! Replace old messages with a structured summary written by the model.

use super::message::{Block, Message, text_of};
use super::session::Context;

pub const SYSTEM: &str = "You summarize coding sessions so that another assistant can continue \
                          them. Do not continue the conversation and do not answer questions in \
                          it. Output only the summary.";

const FORMAT: &str = "Use exactly this format:

## Goal
What the user wants. List several goals if there are several.

## Constraints & Preferences
Requirements and preferences that the user stated, or \"(none)\".

## Progress
### Done
- [x] Finished work, with file paths
### In Progress
- [ ] Current work
### Blocked
- Open problems, if any

## Key Decisions
- **Decision**: short reason

## Next Steps
1. What to do next, in order

## Critical Context
- Data, names, error messages and test results needed to continue, or \"(none)\"

Keep each section short. Copy file paths, function names, commands and error messages exactly.";

/// Rough token count. Other scripts take about one token per character.
pub fn estimate(message: &Message) -> u64 {
    message.content().iter().map(tokens).sum::<u64>() + 4
}

pub fn text_tokens(text: &str) -> u64 {
    let wide = text.chars().filter(|c| !c.is_ascii()).count() as u64;
    let plain = text.bytes().filter(u8::is_ascii).count() as u64;
    plain.div_ceil(4) + wide
}

fn tokens(block: &Block) -> u64 {
    match block {
        Block::Text { text } => text_tokens(text),
        Block::Thinking { text, .. } => text_tokens(text),
        Block::Image { .. } => 1600,
        Block::ToolCall { name, arguments, .. } => {
            text_tokens(name) + text_tokens(&arguments.to_string())
        },
    }
}

/// Size of the next request. The last reply under the same prefix reports an exact base.
pub fn context_tokens(messages: &[Message], prefix: &str, overhead: u64) -> u64 {
    let known = messages.iter().enumerate().rev().find_map(|(i, m)| match m {
        Message::Assistant(reply) if reply.prefix == prefix && reply.usage.context() > 0 => {
            Some((i + 1, reply.usage.context()))
        },
        _ => None,
    });
    let (start, base) = known.unwrap_or((0, overhead));
    base + messages[start..].iter().map(estimate).sum::<u64>()
}

/// First message to keep. A result always stays with its call.
pub fn cut(context: &Context, keep: u64) -> Option<usize> {
    let messages = &context.messages;
    let first = usize::from(context.summary.is_some());
    let mut total = 0;
    let mut at = messages.len();
    for (i, message) in messages.iter().enumerate().skip(first).rev() {
        total += estimate(message);
        // Something is kept already and this message would exceed the target.
        if total > keep && at < messages.len() {
            break;
        }
        if !matches!(message, Message::ToolResult { .. }) {
            at = i;
        }
    }
    (at > first && at < messages.len()).then_some(at)
}

fn clip(text: &str, max: usize) -> String {
    let count = text.chars().count();
    if count <= max {
        return text.into();
    }
    let head: String = text.chars().take(max).collect();
    format!("{head}\n[... {} more characters]", count - max)
}

fn transcript(messages: &[Message]) -> String {
    let mut parts = Vec::new();
    for message in messages {
        match message {
            Message::User { content } => parts.push(format!("[User]: {}", text_of(content))),
            Message::Assistant(reply) => {
                for block in &reply.content {
                    match block {
                        Block::Text { text } => parts.push(format!("[Assistant]: {text}")),
                        Block::Thinking { text, .. } if !text.is_empty() => {
                            parts.push(format!("[Assistant thinking]: {}", clip(text, 2000)));
                        },
                        Block::ToolCall { name, arguments, .. } => parts.push(format!(
                            "[Assistant tool call]: {name}({})",
                            clip(&arguments.to_string(), 2000)
                        )),
                        _ => (),
                    }
                }
            },
            Message::ToolResult { name, content, error, .. } => parts.push(format!(
                "[Tool result{} from {name}]: {}",
                if *error { " (error)" } else { "" },
                clip(&text_of(content), 2000)
            )),
        }
    }
    parts.join("\n\n")
}

/// Paths from the calls that are about to disappear, carried on from summary to summary.
fn files(messages: &[Message], previous: Option<&str>) -> String {
    let mut lists: [Vec<String>; 2] = Default::default();
    let tags = ["read-files", "modified-files"];
    for (list, tag) in lists.iter_mut().zip(tags) {
        let found = previous
            .and_then(|text| text.split_once(&format!("<{tag}>\n")))
            .and_then(|(_, rest)| rest.split_once(&format!("\n</{tag}>")));
        if let Some((names, _)) = found {
            list.extend(names.lines().map(str::to_owned));
        }
    }
    // Proposals can be refused, interrupted, or fail. Only a matching successful
    // result is evidence of an operation, including when a provider reuses IDs.
    let mut pending = std::collections::HashMap::new();
    for message in messages {
        match message {
            Message::Assistant(reply) => {
                pending.clear();
                for (id, name, args, invalid) in reply.calls() {
                    if invalid.is_none()
                        && let Some(path) = args["path"].as_str()
                    {
                        pending.insert(id, (name, path));
                    }
                }
            },
            Message::User { .. } => pending.clear(),
            Message::ToolResult { id, name, error, .. } => {
                let Some((tool, path)) = pending.remove(id.as_str()) else { continue };
                if *error || name != tool {
                    continue;
                }
                let list = match tool {
                    "read" => &mut lists[0],
                    "edit" | "write" => &mut lists[1],
                    _ => continue,
                };
                if !list.iter().any(|known| known == path) {
                    list.push(path.into());
                }
            },
        }
    }
    let [mut read, changed] = lists;
    read.retain(|path| !changed.contains(path));
    let mut out = String::new();
    for (list, tag) in [&read, &changed].into_iter().zip(tags) {
        if !list.is_empty() {
            let tail = &list[list.len().saturating_sub(100)..];
            out.push_str(&format!("\n\n<{tag}>\n{}\n</{tag}>", tail.join("\n")));
        }
    }
    out
}

pub struct Job {
    pub prompt: String,
    pub files: String,
}

/// `room` is the number of tokens that the summary request may use for the transcript.
pub fn job(context: &Context, cut: usize, instructions: &str, room: u64) -> Job {
    let first = usize::from(context.summary.is_some());
    let old = &context.messages[first..cut];
    let mut text = transcript(old);
    let size = text_tokens(&text);
    if size > room {
        // The end matters most. Earlier parts are usually in the previous summary.
        let share = room as f64 / size as f64 * 0.95;
        let total = text.chars().count();
        let skip = total - (total as f64 * share) as usize;
        let tail: String = text.chars().skip(skip).collect();
        text = format!("[... the first {skip} characters are missing]\n{tail}");
    }
    let mut prompt = format!("<conversation>\n{text}\n</conversation>\n\n");
    match &context.summary {
        Some(summary) => prompt.push_str(&format!(
            "<previous-summary>\n{summary}\n</previous-summary>\n\nThe conversation above follows \
             the previous summary. Update that summary. Keep what is still true, add new progress \
             and decisions, move finished work to Done, and rewrite Next Steps.\n\n"
        )),
        None => prompt.push_str("Summarize the conversation above.\n\n"),
    }
    prompt.push_str(FORMAT);
    if !instructions.trim().is_empty() {
        prompt.push_str(&format!("\n\nThe user asks you to focus on: {}", instructions.trim()));
    }
    Job { prompt, files: files(old, context.summary.as_deref()) }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;
    use crate::message::{Assistant, StopReason, Usage};

    fn call(id: &str, tool: &str, path: &str) -> Message {
        Message::Assistant(Assistant {
            signatures: Default::default(),
            api: None,
            provider_thinking_level: None,
            content: vec![Block::ToolCall {
                id: id.into(),
                name: tool.into(),
                arguments: json!({"path":path}),
                invalid: None,
            }],
            model: "m".into(),
            usage: Usage::default(),
            stop: StopReason::Tools,
            error: None,
            prefix: String::new(),
            cost: None,
        })
    }

    fn result(id: &str, tool: &str) -> Message {
        Message::ToolResult {
            id: id.into(),
            name: tool.into(),
            content: vec![Block::text("x".repeat(4000))],
            error: false,
            details: Value::Null,
        }
    }

    #[test]
    fn never_separates_a_result_from_its_call() {
        let mut context = Context {
            messages: vec![
                Message::user("go"),
                call("1", "read", "a"),
                result("1", "read"),
                call("2", "edit", "a"),
                result("2", "edit"),
            ],
            sources: Vec::new(),
            epoch: String::new(),
            summary: None,
        };
        // One result alone is larger than the target, so its call comes along.
        assert_eq!(cut(&context, 500), Some(3));
        assert_eq!(cut(&context, 1500), Some(3));
        assert_eq!(cut(&context, 100_000), None);
        context.messages.push(Message::user("last"));
        assert_eq!(cut(&context, 500), Some(5));
        context.summary = Some("old\n\n<read-files>\nz\n</read-files>".into());
        let job = job(&context, 5, "tests", 100_000);
        assert!(job.prompt.contains("<previous-summary>") && job.prompt.contains("tests"));
        assert!(
            job.files.contains("<read-files>\nz\n") && job.files.contains("<modified-files>\na")
        );
    }

    #[test]
    fn rejected_failed_or_interrupted_calls_do_not_enter_file_lists() {
        let mut rejected = result("1", "write");
        if let Message::ToolResult { error, .. } = &mut rejected {
            *error = true;
        }
        let messages = [
            call("1", "write", "denied"),
            rejected,
            call("2", "edit", "unfinished"),
            call("3", "read", "seen"),
            result("3", "read"),
            call("4", "write", "changed"),
            result("4", "write"),
        ];
        assert_eq!(
            files(&messages, None),
            "\n\n<read-files>\nseen\n</read-files>\n\n<modified-files>\nchanged\n</modified-files>"
        );
    }

    #[test]
    fn an_exact_base_replaces_the_estimate() {
        let mut reply = call("1", "read", "a");
        if let Message::Assistant(reply) = &mut reply {
            reply.usage = Usage { input: 1000, output: 10, ..Default::default() };
            reply.prefix = "p".into();
        }
        let messages = [Message::user("go"), reply, Message::user("1234")];
        assert_eq!(context_tokens(&messages, "p", 50), 1015);
        assert!(context_tokens(&messages, "q", 50) < 100);
        assert_eq!(text_tokens("中文ab"), 3);
    }
}
