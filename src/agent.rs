//! The loop: ask the model, run its calls, feed the results back, until it has nothing to do.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use super::config::{Approve, Hook, Model, Registry, Thinking};
use super::mcp::Servers;
use super::message::{Assistant, Block, Fault, Message, Outcome, StopReason, Usage, text_of};
use super::provider::{self, Delta, Request};
use super::session::{Context, Kind, Session, Totals};
use super::tools::{Output, Permit, Risk, Toolbox, shell};
use super::{compact, prompt};
use crate::policy::digest;

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    PromptStarted,
    /// A message entered the conversation, including queued ones.
    User {
        text: String,
    },
    ModelStarted {
        model: String,
        context_tokens: u64,
        context_window: u64,
    },
    Text {
        delta: String,
    },
    Thinking {
        delta: String,
    },
    /// The model is writing a call. `bytes` counts its arguments so far.
    CallDelta {
        name: String,
        bytes: usize,
    },
    Reply {
        message: Assistant,
    },
    Approval {
        id: String,
        tool: String,
        arguments: Value,
        preview: String,
    },
    ToolStarted {
        id: String,
        tool: String,
        arguments: Value,
    },
    /// The current tail of a command's output. Replaces the previous one.
    ToolProgress {
        id: String,
        text: String,
    },
    ToolFinished {
        id: String,
        tool: String,
        error: bool,
        text: String,
        #[serde(skip_serializing_if = "Value::is_null")]
        details: Value,
    },
    Retry {
        attempt: u32,
        delay_ms: u64,
        error: String,
    },
    CompactionStarted {
        reason: &'static str,
    },
    CompactionFinished {
        tokens_before: u64,
        summary: String,
        usage: Usage,
        cost: Option<f64>,
    },
    Notice {
        text: String,
    },
    PromptFinished {
        status: Status,
        verification: Verification,
        #[serde(skip_serializing_if = "Option::is_none")]
        error: Option<String>,
        requests: u32,
        usage: Usage,
        #[serde(skip_serializing_if = "Option::is_none")]
        cost: Option<f64>,
        /// Some reply had no known price, so `cost` is a lower bound.
        #[serde(skip_serializing_if = "std::ops::Not::not")]
        cost_incomplete: bool,
        /// Queued messages that never entered the conversation. They belong to this prompt only.
        #[serde(skip_serializing_if = "Undelivered::is_empty")]
        undelivered: Undelivered,
    },
}

/// What was queued while something ran and is handed back when it ends, in the order sent.
#[derive(Clone, Debug, Default, Serialize, PartialEq, Eq)]
pub struct Undelivered {
    pub steering: Vec<String>,
    pub follow_up: Vec<String>,
}

impl Undelivered {
    pub fn is_empty(&self) -> bool {
        self.steering.is_empty() && self.follow_up.is_empty()
    }

    pub fn into_texts(self) -> impl Iterator<Item = String> {
        self.steering.into_iter().chain(self.follow_up)
    }
}

/// A normal command may fail as part of investigation. A user-supplied check
/// is a separate condition for accepting the finished turn.
#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Verification {
    NotRequested,
    Skipped,
    Passed,
    Failed,
    Cancelled,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Completed,
    Cancelled,
    Failed,
    Refused,
    /// The reply reached the model's output limit.
    CutOff,
    /// `--max-turns` was reached.
    Limit,
}

#[derive(Clone, Debug)]
pub enum Decision {
    Once,
    /// Allow this tool until the session closes.
    Always,
    Deny(String),
}

#[derive(Default)]
struct Shared {
    steering: VecDeque<String>,
    following: VecDeque<String>,
    approvals: HashMap<String, oneshot::Sender<Decision>>,
    cancel: CancellationToken,
}

/// Talks to a running agent from the user interface.
#[derive(Clone, Default)]
pub struct Control(Arc<Mutex<Shared>>);

