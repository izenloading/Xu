//! Streaming interface of `xu`.

mod editor;
mod screen;

use std::io::{self, Write as _};
use std::time::{Duration, Instant};

use crossterm::event::{self, Event as Input, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use xu_code::agent::{Agent, Control, Decision, Event, Status};
use xu_code::auth::oauth::{Method, Prompt};
use xu_code::config::{Approve, Thinking, save_defaults};
use xu_code::message::{Block, Fault, Message, Outcome, text_of};
use xu_code::session::{Kind, list};
use xu_code::{auth, export, rpc, tools};

use self::editor::Editor;
use self::screen::{Frame, Row, Screen, Tone, wrap};

/// Body lines of a tool that stay visible unless expanded.
const FOLDED: usize = 8;

enum Body {
    Text(Tone, String),
    /// Model text, with simple Markdown coloring.
    Answer(String),
    Thinking(String),
    /// What a call will do, always in full.
    Preview {
        text: String,
        diff: bool,
    },
    Tool {
        id: String,
        head: String,
        text: String,
        diff: bool,
        done: Option<bool>,
    },
}

struct Item {
    body: Body,
    /// Wrapped rows for one width.
    rows: Vec<Row>,
    width: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pick {
    Model,
    Session,
    /// Go back within this session.
    Tree,
    Fork,
    /// Replace the word before the cursor.
    Word,
    Login,
    LoginMethod,
    Logout,
}

struct Picker {
    pick: Pick,
    title: String,
    choices: Vec<(String, String)>,
    filter: String,
    at: usize,
}

impl Picker {
    fn visible(&self) -> Vec<&(String, String)> {
        let filter = self.filter.to_lowercase();
        self.choices.iter().filter(|(label, _)| label.to_lowercase().contains(&filter)).collect()
    }
}

struct Waiting {
    id: String,
    tool: String,
    /// An answer typed before the request was on screen can't refer to it.
    drawn: bool,
}

enum Action {
    Submit(String),
    FollowUp(String),
    Abort,
    Quit,
    Answer(String, Decision),
    Picked(Pick, String),
    CycleThinking,
    CycleModel(bool),
    /// A field entered during sign-in.
    Login(String),
}

#[derive(Default)]
struct View {
    items: Vec<Item>,
    editor: Editor,
    notice: String,
    picker: Option<Picker>,
    waiting: Vec<Waiting>,
    offset: usize,
    viewport: usize,
    total: usize,
    expanded: bool,
    hide_thinking: bool,
    busy: Option<Instant>,
    activity: String,
    title: String,
    status: String,
    queued: usize,
    /// Messages that the last prompt handed back.
    unsent: Vec<String>,
    commands: Vec<String>,
    cwd: std::path::PathBuf,
    dirty: bool,
    /// The login field being typed. The editor shows dots meanwhile.
    secret: Option<String>,
    signing_in: bool,
    login_url: Option<String>,
}

const COMMANDS: &[(&str, &str)] = &[
    ("/model", "切换模型，可带名称"),
    ("/thinking", "思考强度 off … max"),
    ("/approve", "审批方式 ask、edits 或 all"),
    ("/new", "新会话"),
    ("/resume", "打开本工作区的会话"),
    ("/tree", "回到某条消息之前，原分支保留"),
    ("/fork", "从某条消息之前复制成新会话"),
    ("/clone", "把当前分支复制成新会话"),
    ("/name", "命名会话"),
    ("/login", "登录订阅账号或保存 API 密钥，可带服务商名称"),
    ("/logout", "注销订阅账号或删除密钥，可带服务商名称"),
    ("/compact", "压缩上下文，可附重点"),
    ("/copy", "复制最后的回答"),
    ("/export", "导出为 .html 或 .jsonl"),
    ("/session", "用量与费用"),
    ("/default", "把当前模型和思考强度设为默认"),
    ("/reload", "重新读取模型、规则与技能"),
    ("/help", "帮助"),
    ("/quit", "退出"),
];

pub fn headline(tool: &str, args: &Value) -> String {
    let text = |key: &str| args[key].as_str().unwrap_or_default();
    let detail = match tool {
        "bash" => {
            let command = text("command");
            let mut lines = command.lines();
            let first = lines.next().unwrap_or_default().to_owned();
            if lines.next().is_some() { format!("{first} …") } else { first }
        },
        "read" => match (&args["offset"], &args["limit"]) {
            (Value::Null, Value::Null) => text("path").to_owned(),
            (offset, limit) => format!("{} ({offset}, {limit})", text("path")),
        },
        "edit" | "write" | "ls" => text("path").to_owned(),
        "grep" | "find" => format!("{} {}", text("pattern"), text("path")),
        _ => {
            let all = args.to_string();
            all.chars().take(120).collect()
        },
    };
    format!("{tool} {detail}").trim_end().to_owned()
}

fn markdown(text: &str, width: usize, rows: &mut Vec<Row>) {
    let mut code = false;
    for line in text.lines() {
        let fence = line.trim_start().starts_with("```");
        let tone = if fence {
            Tone::Muted
        } else if code {
            Tone::Notice
        } else if line.starts_with('#') {
            Tone::Accent
        } else {
            Tone::Normal
        };
        if fence {
            code = !code;
        }
        wrap(tone, line, width, rows);
    }
}

fn diff_tone(line: &str) -> Tone {
    match line.as_bytes().first() {
        Some(b'+') => Tone::Good,
        Some(b'-') => Tone::Bad,
        Some(b'@') => Tone::Accent,
        _ => Tone::Muted,
    }
}

impl Item {
    fn layout(&mut self, width: usize, expanded: bool, hide_thinking: bool) {
        if self.width == width {
            return;
        }
        self.width = width;
        self.rows.clear();
        let rows = &mut self.rows;
        match &self.body {
            Body::Text(tone, text) => wrap(*tone, text, width, rows),
            Body::Answer(text) => markdown(text, width, rows),
            Body::Thinking(_) if hide_thinking => rows.push(Row(Tone::Muted, "思考…".into())),
            Body::Thinking(text) => wrap(Tone::Muted, text.trim(), width, rows),
            Body::Preview { text, diff } => {
                for line in text.lines() {
                    let tone = if *diff { diff_tone(line) } else { Tone::Normal };
                    wrap(tone, &format!("  {line}"), width, rows);
                }
            },
            Body::Tool { head, text, diff, done, .. } => {
                let (mark, tone) = match done {
                    None => ("…", Tone::Accent),
                    Some(true) => ("✓", Tone::Good),
                    Some(false) => ("×", Tone::Bad),
                };
                wrap(tone, &format!("{mark} {head}"), width, rows);
                let lines: Vec<&str> = text.trim_end().lines().collect();
                // Diffs read from the top. The end of other output matters most.
                let folded = !expanded && lines.len() > FOLDED;
                let shown = if !folded {
                    &lines[..]
                } else if *diff {
                    &lines[..FOLDED]
                } else {
                    &lines[lines.len() - FOLDED..]
                };
                let more = || {
                    let hidden = lines.len() - FOLDED;
                    Row(Tone::Muted, format!("  … 另有 {hidden} 行，Ctrl+O 展开"))
                };
                if folded && !diff {
                    rows.push(more());
                }
                for line in shown {
                    let tone = if *diff { diff_tone(line) } else { Tone::Muted };
                    wrap(tone, &format!("  {line}"), width, rows);
                }
                if folded && *diff {
                    rows.push(more());
                }
            },
        }
        rows.push(Row(Tone::Normal, String::new()));
    }
}

impl View {
    fn push(&mut self, body: Body) {
        self.items.push(Item { body, rows: Vec::new(), width: 0 });
        self.dirty = true;
    }

    fn say(&mut self, tone: Tone, text: impl Into<String>) {
        self.push(Body::Text(tone, text.into()));
    }

    fn refold(&mut self) {
        for item in &mut self.items {
            item.width = 0;
        }
    }

    fn tool(&mut self, wanted: &str) -> Option<&mut Item> {
        self.items
            .iter_mut()
            .rev()
            .find(|item| matches!(&item.body, Body::Tool { id, .. } if id == wanted))
    }

    fn event(&mut self, event: Event) {
        self.dirty = true;
        match event {
            Event::PromptStarted => {
                self.busy = Some(Instant::now());
                self.activity = "准备".into();
            },
            Event::User { text } => {
                self.say(Tone::Accent, format!("› {text}"));
                self.queued = self.queued.saturating_sub(1);
            },
            Event::ModelStarted { .. } => self.activity = "等待模型".into(),
            Event::Text { delta } => {
                self.activity = "回答".into();
                match self.items.last_mut() {
                    Some(Item { body: Body::Answer(text), width, .. }) => {
                        text.push_str(&delta);
                        *width = 0;
                    },
                    _ => self.push(Body::Answer(delta)),
                }
            },
            Event::Thinking { delta } => {
                self.activity = "思考".into();
                match self.items.last_mut() {
                    Some(Item { body: Body::Thinking(text), width, .. }) => {
                        text.push_str(&delta);
                        *width = 0;
                    },
                    _ => self.push(Body::Thinking(delta)),
                }
            },
            Event::CallDelta { name, bytes } => {
                self.activity = format!("生成 {name} 调用 {bytes} B");
            },
            Event::Reply { .. } => (),
            Event::Approval { id, tool, arguments, preview } => {
                let diff = matches!(tool.as_str(), "edit" | "write");
                // Show everything that is being approved, whatever the folding.
                self.say(Tone::Notice, format!("需要批准  {}", headline(&tool, &arguments)));
                self.push(Body::Preview { text: preview, diff });
                self.offset = 0;
                self.activity = "等待批准".into();
                self.waiting.push(Waiting { id, tool, drawn: false });
            },
            Event::ToolStarted { id, tool, arguments } => {
                self.waiting.retain(|w| w.id != id);
                let head = headline(&tool, &arguments);
                self.activity = format!("运行 {tool}");
                self.push(Body::Tool { id, head, text: String::new(), diff: false, done: None });
            },
            Event::ToolProgress { id, text: more } => {
                if let Some(item) = self.tool(&id)
                    && let Body::Tool { text, .. } = &mut item.body
                {
                    *text = more;
                    item.width = 0;
                }
            },
            Event::ToolFinished { id, error, text: output, details, .. } => {
                if let Some(item) = self.tool(&id)
                    && let Body::Tool { text, diff, done, .. } = &mut item.body
                {
                    *done = Some(!error);
                    *diff = details["diff"].is_string();
                    *text = details["diff"].as_str().map_or(output, str::to_owned);
                    item.width = 0;
                }
            },
            Event::Retry { attempt, delay_ms, error } => self.say(
                Tone::Notice,
                format!("{error}\n{:.0} 秒后第 {attempt} 次重试", delay_ms as f64 / 1000.0),
            ),
            Event::CompactionStarted { .. } => {
                self.busy.get_or_insert_with(Instant::now);
                self.activity = "压缩上下文".into();
            },
            Event::CompactionFinished { tokens_before, .. } => {
                self.say(Tone::Muted, format!("已压缩上下文，压缩前约 {tokens_before} tokens"));
            },
            Event::Notice { text } => self.say(Tone::Notice, text),
            Event::PromptFinished { status, error, undelivered, .. } => {
                self.waiting.clear();
                self.unsent.extend(undelivered.into_texts());
                match status {
                    Status::Completed => (),
                    Status::Cancelled => self.say(Tone::Muted, "已中断"),
                    Status::Refused => self.say(Tone::Bad, "模型拒绝了这个请求"),
                    Status::CutOff => self.say(Tone::Bad, "回答达到输出上限，可发送“继续”"),
                    Status::Limit => self.say(Tone::Bad, "已达到 --max-turns"),
                    Status::Failed => {
                        self.say(Tone::Bad, error.unwrap_or_else(|| "失败".into()));
                    },
                }
            },
        }
    }

    /// Show a conversation that was opened rather than lived through.
    fn history(&mut self, agent: &Agent) {
        self.items.clear();
        self.offset = 0;
        for entry in agent.session.current() {
            match &entry.kind {
                Kind::Message { message: Message::User { content } } => {
                    self.say(Tone::Accent, format!("› {}", text_of(content)));
                },
                Kind::Message { message: Message::Assistant(reply) } => {
                    for block in &reply.content {
                        match block {
                            Block::Text { text } => self.push(Body::Answer(text.clone())),
                            Block::ToolCall { id, name, arguments, .. } => {
                                self.push(Body::Tool {
                                    id: id.clone(),
                                    head: headline(name, arguments),
                                    text: String::new(),
                                    diff: false,
                                    done: None,
                                });
                            },
                            _ => (),
                        }
                    }
                },
                Kind::Message {
                    message: Message::ToolResult { id, content, error, details, name },
                } => self.event(Event::ToolFinished {
                    id: id.clone(),
                    tool: name.clone(),
                    error: *error,
                    text: text_of(content),
                    details: details.clone(),
                }),
                Kind::Compaction { tokens_before, .. } => {
                    self.say(Tone::Muted, format!("已压缩上下文，压缩前约 {tokens_before} tokens"));
                },
                _ => (),
            }
        }
    }

    fn describe(&mut self, agent: &Agent) {
        let (used, window) = agent.context_size();
        let total = agent.total();
        let usage = total.usage;
        let mark = if total.cost_incomplete { "≥" } else { "" };
        self.title = format!(
            " Xu  {}  ·  思考 {}  ·  审批 {}",
            agent.model.name(),
            agent.thinking.name(),
            agent.approve.name()
        );
        self.status = format!(
            "上下文 {}%/{}k  ↑{} ↓{}{}",
            used * 100 / window.max(1),
            window / 1000,
            short(usage.input + usage.cache_read + usage.cache_write),
            short(usage.output),
            total.cost.map(|c| format!("  {mark}${c:.3}")).unwrap_or_default()
        );
        self.commands = COMMANDS.iter().map(|(name, _)| (*name).to_owned()).collect();
        self.commands.extend(
            rpc::commands(agent).iter().filter_map(|c| c["command"].as_str()).map(str::to_owned),
        );
        self.cwd.clone_from(&agent.tools.cwd);
        self.dirty = true;
    }

    fn frame(&mut self, width: usize, height: usize) -> Frame {
        if width < 26 || height < 9 {
            return (vec![Row(Tone::Notice, "窗口过小".into())], None);
        }
        let mut rows =
            vec![Row(Tone::Accent, self.title.clone()), Row(Tone::Muted, "─".repeat(width))];
        let (draft, cy, cx) = self.editor.layout(width - 4);
        let input = draft.len().min((height / 4).clamp(1, 10));
        let start = cy.saturating_sub(input - 1);
        let room = height - 5 - input;
        if let Some(picker) = &self.picker {
            rows.push(Row(Tone::Notice, format!(" {}  {}", picker.title, picker.filter)));
            let visible = picker.visible();
            let first = picker.at.saturating_sub(room.saturating_sub(2));
            for (i, (label, _)) in visible.iter().enumerate().skip(first).take(room - 1) {
                let (mark, tone) =
                    if i == picker.at { ("›", Tone::Accent) } else { (" ", Tone::Normal) };
                rows.push(Row(tone, format!(" {mark} {label}")));
            }
        } else {
            // Streaming changes only the last items, so the others keep their rows.
            for item in &mut self.items {
                item.layout(width - 2, self.expanded, self.hide_thinking);
            }
            let total = self.items.iter().map(|item| item.rows.len()).sum::<usize>();
            if self.offset > 0 {
                // Stay on the same text while new lines arrive below.
                self.offset += total.saturating_sub(self.total);
            }
            self.total = total;
            self.viewport = room;
            self.offset = self.offset.min(total.saturating_sub(room));
            let first = total.saturating_sub(self.offset + room);
            rows.extend(
                self.items
                    .iter()
                    .flat_map(|item| &item.rows)
                    .skip(first)
                    .take(room)
                    .map(|Row(tone, text)| Row(*tone, format!(" {text}"))),
            );
        }
        rows.resize(height - 3 - input, Row(Tone::Normal, String::new()));
        let state = match self.busy {
            Some(since) => {
                let queue = if self.queued > 0 {
                    format!("  排队 {}", self.queued)
                } else {
                    String::new()
                };
                format!(
                    " {} {}s{queue}   {}",
                    self.activity,
                    since.elapsed().as_secs(),
                    self.status
                )
            },
            None => format!(" 就绪   {}", self.status),
        };
        rows.push(Row(if self.busy.is_some() { Tone::Accent } else { Tone::Muted }, state));
        rows.push(Row(Tone::Muted, "─".repeat(width)));
        let cursor = (cx + 3, rows.len() + cy - start);
        if self.signing_in {
            let hint = if let Some(label) = &self.secret {
                let dots =
                    "•".repeat(self.editor.text.chars().count().min(width.saturating_sub(30)));
                format!(" {label}  {dots}")
            } else {
                " 等待登录完成".into()
            };
            rows.push(Row(Tone::Accent, hint));
            let help = if self.login_url.is_some() {
                " Ctrl+Y 复制登录链接   Esc 取消"
            } else {
                " Enter 确认   Esc 取消"
            };
            rows.push(Row(Tone::Muted, help.into()));
            return (rows, None);
        }
        for (i, line) in draft.iter().skip(start).take(input).enumerate() {
            let prefix = if i == 0 { " › " } else { "   " };
            rows.push(if self.editor.text.is_empty() {
                Row(Tone::Muted, format!("{prefix}输入任务，/help 查看命令"))
            } else {
                Row(Tone::Normal, format!("{prefix}{line}"))
            });
        }
        let hint = if let Some(first) = self.waiting.first_mut() {
            first.drawn = true;
            let hint = format!(
                " {}  Ctrl+Y 批准一次   Ctrl+A 本会话都批准   Ctrl+N 拒绝（输入框内容作为理由）",
                first.tool
            );
            rows.push(Row(Tone::Notice, hint));
            return (rows, Some(cursor));
        } else if self.picker.is_some() {
            " ↑↓ 选择   输入筛选   Enter 确认   Esc 返回"
        } else if self.offset > 0 {
            " 历史记录   PgDn 返回最新"
        } else if self.busy.is_some() {
            " Enter 插话   Alt+Enter 排到最后   Esc 中断   PgUp 查看记录"
        } else {
            " Enter 发送   Ctrl+J 换行   Tab 补全 @文件 和 /命令   ! 运行命令   Shift+Tab 思考强度"
        };
        rows.push(if self.notice.is_empty() {
            Row(Tone::Muted, hint.into())
        } else {
            Row(Tone::Notice, format!(" {}", self.notice))
        });
        (rows, Some(cursor))
    }

    fn choose(&mut self, pick: Pick, title: &str, choices: Vec<(String, String)>) {
        if choices.is_empty() {
            self.notice = "没有可选项".into();
            return;
        }
        // Start at the newest message when going back.
        let at = if matches!(pick, Pick::Tree | Pick::Fork) { choices.len() - 1 } else { 0 };
        self.picker =
            Some(Picker { pick, title: title.into(), choices, filter: String::new(), at });
    }

    fn complete(&mut self) {
        let Some(word) = self.editor.last_word().map(str::to_owned) else { return };
        let choices: Vec<String> = if let Some(part) = word.strip_prefix('@') {
            tools::complete(&self.cwd, part, 200).into_iter().map(|p| format!("@{p}")).collect()
        } else if word.starts_with('/') && self.editor.text.trim_start() == word {
            self.commands.iter().filter(|c| c.starts_with(&word)).cloned().collect()
        } else {
            return;
        };
        match choices.as_slice() {
            [] => self.notice = "没有匹配项".into(),
            [only] => self.replace_word(&only.clone()),
            _ => {
                let choices = choices.into_iter().map(|c| (c.clone(), c)).collect();
                self.choose(Pick::Word, "补全", choices);
            },
        }
    }

    fn replace_word(&mut self, text: &str) {
        let length = self.editor.last_word().map_or(0, str::len);
        let space = if text.ends_with('/') { "" } else { " " };
        if let Err(error) = self.editor.replace_word(length, &format!("{text}{space}")) {
            self.notice = error.to_string();
        }
    }

    fn login_prompt(&mut self, name: &str, prompt: Prompt) -> Option<oneshot::Sender<String>> {
        self.dirty = true;
        match prompt {
            Prompt::Input { label, answer } => {
                self.secret = Some(format!("{name}  {label}"));
                Some(answer)
            },
            Prompt::Visit { url, code, notice, manual } => {
                self.say(Tone::Normal, format!("请在浏览器中打开以下链接登录 {name}"));
                self.say(Tone::Accent, &url);
                self.login_url = Some(url);
                if let Some(notice) = notice {
                    self.say(Tone::Notice, notice);
                }
                if let Some(code) = code {
                    self.say(Tone::Notice, format!("在登录页面输入设备码 {code}"));
                }
                self.secret = manual.as_ref().map(|_| format!("{name}  粘贴回调链接或授权码"));
                manual
            },
        }
    }

    fn key(&mut self, key: KeyEvent) -> Option<Action> {
        use KeyCode::*;
        self.notice.clear();
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if self.picker.is_some() {
            return self.pick_key(key);
        }
        if self.signing_in {
            if key.code == Esc || ctrl && key.code == Char('c') {
                return Some(Action::Abort);
            }
            if ctrl && key.code == Char('y') {
                if let Some(url) = &self.login_url {
                    copy(url);
                }
                return None;
            }
            self.secret.as_ref()?;
            if matches!(key.code, Up | Down) {
                // Prompt history must never become an API key or credential command.
                return None;
            }
            if key.code == Enter {
                let text = std::mem::take(&mut self.editor.text);
                self.editor.clear();
                self.secret = None;
                return Some(Action::Login(text));
            }
            self.editor.key(key);
            return None;
        }
        if let Some(first) = self.waiting.first().filter(|w| w.drawn) {
            let decision = match key.code {
                Char('y') if ctrl => Some(Decision::Once),
                Char('a') if ctrl => Some(Decision::Always),
                Char('n') if ctrl => {
                    let reason = self.editor.text.trim().to_owned();
                    Some(Decision::Deny(reason))
                },
                _ => None,
            };
            if let Some(decision) = decision {
                if matches!(decision, Decision::Deny(_)) {
                    self.editor.remember();
                }
                let id = first.id.clone();
                self.waiting.remove(0);
                return Some(Action::Answer(id, decision));
            }
        }
        match key.code {
            Enter if key.modifiers.is_empty() || key.modifiers == KeyModifiers::ALT => {
                let text = self.editor.text.trim().to_owned();
                if text.is_empty() {
                    return None;
                }
                self.editor.remember();
                self.offset = 0;
                return Some(if key.modifiers == KeyModifiers::ALT && self.busy.is_some() {
                    Action::FollowUp(text)
                } else {
                    Action::Submit(text)
                });
            },
            Esc if self.busy.is_some() => return Some(Action::Abort),
            Char('c') if ctrl => {
                if self.busy.is_some() {
                    return Some(Action::Abort);
                }
                if self.editor.text.is_empty() {
                    return Some(Action::Quit);
                }
                self.editor.clear();
            },
            Char('d') if ctrl && self.editor.text.is_empty() && self.busy.is_none() => {
                return Some(Action::Quit);
            },
            Char('o') if ctrl => {
                self.expanded = !self.expanded;
                self.refold();
            },
            Char('t') if ctrl => {
                self.hide_thinking = !self.hide_thinking;
                self.refold();
            },
            BackTab if self.busy.is_none() => return Some(Action::CycleThinking),
            Char('p' | 'P') if ctrl && self.busy.is_none() => {
                return Some(Action::CycleModel(
                    key.modifiers.contains(KeyModifiers::SHIFT) || key.code == Char('P'),
                ));
            },
            Tab => self.complete(),
            PageUp => self.offset += (self.viewport / 2).max(1),
            PageDown => self.offset = self.offset.saturating_sub((self.viewport / 2).max(1)),
            _ => {
                if !self.editor.key(key) {
                    self.notice = "输入不能超过 64 KiB".into();
                }
            },
        }
        None
    }

    fn pick_key(&mut self, key: KeyEvent) -> Option<Action> {
        let picker = self.picker.as_mut()?;
        let count = picker.visible().len();
        match key.code {
            KeyCode::Up => picker.at = picker.at.saturating_sub(1),
            KeyCode::Down => picker.at = (picker.at + 1).min(count.saturating_sub(1)),
            KeyCode::PageUp => picker.at = picker.at.saturating_sub(10),
            KeyCode::PageDown => picker.at = (picker.at + 10).min(count.saturating_sub(1)),
            KeyCode::Backspace => {
                picker.filter.pop();
                picker.at = 0;
            },
            KeyCode::Enter | KeyCode::Tab => {
                let value = picker.visible().get(picker.at).map(|(_, value)| value.clone())?;
                let pick = picker.pick;
                self.picker = None;
                if pick == Pick::Word {
                    self.replace_word(&value);
                    return None;
                }
                return Some(Action::Picked(pick, value));
            },
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.picker = None;
            },
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                picker.filter.push(c);
                picker.at = 0;
            },
            KeyCode::Esc => self.picker = None,
            _ => (),
        }
        None
    }

    /// Draw if needed and read the keys that are waiting.
    fn tick(&mut self, screen: &mut Screen, last: &mut Instant) -> io::Result<Option<Action>> {
        if self.dirty || self.busy.is_some() && last.elapsed() > Duration::from_millis(500) {
            self.dirty = false;
            screen.paint(|width, height| self.frame(width, height))?;
            *last = Instant::now();
        }
        for _ in 0..256 {
            if !event::poll(Duration::ZERO)? {
                break;
            }
            self.dirty = true;
            match event::read()? {
                Input::Key(key) if key.kind != KeyEventKind::Release => {
                    if let Some(action) = self.key(key) {
                        return Ok(Some(action));
                    }
                },
                Input::Paste(text) => {
                    let text = text.replace("\r\n", "\n").replace('\r', "\n");
                    if let Some(picker) = &mut self.picker {
                        picker.filter.push_str(text.trim());
                    } else if self.secret.is_some() {
                        self.editor.insert(text.trim());
                    } else if !self.signing_in && !self.editor.insert(&text) {
                        self.notice = "输入不能超过 64 KiB".into();
                    }
                },
                _ => (),
            }
        }
        Ok(None)
    }
}

fn short(n: u64) -> String {
    match n {
        0..1000 => n.to_string(),
        1000..1_000_000 => format!("{:.1}k", n as f64 / 1e3),
        _ => format!("{:.1}M", n as f64 / 1e6),
    }
}

struct App {
    screen: Screen,
    view: View,
    events: mpsc::UnboundedReceiver<Event>,
    last: Instant,
    stop: tokio::signal::unix::Signal,
    quit: bool,
}

const FRAME: Duration = Duration::from_millis(33);

impl App {
    /// Keep the interface alive while something runs.
    async fn during<T>(&mut self, control: &Control, work: impl Future<Output = T>) -> T {
        self.view.busy = Some(Instant::now());
        tokio::pin!(work);
        let mut frame = tokio::time::interval(FRAME);
        frame.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let result = loop {
            tokio::select! {
                biased;
                _ = self.stop.recv() => {
                    self.quit = true;
                    control.abort();
                },
                Some(event) = self.events.recv() => self.view.event(event),
                _ = frame.tick() => match self.view.tick(&mut self.screen, &mut self.last) {
                    Ok(Some(action)) => self.interrupt(control, action),
                    Ok(None) => (),
                    Err(_) => {
                        // The terminal is gone. Stop children before leaving.
                        self.quit = true;
                        control.abort();
                    },
                },
                result = &mut work => break result,
            }
        };
        while let Ok(event) = self.events.try_recv() {
            self.view.event(event);
        }
        self.view.busy = None;
        self.view.waiting.clear();
        // A prompt reports them in its last event. Other work leaves them in the queue.
        let mut unsent = std::mem::take(&mut self.view.unsent);
        unsent.extend(control.take_back().into_texts());
        self.view.queued = 0;
        if !unsent.is_empty() {
            // Return messages that were never delivered to the editor.
            self.view.editor.insert(&unsent.join("\n"));
            self.view.notice = "未送达的内容已放回输入框".into();
        }
        self.view.dirty = true;
        result
    }