impl Control {
    fn with<T>(&self, f: impl FnOnce(&mut Shared) -> T) -> T {
        // A poisoned queue is still a valid queue.
        f(&mut self.0.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Deliver after the calls that are running now, before the next request.
    pub fn steer(&self, text: String) {
        self.with(|s| s.steering.push_back(text));
    }

    /// Deliver when the agent would otherwise stop.
    pub fn follow(&self, text: String) {
        self.with(|s| s.following.push_back(text));
    }

    pub fn queued(&self) -> (Vec<String>, Vec<String>) {
        self.with(|s| (s.steering.iter().cloned().collect(), s.following.iter().cloned().collect()))
    }

    /// Take back everything that has not been delivered. Whoever ends an operation calls this,
    /// so that nothing queued for it reaches the next one.
    pub fn take_back(&self) -> Undelivered {
        self.with(|s| Undelivered {
            steering: s.steering.drain(..).collect(),
            follow_up: s.following.drain(..).collect(),
        })
    }

    pub fn answer(&self, id: &str, decision: Decision) -> bool {
        self.with(|s| s.approvals.remove(id)).is_some_and(|reply| reply.send(decision).is_ok())
    }

    pub fn abort(&self) {
        self.with(|s| {
            s.cancel.cancel();
            s.approvals.clear();
        });
    }

    fn begin(&self) -> CancellationToken {
        self.with(|s| {
            s.cancel = CancellationToken::new();
            s.cancel.clone()
        })
    }
}

pub struct Setup {
    pub home: PathBuf,
    pub cwd: PathBuf,
    pub registry: Registry,
    pub model: Model,
    pub thinking: Thinking,
    pub approve: Approve,
    /// Nobody can answer, so calls that need approval are refused.
    pub unattended: bool,
    pub prompt: prompt::Options,
    pub max_turns: Option<u32>,
    pub check: Option<String>,
    pub session: Session,
}

pub struct Agent {
    pub home: PathBuf,
    pub registry: Registry,
    pub model: Model,
    pub thinking: Thinking,
    pub approve: Approve,
    pub session: Session,
    pub tools: Arc<Toolbox>,
    pub options: prompt::Options,
    pub control: Control,
    unattended: bool,
    max_turns: Option<u32>,
    check: Option<String>,
    allowed: BTreeSet<String>,
    http: reqwest::Client,
    events: mpsc::UnboundedSender<Event>,
    system: String,
    /// The server refused earlier reasoning under this prefix.
    forget: Option<String>,
    /// An automatic summary was rejected. Trying again for every reply would only cost more.
    summary_failed: bool,
}

enum Ready {
    Answered(Output),
    Run(Permit),
}

impl Agent {
    pub async fn new(setup: Setup, events: mpsc::UnboundedSender<Event>) -> Outcome<Self> {
        let settings = &setup.registry.settings;
        let secrets = setup.registry.secrets.clone();
        // Reading the system certificates takes a while, so the process does it once.
        let http = setup.registry.http();
        let (servers, problems) = Servers::start(&settings.mcp, &setup.cwd, &secrets).await;
        for text in problems {
            let _ = events.send(Event::Notice { text });
        }
        let tools = Toolbox::new(
            setup.cwd,
            settings.tools.clone(),
            secrets,
            servers,
            settings.commands.clone(),
        )
        .map_err(Fault::failed)?;
        let thinking = setup.model.clamp(setup.thinking);
        let mut agent = Self {
            home: setup.home,
            registry: setup.registry,
            model: setup.model.into_selection(),
            thinking,
            approve: setup.approve,
            session: setup.session,
            tools: Arc::new(tools),
            options: setup.prompt,
            control: Control::default(),
            unattended: setup.unattended,
            max_turns: setup.max_turns,
            check: setup.check,
            allowed: BTreeSet::new(),
            http,
            events,
            system: String::new(),
            forget: None,
            summary_failed: false,
        };
        agent.refresh();
        agent.record_settings()?;
        Ok(agent)
    }

    fn emit(&self, event: Event) {
        let _ = self.events.send(event);
    }

    /// Read instructions and skills again. Only called between prompts, so that a running
    /// conversation keeps its cached prefix.
    pub fn refresh(&mut self) {
        self.system = prompt::system(&self.home, &self.tools, &self.model.name(), &self.options);
    }

    fn record_settings(&mut self) -> Outcome<()> {
        if self.model.id.is_empty() {
            return Ok(());
        }
        if self.session.model().as_deref() != Some(&self.model.name()) {
            self.session.note(Kind::Model { model: self.model.name() })?;
        }
        if self.session.thinking() != Some(self.thinking) {
            self.session.note(Kind::Thinking { level: self.thinking })?;
        }
        Ok(())
    }

    pub fn reload_models(&mut self) -> Outcome<()> {
        self.registry.reload_models(self.options.trusted.then_some(self.tools.cwd.as_path()))
    }

    /// Keep the current provider, model id and effort when refreshing their definitions.
    pub async fn reload(&mut self) -> Outcome<()> {
        self.reload_models()?;
        if self.model.id.is_empty() {
            self.refresh();
            return Ok(());
        }
        self.registry.refresh_catalog(&self.model.provider).await?;
        self.reload_selection().await
    }

    fn clear_selection(&mut self) {
        self.model = Model::unselected();
        self.thinking = Thinking::Off;
        self.refresh();
    }

    async fn reload_selection(&mut self) -> Outcome<()> {
        let current = self.model.name();
        let resolved = match self.registry.provider_name(&self.model.provider) {
            Ok(_) => self.registry.resolve(&current).await,
            Err(error) => Err(error),
        };
        match resolved {
            Ok(model) => self.activate(model, Some(self.thinking)),
            Err(error) => {
                self.clear_selection();
                Err(error)
            },
        }
    }

    /// The account may offer a different set of models after signing in again.
    pub async fn signed_in(&mut self, provider: &str) -> Outcome<()> {
        self.reload_models()?;
        if self.model.id.is_empty() {
            let name = self.registry.provider_name(provider)?;
            let model = self.registry.resolve(&name).await?;
            self.activate(model, None)?;
        } else if self.model.provider == provider {
            self.reload_selection().await?;
        }
        Ok(())
    }

    /// Logging out must not silently redirect this conversation to a different provider.
    pub fn logout(&mut self, name: &str) -> Outcome<bool> {
        let removed = super::auth::remove(&self.home, name)?;
        self.registry.clear_key_cache();
        self.reload_models()?;
        if self.model.provider == name && !self.registry.ready().contains(&self.model.provider) {
            self.clear_selection();
        }
        Ok(removed)
    }

    /// A pattern as `--model` takes it, such as `sonnet` or `openai/gpt-5:high`.
    pub async fn set_model(&mut self, pattern: &str) -> Outcome<()> {
        self.select_model(pattern, None).await
    }

    pub async fn select_model(&mut self, pattern: &str, provider: Option<&str>) -> Outcome<()> {
        self.reload_models()?;
        if let Ok(name) = self.registry.provider_name(provider.unwrap_or(pattern)) {
            self.registry.discover_catalog(&name).await?;
        }
        let (model, level) = self.registry.find(pattern, provider).await?;
        self.activate(model, level)
    }

    fn activate(&mut self, model: Model, level: Option<Thinking>) -> Outcome<()> {
        let preferred = self.registry.settings.model_thinking_levels.get(&model.name()).copied();
        self.thinking =
            model.clamp(level.or(preferred).or(self.registry.settings.thinking).unwrap_or(
                if self.model.id.is_empty() { Thinking::default() } else { self.thinking },
            ));
        self.model = model.into_selection();
        self.refresh();
        self.record_settings()
    }

    /// Returns whether the switch used a scope, or None if there was no other choice.
    pub async fn cycle_model(&mut self, backward: bool) -> Outcome<Option<bool>> {
        self.reload_models()?;
        let mut choices = self.registry.scoped_models()?;
        let scoped = !choices.is_empty();
        if !scoped {
            choices = self
                .registry
                .available_models("")
                .await?
                .into_iter()
                .map(|id| (id, None))
                .collect();
        }
        let count = choices.len();
        let current = self.model.name();
        if count == 0 || count == 1 && choices[0].0 == current {
            return Ok(None);
        }
        let next = match choices.iter().position(|(name, _)| *name == current) {
            Some(i) if backward => (i + count - 1) % count,
            Some(i) => (i + 1) % count,
            None if backward => count - 1,
            None => 0,
        };
        let (name, level) = &choices[next];
        let model = self.registry.resolve(name).await?;
        self.activate(model, *level)?;
        Ok(Some(scoped))
    }

    pub fn cycle_thinking(&mut self) -> Outcome<Option<Thinking>> {
        let levels = self.model.thinking_levels();
        if levels.len() < 2 {
            return Ok(None);
        }
        let next = levels.iter().find(|&&l| l > self.thinking).copied().unwrap_or(levels[0]);
        self.set_thinking(next)?;
        Ok(Some(next))
    }

    pub fn set_thinking(&mut self, level: Thinking) -> Outcome<()> {
        self.thinking = self.model.clamp(level);
        self.record_settings()
    }

    /// Start an empty conversation with the current settings.
    pub fn fresh(&mut self) -> Outcome<()> {
        self.session = self.session.sibling(&self.home, None)?;
        self.allowed.clear();
        self.forget = None;
        self.refresh();
        self.record_settings()
    }

    /// Continue in another session, with its model where that still works.
    pub async fn switch(&mut self, session: Session) -> Outcome<()> {
        let model = session.model();
        let thinking = session.thinking();
        self.session = session;
        self.allowed.clear();
        self.forget = None;
        if let Some(name) = model.filter(|name| *name != self.model.name()) {
            match self.registry.resolve(&name).await {
                Ok(model) => self.model = model.into_selection(),
                Err(error) => self.emit(Event::Notice {
                    text: format!("{name} is unavailable ({error}), using {}", self.model.name()),
                }),
            }
        }
        if self.session.model().as_deref() == Some(&self.model.name()) {
            self.thinking = self.model.clamp(thinking.unwrap_or(self.thinking));
        }
        self.refresh();
        self.record_settings()
    }

    fn prefix(&self, epoch: &str) -> String {
        let tools = Value::from(self.tools.definitions()).to_string();
        digest(format!("{epoch}\n{tools}\n{}", self.system))[..16].to_owned()
    }

    /// Tokens of the next request and the model's window.
    pub fn context_size(&self) -> (u64, u64) {
        let context = self.session.context();
        (self.measure(&context), self.model.context_window)
    }

    fn measure(&self, context: &Context) -> u64 {
        let overhead = compact::text_tokens(&self.system)
            + compact::text_tokens(&Value::from(self.tools.definitions()).to_string());
        compact::context_tokens(&context.messages, &self.prefix(&context.epoch), overhead)
    }

    pub fn total(&self) -> Totals {
        self.session.totals_since(0)
    }

    /// Run one prompt to its end. Problems are reported in the last event.
    pub async fn prompt(&mut self, content: Vec<Block>) -> Status {
        let cancel = self.control.begin();
        self.emit(Event::PromptStarted);
        self.summary_failed = false;
        let at = self.session.position();
        let mut requests = 0;
        let mut result = self.drive(content, &cancel, &mut requests).await;
        if cancel.is_cancelled() {
            result = Err(Fault::Aborted);
        }
        let verification = match &self.check {
            None => Verification::NotRequested,
            Some(_) if !matches!(result, Ok(Status::Completed)) => Verification::Skipped,
            Some(command) => {
                self.emit(Event::Notice { text: "Running the required check".into() });
                let output = shell::shell(
                    &self.tools.cwd,
                    command,
                    Some(600.0),
                    &self.tools.secrets,
                    &cancel,
                    Arc::new(|_| ()),
                )
                .await
                .unwrap_or_else(Output::error);
                if cancel.is_cancelled() {
                    result = Err(Fault::Aborted);
                    Verification::Cancelled
                } else if output.error {
                    result = Err(Fault::failed(format!(
                        "Required check failed\n{}",
                        text_of(&output.content)
                    )));
                    Verification::Failed
                } else {
                    self.emit(Event::Notice { text: "Required check passed".into() });
                    Verification::Passed
                }
            },
        };
        let (status, error) = match result {
            Ok(status) => (status, None),
            Err(Fault::Aborted) => (Status::Cancelled, None),
            Err(error) => (Status::Failed, Some(self.tools.secrets.hide(&error.to_string()))),
        };
        let Totals { usage, cost, cost_incomplete } = self.session.totals_since(at);
        // Nothing may be awaited between this and the return, or a late message would stay queued.
        let undelivered = self.control.take_back();
        self.emit(Event::PromptFinished {
            status,
            verification,
            error,
            requests,
            usage,
            cost,
            cost_incomplete,
            undelivered,
        });
        status
    }

    fn accept(&mut self, content: Vec<Block>) -> Outcome<()> {
        let text = text_of(&content);
        self.session.append(Kind::Message { message: Message::User { content } })?;
        self.emit(Event::User { text });
        Ok(())
    }

    async fn drive(
        &mut self,
        content: Vec<Block>,
        cancel: &CancellationToken,
        requests: &mut u32,
    ) -> Outcome<Status> {
        if self.model.id.is_empty() {
            return Err(Fault::failed("choose a model with /login and /model"));
        }
        self.accept(content)?;
        let mut blocked = 0;
        loop {
            // Checked first, because a message accepted now would have no request to carry it.
            if self.max_turns.is_some_and(|max| *requests >= max) {
                return Ok(Status::Limit);
            }
            // A message leaves its queue only once it is saved.
            while let Some(text) = self.control.with(|s| s.steering.front().cloned()) {
                self.accept(self.attach(&text))?;
                self.control.with(|s| s.steering.pop_front());
            }
            let reply = self.ask(cancel).await?;
            *requests += 1;
            let calls: Vec<_> = reply
                .calls()
                .map(|(id, name, args, invalid)| {
                    (id.to_owned(), name.to_owned(), args.clone(), invalid.map(str::to_owned))
                })
                .collect();
            let stop = reply.stop;
            self.session.append(Kind::Message { message: Message::Assistant(reply) })?;
            if stop == StopReason::Aborted {
                return Err(Fault::Aborted);
            }
            if stop == StopReason::Refusal {
                return Ok(Status::Refused);
            }
            if !calls.is_empty() {
                self.act(calls, stop == StopReason::Length, cancel).await?;
                if cancel.is_cancelled() {
                    return Err(Fault::Aborted);
                }
                continue;
            }
            if self.control.with(|s| !s.steering.is_empty()) {
                continue;
            }
            if stop == StopReason::Length {
                return Ok(Status::CutOff);
            }
            if let Some(text) = self.before_finish(cancel).await? {
                if blocked >= 3 {
                    return Err(Fault::failed(format!(
                        "before_finish still blocks completion after 3 retries: {text}"
                    )));
                }
                blocked += 1;
                self.accept(vec![Block::text(text)])?;
                continue;
            }
            // The hook may have taken a while.
            if self.control.with(|s| !s.steering.is_empty()) {
                continue;
            }
            let Some(text) = self.control.with(|s| s.following.front().cloned()) else {
                return Ok(Status::Completed);
            };
            if self.max_turns.is_some_and(|max| *requests >= max) {
                return Ok(Status::Limit);
            }
            self.accept(self.attach(&text))?;
            self.control.with(|s| s.following.pop_front());
        }
    }

    /// Pictures named as `@path` travel with the message. Other files are read on demand.
    pub fn attach(&self, text: &str) -> Vec<Block> {
        let mut content = vec![Block::text(text)];
        for word in text.split_whitespace().filter_map(|word| word.strip_prefix('@')) {
            let path = self.tools.path(word);
            if path.is_file()
                && let Ok(Some(image)) = super::tools::picture(&path)
            {
                content.push(image);
            }
        }
        content
    }

    /// One reply, with retries, and with compaction when the conversation is too long.
    async fn ask(&mut self, cancel: &CancellationToken) -> Outcome<Assistant> {
        let settings = self.registry.settings.compaction;
        let mut context = self.session.context();
        let limit = self.model.context_window.saturating_sub(self.reserve());
        if settings.enabled && !self.summary_failed && self.measure(&context) > limit {
            match self.compact_context("threshold", "", cancel).await {
                Ok(_) => context = self.session.context(),
                Err(Fault::Aborted) => return Err(Fault::Aborted),
                // The request may still fit. If not, the overflow below is reported.
                Err(error) => self.emit(Event::Notice { text: error.to_string() }),
            }
        }
        let mut attempt = 0;
        let mut compacted = false;
        loop {
            match self.request(&context, cancel).await {
                Err(Fault::Overflow(_)) if settings.enabled && !compacted => {
                    compacted = true;
                    self.compact_context("overflow", "", cancel).await?;
                    context = self.session.context();
                },
                Err(Fault::Failed(text))
                    if self.forget.is_none()
                        && text.contains("thinking")
                        && text.contains("signature") =>
                {
                    self.forget = Some(self.prefix(&context.epoch));
                },
                Err(Fault::Transient { message, after }) => {
                    let delay = self.backoff(attempt, after, message)?;
                    attempt += 1;
                    pause(delay, cancel).await?;
                },
                other => return other,
            }
        }
    }

    fn backoff(&self, attempt: u32, after: Option<Duration>, error: String) -> Outcome<Duration> {
        let retry = self.registry.settings.retry;
        let delay = after.unwrap_or_else(|| Duration::from_millis(retry.base_ms << attempt.min(8)));
        if attempt >= retry.max || delay > Duration::from_secs(120) {
            return Err(Fault::failed(error));
        }
        self.emit(Event::Retry {
            attempt: attempt + 1,
            delay_ms: delay.as_millis() as u64,
            error: self.tools.secrets.hide(&error),
        });
        Ok(delay)
    }

    fn reserve(&self) -> u64 {
        // Small windows can't spare the usual reserve.
        self.registry.settings.compaction.reserve_tokens.min(self.model.context_window / 4)
    }

    async fn request(&self, context: &Context, cancel: &CancellationToken) -> Outcome<Assistant> {
        let used = self.measure(context);
        let window = self.model.context_window;
        self.emit(Event::ModelStarted {
            model: self.model.name(),
            context_tokens: used,
            context_window: window,
        });
        let prefix = self.prefix(&context.epoch);
        let tools = self.tools.definitions();
        let request = Request {
            session: &self.session.header.id,
            system: &self.system,
            messages: &context.messages,
            tools: &tools,
            thinking: self.thinking,
            max_output: self.model.output_budget(used),
            prefix: &prefix,
            forget_thinking: self.forget.as_ref() == Some(&prefix),
        };
        let mut partial = String::new();
        let events = self.events.clone();
        let mut sink = |delta: Delta| {
            let event = match delta {
                Delta::Text(delta) => {
                    partial.push_str(&delta);
                    Event::Text { delta }
                },
                Delta::Thinking(delta) => Event::Thinking { delta },
                Delta::Call { name, bytes } => Event::CallDelta { name, bytes },
            };
            let _ = events.send(event);
        };
        let reply =
            provider::stream(&self.http, &self.registry, &self.model, &request, cancel, &mut sink)
                .await;
        match reply {
            Ok(mut message) => {
                message.cost = self.model.price(&message.usage);
                self.emit(Event::Reply { message: message.clone() });
                Ok(message)
            },
            Err(Fault::Aborted) if !partial.trim().is_empty() => {
                // Keep what the user already saw. The caller stops at the same token.
                Ok(Assistant {
                    signatures: Default::default(),
                    api: None,
                    provider_thinking_level: None,
                    content: vec![Block::text(partial)],
                    model: self.model.name(),
                    usage: Usage::default(),
                    stop: StopReason::Aborted,
                    error: None,
                    prefix: String::new(),
                    cost: None,
                })
            },
            Err(error) => Err(error),
        }
    }

    pub async fn compact(&mut self, instructions: &str) -> Outcome<u64> {
        let cancel = self.control.begin();
        self.compact_context("manual", instructions, &cancel).await
    }

    async fn compact_context(
        &mut self,
        reason: &'static str,
        instructions: &str,
        cancel: &CancellationToken,
    ) -> Outcome<u64> {
        let context = self.session.context();
        let before = self.measure(&context);
        let window = self.model.context_window;
        let keep = match reason {
            "manual" => 2000,
            _ => self.registry.settings.compaction.keep_recent_tokens,
        };
        let at = compact::cut(&context, keep.min(window / 4))
            .ok_or_else(|| Fault::failed("There is nothing to compact yet."))?;
        self.emit(Event::CompactionStarted { reason });
        self.summary_failed = true;
        let output = (self.reserve() * 4 / 5).max(1024).min(self.model.max_output);
        let room = window.saturating_sub(output + window / 10 + 2000).max(1000);
        let job = compact::job(&context, at, instructions, room);
        let messages = [Message::user(job.prompt)];
        let request = Request {
            session: &self.session.header.id,
            system: compact::SYSTEM,
            messages: &messages,
            tools: &[],
            thinking: Thinking::Off,
            max_output: output,
            prefix: "",
            forget_thinking: true,
        };
        let mut attempt = 0;
        let reply = loop {
            let mut quiet = |_| ();
            match provider::stream(
                &self.http,
                &self.registry,
                &self.model,
                &request,
                cancel,
                &mut quiet,
            )
            .await
            {
                Err(Fault::Transient { message, after }) => {
                    let delay = self.backoff(attempt, after, message)?;
                    attempt += 1;
                    pause(delay, cancel).await?;
                },
                other => break other?,
            }
        };
        let text = reply.text();
        // Later requests see only the summary, so anything but a complete one is refused.
        let problem = match reply.stop {
            _ if reply.calls().next().is_some() => Some("contained a tool call"),
            StopReason::Length => Some("reached the output limit"),
            StopReason::Refusal => Some("was refused by the model"),
            StopReason::End if text.trim().is_empty() => Some("was empty"),
            StopReason::End => None,
            _ => Some("ended unexpectedly"),
        };
        if let Some(problem) = problem {
            let usage = reply.usage;
            return Err(Fault::failed(format!(
                "The summary {problem}. Nothing was changed. This attempt used {} input and {} \
                 output tokens that the session totals leave out.",
                usage.input + usage.cache_read + usage.cache_write,
                usage.output
            )));
        }
        let summary = format!("{}{}", text.trim(), job.files);
        let cost = self.model.price(&reply.usage);
        self.session.append(Kind::Compaction {
            summary: summary.clone(),
            keep: Some(context.sources[at].clone()),
            tokens_before: before,
            usage: reply.usage,
            cost,
        })?;
        self.forget = None;
        self.summary_failed = false;
        self.emit(Event::CompactionFinished {
            tokens_before: before,
            summary,
            usage: reply.usage,
            cost,
        });
        Ok(before)
    }

    /// Decide about every call, run the approved ones and save the results in order.
    async fn act(
        &mut self,
        calls: Vec<(String, String, Value, Option<String>)>,
        cut_off: bool,
        cancel: &CancellationToken,
    ) -> Outcome<()> {
        let mut ready = VecDeque::new();
        for (id, name, args, invalid) in calls {
            let state = if cancel.is_cancelled() {
                Ready::Answered(Output::error("cancelled"))
            } else if cut_off {
                Ready::Answered(Output::error(
                    "The reply reached the output limit, so this call may be incomplete and was \
                     not run. Send it again in smaller pieces.",
                ))
            } else if let Some(problem) = invalid {
                Ready::Answered(Output::error(format!("Invalid arguments: {problem}")))
            } else if !self.tools.has(&name) {
                Ready::Answered(Output::error(format!("Tool {name} not found")))
            } else {
                match self.permit(&id, &name, &args, cancel).await {
                    Ok(permit) => Ready::Run(permit),
                    Err(reason) => Ready::Answered(Output::error(reason)),
                }
            };
            ready.push_back((id, name, args, state));
        }
        while !ready.is_empty() {
            // File changes run alone and in order. Everything else runs together.
            let solo = |name: &str, state: &Ready| {
                matches!(state, Ready::Run(_)) && matches!(name, "edit" | "write")
            };
            let mut batch = vec![ready.pop_front()];
            if !batch[0].as_ref().is_some_and(|(_, name, _, state)| solo(name, state)) {
                while ready.front().is_some_and(|(_, name, _, state)| !solo(name, state)) {
                    batch.push(ready.pop_front());
                }
            }
            self.run_batch(batch.into_iter().flatten().collect(), cancel).await?;
        }
        Ok(())
    }

    async fn run_batch(
        &mut self,
        batch: Vec<(String, String, Value, Ready)>,
        cancel: &CancellationToken,
    ) -> Outcome<()> {
        let mut tasks = JoinSet::new();
        let mut names = Vec::new();
        let mut results: Vec<Option<Output>> = Vec::new();
        for (index, (id, name, arguments, state)) in batch.into_iter().enumerate() {
            let state = if cancel.is_cancelled() && matches!(state, Ready::Run(_)) {
                Ready::Answered(Output::error("cancelled"))
            } else {
                state
            };
            self.emit(Event::ToolStarted {
                id: id.clone(),
                tool: name.clone(),
                arguments: arguments.clone(),
            });
            results.push(None);
            match state {
                Ready::Answered(output) => {
                    self.finished(&id, &name, &output);
                    results[index] = Some(output);
                },
                Ready::Run(permit) => {
                    let (name, args) = (name.clone(), arguments);
                    let tools = self.tools.clone();
                    let hooks = self.registry.settings.hooks.after_tool.clone();
                    let (events, token, id) = (self.events.clone(), cancel.clone(), id.clone());
                    tasks.spawn(async move {
                        let sender = events.clone();
                        let call = id.clone();
                        let progress = Arc::new(move |text: String| {
                            let _ = sender.send(Event::ToolProgress { id: call.clone(), text });
                        });
                        let mut output = tools
                            .clone()
                            .run(&name, args.clone(), permit, token.clone(), progress)
                            .await;
                        for hook in matching(&hooks, &name) {
                            if token.is_cancelled() {
                                break;
                            }
                            let input = json!({"event":"after_tool","tool":name,"arguments":args,
                                "error":output.error,"text":text_of(&output.content),
                                "cwd":tools.cwd});
                            let run = shell::pipe(
                                &tools.cwd,
                                &hook.command,
                                &input,
                                &tools.secrets,
                                &token,
                            )
                            .await;
                            let text = match run {
                                Ok(done) => done.stdout,
                                Err(error) => error,
                            };
                            if !text.trim().is_empty() {
                                let text = tools.secrets.hide(text.trim());
                                output.content.push(Block::text(format!("[hook] {text}")));
                            }
                        }
                        (index, output)
                    });
                },
            }
            names.push((id, name));
        }
        let mut saved = 0;
        loop {
            while let Some(output) = results.get_mut(saved).and_then(Option::take) {
                let (id, name) = names[saved].clone();
                let message = Message::ToolResult {
                    id,
                    name,
                    content: output.content,
                    error: output.error,
                    details: output.details,
                };
                self.session.append(Kind::Message { message })?;
                saved += 1;
            }
            if saved == names.len() {
                return Ok(());
            }
            match tasks.join_next().await {
                Some(Ok((index, output))) => {
                    self.finished(&names[index].0, &names[index].1, &output);
                    results[index] = Some(output);
                },
                // Results that are missing are completed when the context is built.
                _ => return Err(Fault::failed("a tool stopped unexpectedly")),
            }
        }
    }

    fn finished(&self, id: &str, name: &str, output: &Output) {
        self.emit(Event::ToolFinished {
            id: id.into(),
            tool: name.into(),
            error: output.error,
            text: text_of(&output.content),
            details: output.details.clone(),
        });
    }

    async fn permit(
        &mut self,
        id: &str,
        name: &str,
        args: &Value,
        cancel: &CancellationToken,
    ) -> Result<Permit, String> {
        for hook in matching(&self.registry.settings.hooks.before_tool, name) {
            let input = json!({"event":"before_tool","tool":name,"arguments":args,
                "cwd":self.tools.cwd});
            // A guard that can't run must not let the call through.
            let done =
                shell::pipe(&self.tools.cwd, &hook.command, &input, &self.tools.secrets, cancel)
                    .await
                    .map_err(|e| format!("Blocked because a hook failed: {e}"))?;
            match done.code {
                Some(0) => (),
                Some(2) => return Err(format!("Blocked by a hook: {}", done.stderr.trim())),
                code => self.emit(Event::Notice {
                    text: format!("hook {} exited with {code:?}", hook.command.join(" ")),
                }),
            }
        }
        let risk = self.tools.risk(name, args);
        let free = match self.approve {
            Approve::All => true,
            Approve::Edits => risk != Risk::Run,
            Approve::Ask => risk == Risk::Read,
        };
        // A blanket answer for edits covers only files inside the workspace.
        let outside = matches!(name, "edit" | "write") && risk == Risk::Run;
        if free || self.allowed.contains(name) && !outside {
            return Ok(if matches!(name, "write" | "edit") && self.approve != Approve::All {
                Permit::Workspace
            } else {
                Permit::Unrestricted
            });
        }
        if self.unattended {
            return Err("This call needs approval and nobody can give it in this run. The user \
                        can start again with --approve all."
                .into());
        }
        let (permit, preview) =
            self.tools.review(name, args).await.map_err(|e| self.tools.secrets.hide(&e))?;
        if cancel.is_cancelled() {
            return Err("cancelled".into());
        }
        let (send, receive) = oneshot::channel();
        self.control.with(|s| s.approvals.insert(id.to_owned(), send));
        self.emit(Event::Approval {
            id: id.into(),
            tool: name.into(),
            arguments: args.clone(),
            preview,
        });
        let decision = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err("cancelled".into()),
            decision = receive => decision.map_err(|_| "cancelled".to_owned())?,
        };
        match decision {
            Decision::Once => Ok(permit),
            Decision::Always => {
                self.allowed.insert(name.into());
                Ok(permit)
            },
            Decision::Deny(reason) if reason.trim().is_empty() => {
                Err("The user declined this call. Do not retry it unchanged.".into())
            },
            Decision::Deny(reason) => {
                Err(format!("The user declined this call and said: {}", reason.trim()))
            },
        }
    }

    async fn before_finish(&self, cancel: &CancellationToken) -> Outcome<Option<String>> {
        for hook in &self.registry.settings.hooks.before_finish {
            let input = json!({"event":"before_finish","cwd":self.tools.cwd});
            let run =
                shell::pipe(&self.tools.cwd, &hook.command, &input, &self.tools.secrets, cancel);
            match run.await {
                Ok(done) if done.code == Some(2) => {
                    return Ok(Some(format!(
                        "A check that runs before you finish reported:\n{}",
                        self.tools.secrets.hide(done.stderr.trim())
                    )));
                },
                Ok(done) if done.code.is_none() => {
                    return Err(Fault::failed("before_finish terminated by a signal"));
                },
                Ok(_) => (),
                Err(error) => return Err(Fault::failed(format!("before_finish: {error}"))),
            }
        }
        Ok(None)
    }

    /// Run the user's own command. The model sees it only if `share` is set.
    pub async fn user_shell(&mut self, command: &str, share: bool) -> Outcome<()> {
        let cancel = self.control.begin();
        let id = format!("user-{}", &crate::state::nonce()?[..8]);
        let arguments = json!({"command":command});
        self.emit(Event::ToolStarted { id: id.clone(), tool: "bash".into(), arguments });
        let (events, call) = (self.events.clone(), id.clone());
        let progress = Arc::new(move |text: String| {
            let _ = events.send(Event::ToolProgress { id: call.clone(), text });
        });
        let secrets = &self.tools.secrets;
        let output = shell::shell(&self.tools.cwd, command, None, secrets, &cancel, progress)
            .await
            .unwrap_or_else(Output::error);
        self.finished(&id, "bash", &output);
        if share {
            let text = secrets.hide(&text_of(&output.content));
            let message = Message::user(format!("I ran this command:\n$ {command}\n{text}"));
            self.session.append(Kind::Message { message })?;
        }
        Ok(())
    }
}

fn matching<'a>(hooks: &'a [Hook], name: &'a str) -> impl Iterator<Item = &'a Hook> {
    hooks.iter().filter(move |hook| hook.tool == "*" || hook.tool == name)
}

async fn pause(delay: Duration, cancel: &CancellationToken) -> Outcome<()> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(Fault::Aborted),
        _ = tokio::time::sleep(delay) => Ok(()),
    }
}