    fn interrupt(&mut self, control: &Control, action: Action) {
        match action {
            Action::Submit(text) if text == "/quit" => {
                self.quit = true;
                control.abort();
            },
            Action::Submit(text) if text.starts_with(['/', '!']) => {
                self.view.editor.insert(&text);
                self.view.notice = "运行结束后才能使用命令".into();
            },
            Action::Submit(text) => {
                control.steer(text);
                self.view.queued += 1;
            },
            Action::FollowUp(text) => {
                control.follow(text);
                self.view.queued += 1;
            },
            Action::Abort => control.abort(),
            Action::Answer(id, decision) => {
                control.answer(&id, decision);
            },
            _ => (),
        }
    }

    async fn idle(&mut self) -> Option<Action> {
        let mut frame = tokio::time::interval(FRAME);
        loop {
            tokio::select! {
                _ = self.stop.recv() => return None,
                Some(event) = self.events.recv() => self.view.event(event),
                _ = frame.tick() => match self.view.tick(&mut self.screen, &mut self.last) {
                    Ok(Some(action)) => return Some(action),
                    Ok(None) => (),
                    Err(_) => return None,
                },
            }
        }
    }

    async fn prompt(&mut self, agent: &mut Agent, content: Vec<Block>) {
        let control = agent.control.clone();
        self.during(&control, agent.prompt(content)).await;
    }

    async fn submit(&mut self, agent: &mut Agent, line: String) -> Outcome<()> {
        if let Some(command) = line.strip_prefix('!') {
            let (command, share) = match command.strip_prefix('!') {
                Some(command) => (command, false),
                None => (command, true),
            };
            if !command.trim().is_empty() {
                let control = agent.control.clone();
                return self.during(&control, agent.user_shell(command.trim(), share)).await;
            }
            return Ok(());
        }
        let (verb, args) = line.split_once(char::is_whitespace).unwrap_or((&line, ""));
        let args = args.trim();
        let home = agent.home.clone();
        match verb {
            "/quit" | "/exit" => self.quit = true,
            "/help" => {
                let mut text: String =
                    COMMANDS.iter().map(|(name, what)| format!("{name:<10} {what}\n")).collect();
                text.push_str(
                    "\n!命令 运行并告诉模型   !!命令 只运行   @路径 \
                     引用文件，图片随消息发送\nCtrl+O 展开工具输出   Ctrl+T 隐藏思考   Shift+Tab \
                     切换思考强度   Ctrl+P 切换模型",
                );
                self.view.say(Tone::Normal, text);
            },
            "/model" | "/models" if args.is_empty() => {
                agent.reload_models()?;
                let control = agent.control.clone();
                let registry = &agent.registry;
                self.view.activity = "读取模型列表".into();
                let names = self.during(&control, registry.available_models("")).await?;
                let found = names.into_iter().map(|name| (name.clone(), name)).collect();
                self.view.choose(Pick::Model, "选择模型", found);
            },
            "/model" => agent.set_model(args).await?,
            "/thinking" => match Thinking::parse(args) {
                Some(level) => agent.set_thinking(level)?,
                None => {
                    let names: Vec<_> =
                        agent.model.thinking_levels().iter().map(|l| l.name()).collect();
                    self.view.notice = format!("可选 {}", names.join("、"));
                },
            },
            "/approve" => match Approve::parse(args) {
                Some(mode) => agent.approve = mode,
                None => self.view.notice = "可选 ask、edits、all".into(),
            },
            "/new" => {
                agent.fresh()?;
                self.view.history(agent);
            },
            "/resume" if args.is_empty() => {
                let own = agent.session.header.id.clone();
                let choices = list(&home, Some(&agent.tools.cwd))
                    .into_iter()
                    .filter(|s| s.id != own)
                    .map(|s| (format!("{}  {:>4} 条  {}", &s.id[..8], s.messages, s.name), s.id))
                    .collect();
                self.view.choose(Pick::Session, "打开会话", choices);
            },
            "/resume" => self.open(agent, args).await?,
            "/tree" | "/fork" => {
                let choices = agent
                    .session
                    .tree()
                    .into_iter()
                    .filter(|node| verb == "/tree" || node.current)
                    .map(|node| {
                        let mark = if node.current { "●" } else { "○" };
                        let text: String =
                            node.text.split_whitespace().collect::<Vec<_>>().join(" ");
                        let text: String = text.chars().take(100).collect();
                        (format!("{}{mark} {text}", "  ".repeat(node.depth.min(12))), node.entry)
                    })
                    .collect();
                let (pick, title) = if verb == "/tree" {
                    (Pick::Tree, "回到这条消息之前")
                } else {
                    (Pick::Fork, "从这条消息之前复制")
                };
                self.view.choose(pick, title, choices);
            },
            "/clone" => {
                let (session, _) = agent.session.fork(&home, None)?;
                agent.switch(session).await?;
                self.view.notice = "已复制到新会话".into();
            },
            "/login" if args.is_empty() => {
                agent.reload_models()?;
                let stored = auth::stored(&home).unwrap_or_default();
                let choices = agent
                    .registry
                    .providers()
                    .into_iter()
                    .map(|p| {
                        let mark = if stored.contains(&p) { "  已保存" } else { "" };
                        (format!("{p}{mark}"), p)
                    })
                    .collect();
                self.view.choose(Pick::Login, "登录服务商", choices);
            },
            "/login" => {
                agent.reload_models()?;
                self.choose_login(agent, agent.registry.provider_name(args)?).await?;
            },
            "/logout" if !args.is_empty() => {
                self.logout(agent, &agent.registry.provider_name(args)?)?
            },
            "/logout" => {
                let choices = auth::stored(&home)?.into_iter().map(|p| (p.clone(), p)).collect();
                self.view.choose(Pick::Logout, "退出哪个服务商", choices);
            },
            "/name" if !args.is_empty() => {
                agent.session.note(Kind::Name { name: args.into() })?;
                self.view.notice = "已命名".into();
            },
            "/name" => self.view.notice = "用法 /name 名称".into(),
            "/compact" => {
                let control = agent.control.clone();
                self.during(&control, agent.compact(args)).await?;
            },
            "/copy" => {
                let text = agent.session.context().messages.iter().rev().find_map(|m| match m {
                    Message::Assistant(reply) => Some(reply.text()).filter(|t| !t.is_empty()),
                    _ => None,
                });
                self.view.notice = match text {
                    Some(text) if copy(&text) => "已复制".into(),
                    Some(_) => "无法访问剪贴板".into(),
                    None => "还没有回答".into(),
                };
            },
            "/export" => {
                let name = if args.is_empty() {
                    format!("xu-{}.html", &agent.session.header.id[..8])
                } else {
                    args.into()
                };
                let path = agent.tools.path(&name);
                export::write(&agent.session, &path)?;
                self.view.say(Tone::Muted, format!("已导出 {}", path.display()));
            },
            "/session" => {
                let state = rpc::state(agent, false);
                let text = serde_json::to_string_pretty(&state).unwrap_or_default();
                self.view.say(Tone::Normal, text);
            },
            "/default" if agent.model.id.is_empty() => {
                self.view.notice = "请先用 /model 选择模型".into();
            },
            "/default" => {
                save_defaults(&home, &agent.model.name(), agent.thinking)?;
                self.view.notice = "已保存为默认".into();
            },
            "/reload" => {
                agent.reload().await?;
                self.view.notice = "已重新读取模型、规则与技能".into();
            },
            _ => {
                let known = rpc::expand(agent, &line)?;
                // A path such as /usr/bin is ordinary text, a lone unknown word is a mistake.
                if known.is_none()
                    && verb.len() > 1
                    && verb.starts_with('/')
                    && !verb[1..].contains('/')
                {
                    self.view.editor.insert(&line);
                    self.view.notice = format!("未知命令 {verb}，用 /help 查看");
                    return Ok(());
                }
                if agent.model.id.is_empty() {
                    self.view.editor.insert(&line);
                    self.view.notice = "请先用 /login 登录，或用 /model 选择模型".into();
                    return Ok(());
                }
                let text = known.unwrap_or(line);
                let content = agent.attach(&text);
                self.prompt(agent, content).await;
            },
        }
        Ok(())
    }

    async fn open(&mut self, agent: &mut Agent, name: &str) -> Outcome<()> {
        let session = rpc::reopen(&agent.home, &agent.tools.cwd, name)?;
        agent.switch(session).await?;
        self.view.history(agent);
        Ok(())
    }

    async fn choose_login(&mut self, agent: &mut Agent, name: String) -> Outcome<()> {
        let methods = agent.registry.methods(&name)?;
        if let [method] = methods.as_slice() {
            return self.sign_in(agent, &name, *method).await;
        }
        let choices = methods
            .iter()
            .enumerate()
            .map(|(i, method)| {
                let label = match method {
                    Method::Key => "API 密钥或密钥命令",
                    Method::Browser => "浏览器登录",
                    Method::Device => "设备码登录",
                    Method::Copy => "复制授权码登录",
                    Method::AwsProfile => "AWS 配置文件",
                    Method::CredentialChain => "已有的 AWS 凭据链",
                    Method::Adc => "Google 应用默认凭据",
                    Method::ServiceAccount => "Google 服务账号凭据文件",
                    Method::Enterprise => "GitHub Enterprise 设备码登录",
                };
                (label.into(), format!("{i}/{name}"))
            })
            .collect();
        self.view.choose(Pick::LoginMethod, &format!("登录 {name}"), choices);
        Ok(())
    }

    async fn sign_in(&mut self, agent: &mut Agent, name: &str, method: Method) -> Outcome<()> {
        self.view.editor.clear();
        let (tx, mut prompts) = mpsc::unbounded_channel();
        let mut manual = None;
        let start = self.view.items.len();
        self.view.signing_in = true;
        self.view.dirty = true;
        self.view.offset = 0;
        let result = {
            let login = agent.registry.login(name, method, tx);
            tokio::pin!(login);
            loop {
                tokio::select! {
                    result = &mut login => break result,
                    Some(prompt) = prompts.recv() => {
                        manual = self.view.login_prompt(name, prompt);
                    },
                    action = self.idle() => match action {
                        Some(Action::Login(text)) => {
                            if let Some(sender) = manual.take() {
                                let _ = sender.send(text);
                            }
                        },
                        Some(Action::Abort) => break Err(Fault::Aborted),
                        None | Some(Action::Quit) => {
                            self.quit = true;
                            break Err(Fault::Aborted);
                        },
                        _ => (),
                    }
                }
            }
        };
        self.view.secret = None;
        self.view.login_url = None;
        self.view.signing_in = false;
        self.view.editor.clear();
        self.view.items.truncate(start);
        self.view.dirty = true;
        result?;
        if let Err(error) = agent.signed_in(name).await {
            let error = agent.registry.secrets.hide(&error.to_string());
            self.view.notice = format!("已登录 {name}，请用 /model 选择模型。{error}");
            return Ok(());
        }
        self.view.notice = format!("已登录 {name}，可用 /model 选择模型");
        Ok(())
    }

    fn logout(&mut self, agent: &mut Agent, name: &str) -> Outcome<()> {
        let removed = agent.logout(name)?;
        self.view.notice = if removed {
            format!("已删除 {name} 的登录凭据")
        } else {
            format!("{name} 没有保存的凭据")
        };
        Ok(())
    }

    async fn picked(&mut self, agent: &mut Agent, pick: Pick, value: String) -> Outcome<()> {
        match pick {
            Pick::Model => agent.set_model(&value).await?,
            Pick::Session => self.open(agent, &value).await?,
            Pick::Tree => {
                let text = agent.session.rewind(&value)?;
                self.view.history(agent);
                self.view.editor.clear();
                self.view.editor.insert(&text);
            },
            Pick::Fork => {
                let (session, text) = agent.session.fork(&agent.home, Some(&value))?;
                agent.switch(session).await?;
                self.view.history(agent);
                self.view.editor.clear();
                self.view.editor.insert(&text);
            },
            Pick::Word => (),
            Pick::Login => self.choose_login(agent, value).await?,
            Pick::LoginMethod => {
                let (index, name) =
                    value.split_once('/').ok_or_else(|| Fault::failed("未知的登录方式"))?;
                let methods = agent.registry.methods(name)?;
                let method = index
                    .parse::<usize>()
                    .ok()
                    .and_then(|i| methods.get(i))
                    .ok_or_else(|| Fault::failed("未知的登录方式"))?;
                self.sign_in(agent, name, *method).await?;
            },
            Pick::Logout => self.logout(agent, &value)?,
        }
        Ok(())
    }
}

fn copy(text: &str) -> bool {
    use std::process::{Command, Stdio};
    let programs: &[&[&str]] =
        &[&["/usr/bin/pbcopy"], &["wl-copy"], &["xclip", "-selection", "clipboard"]];
    programs.iter().any(|argv| {
        let child = Command::new(argv[0])
            .args(&argv[1..])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        let Ok(mut child) = child else { return false };
        let sent =
            child.stdin.take().is_some_and(|mut pipe| pipe.write_all(text.as_bytes()).is_ok());
        sent && child.wait().is_ok_and(|status| status.success())
    })
}

pub async fn run(
    mut agent: Agent,
    events: mpsc::UnboundedReceiver<Event>,
    text: String,
    images: Vec<Block>,
) -> Outcome<Status> {
    let stop = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .map_err(|_| Fault::failed("cannot handle signals"))?;
    let screen = Screen::open().map_err(|_| Fault::failed("cannot open the terminal"))?;
    let mut app =
        App { screen, view: View::default(), events, last: Instant::now(), stop, quit: false };
    app.view.history(&agent);
    if agent.model.id.is_empty() {
        app.view
            .say(Tone::Notice, "还没有可用模型。输入 /login 登录服务商，或用 /model 选择模型。");
    }
    if agent.approve == Approve::All {
        app.view.say(Tone::Notice, "命令和文件修改会直接执行，不再询问。");
    }
    app.view.describe(&agent);
    if !text.is_empty() || !images.is_empty() {
        let mut content = vec![Block::text(text)];
        content.extend(images);
        app.prompt(&mut agent, content).await;
    }
    while !app.quit {
        app.view.describe(&agent);
        let result = match app.idle().await {
            None | Some(Action::Quit) => break,
            Some(Action::Submit(line) | Action::FollowUp(line)) => {
                app.submit(&mut agent, line).await
            },
            Some(Action::Picked(pick, value)) => app.picked(&mut agent, pick, value).await,
            Some(Action::CycleModel(backward)) => {
                agent.cycle_model(backward).await.map(|changed| {
                    if changed.is_none() {
                        app.view.notice = "没有其他可切换的模型".into();
                    }
                })
            },
            Some(Action::CycleThinking) => agent.cycle_thinking().map(|_| ()),
            Some(Action::Login(_)) => Ok(()),
            Some(Action::Abort | Action::Answer(..)) => Ok(()),
        };
        match result {
            Err(Fault::Aborted) => app.view.say(Tone::Muted, "已中断"),
            Err(error) => app.view.say(Tone::Bad, agent.registry.secrets.hide(&error.to_string())),
            Ok(()) => (),
        }
    }
    let saved = agent.session.path.exists();
    let id = agent.session.header.id[..12].to_owned();
    drop(app);
    if saved {
        eprintln!("继续此会话：xu --session {id}");
    }
    Ok(Status::Completed)
}

pub fn supported() -> bool {
    !std::env::var_os("TERM").is_some_and(|t| t == "dumb")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(view: &mut View) -> Vec<String> {
        view.frame(60, 20).0.into_iter().map(|Row(_, text)| text).collect()
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    #[test]
    fn streams_into_one_answer_and_folds_long_output() {
        let mut view = View::default();
        view.event(Event::Text { delta: "第一".into() });
        view.event(Event::Text { delta: "行".into() });
        let args = serde_json::json!({"command":"seq 20"});
        view.event(Event::ToolStarted { id: "a".into(), tool: "bash".into(), arguments: args });
        let text: String = (1..=20).map(|n| format!("n{n}\n")).collect();
        view.event(Event::ToolFinished {
            id: "a".into(),
            tool: "bash".into(),
            error: false,
            text,
            details: Value::Null,
        });
        let all = rows(&mut view).join("\n");
        assert!(all.contains("第一行") && all.contains("✓ bash seq 20") && all.contains("n20"));
        assert!(all.contains("另有 12 行") && !all.contains("n12\n"));
        view.key(ctrl('o'));
        assert!(rows(&mut view).join("\n").contains("n12"));
    }

    #[test]
    fn an_approval_must_be_drawn_before_it_can_be_answered() {
        let mut view = View::default();
        view.event(Event::Approval {
            id: "x".into(),
            tool: "bash".into(),
            arguments: serde_json::json!({"command":"rm a"}),
            preview: "rm a\nrm \u{1b}[8mb".into(),
        });
        assert!(view.key(ctrl('y')).is_none());
        let all = rows(&mut view).join("\n");
        assert!(all.contains("  rm a") && !all.contains('\u{1b}'));
        view.editor.insert("不要删除");
        assert!(matches!(view.key(ctrl('n')),
            Some(Action::Answer(id, Decision::Deny(reason))) if id == "x" && reason == "不要删除"));
        assert!(view.waiting.is_empty());
    }

    #[test]
    fn pickers_filter_and_scrolling_holds_its_place() {
        let mut view = View::default();
        let choices = ["a/one", "b/two"].map(|s| (s.to_owned(), s.to_owned())).to_vec();
        view.choose(Pick::Model, "t", choices);
        view.key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::NONE));
        assert!(matches!(view.key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            Some(Action::Picked(Pick::Model, name)) if name == "b/two"));
        for n in 0..40 {
            view.say(Tone::Normal, format!("line {n}"));
        }
        rows(&mut view);
        view.key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
        let before = rows(&mut view);
        view.say(Tone::Normal, "new");
        assert_eq!(rows(&mut view)[2..10], before[2..10]);
    }
}
