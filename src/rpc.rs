//! JSON lines on stdin and stdout, for editors and other programs.

use std::path::{Path, PathBuf};

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::agent::{Agent, Decision, Event, Status, Undelivered};
use super::config::{Approve, Model, Thinking, ThinkingStyle};
use super::message::{Fault, Outcome};
use super::session::{Kind, Session, Totals, list, locate};
use super::{export, prompt};

/// The wire version is independent of the binary and the on-disk transcript.
pub const PROTOCOL_VERSION: u32 = 1;
const CAPABILITIES: &[&str] = &[
    "streaming",
    "approvals",
    "abort",
    "steering",
    "sessions",
    "model_selection",
    "compaction",
    "verification",
];

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Command {
    Prompt {
        message: String,
    },
    Steer {
        message: String,
    },
    FollowUp {
        message: String,
    },
    Abort,
    Approve {
        call: String,
        #[serde(default)]
        always: bool,
    },
    Deny {
        call: String,
        #[serde(default)]
        reason: String,
    },
    GetState,
    GetMessages,
    GetTree,
    GetCommands,
    GetAvailableModels,
    ListModels {
        provider: Option<String>,
    },
    ListSessions {
        #[serde(default)]
        all: bool,
    },
    SetModel {
        #[serde(alias = "modelId")]
        model: String,
        provider: Option<String>,
    },
    CycleModel {
        #[serde(default)]
        backward: bool,
    },
    #[serde(alias = "set_thinking_level")]
    SetThinking {
        level: Thinking,
    },
    CycleThinkingLevel,
    SetApprove {
        mode: Approve,
    },
    SetName {
        name: String,
    },
    Compact {
        #[serde(default)]
        instructions: String,
    },
    NewSession,
    OpenSession {
        session: String,
    },
    Rewind {
        entry: String,
    },
    Fork {
        entry: Option<String>,
    },
    Bash {
        command: String,
    },
    Export {
        path: PathBuf,
    },
    Quit,
}

type Send<'a> = &'a mut (dyn FnMut(&Value) -> std::io::Result<()> + 'a);

fn gone(_: std::io::Error) -> Fault {
    Fault::failed("the controlling program closed the connection")
}

pub fn state(agent: &Agent, busy: bool) -> Value {
    let (used, window) = agent.context_size();
    let Totals { usage, cost, cost_incomplete } = agent.total();
    let (steering, following) = agent.control.queued();
    let mut state = json!({"busy":busy,"session":agent.session.header.id,"file":agent.session.path,
        "name":agent.session.name(),"cwd":agent.tools.cwd,"model":agent.model.name(),
        "thinking":agent.thinking,"thinking_levels":agent.model.thinking_levels(),"approve":agent.approve,"context_tokens":used,
        "context_window":window,"usage":usage,"cost":cost,
        "steering":steering,"following":following});
    if cost_incomplete {
        state["cost_incomplete"] = true.into();
    }
    state
}

/// Slash commands that expand to a prompt.
pub fn commands(agent: &Agent) -> Vec<Value> {
    let (home, cwd, trusted) = (&agent.home, &agent.tools.cwd, agent.options.trusted);
    let mut out: Vec<Value> = prompt::templates(home, cwd, trusted)
        .into_iter()
        .map(|t| json!({"command":format!("/{}", t.name),"description":t.description}))
        .collect();
    out.extend(
        prompt::skills(home, cwd, trusted)
            .into_iter()
            .map(|s| json!({"command":format!("/skill:{}", s.name),"description":s.description})),
    );
    out
}

/// Expand `/template args` and `/skill:name args`. `None` means that the text is not one of them.
pub fn expand(agent: &Agent, text: &str) -> Outcome<Option<String>> {
    let Some(rest) = text.trim().strip_prefix('/') else { return Ok(None) };
    let (name, args) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
    let (home, cwd, trusted) = (&agent.home, &agent.tools.cwd, agent.options.trusted);
    if let Some(name) = name.strip_prefix("skill:") {
        let skills = prompt::skills(home, cwd, trusted);
        return match skills.iter().find(|s| s.name == name) {
            Some(skill) => prompt::invoke(skill, args).map(Some),
            None => Err(Fault::failed(format!("no skill named {name}"))),
        };
    }
    let templates = prompt::templates(home, cwd, trusted);
    templates.iter().find(|t| t.name == name).map(|t| prompt::expand(t, args)).transpose()
}

struct Wrapped {
    id: Value,
    command: Command,
}

fn decode(line: &str) -> Result<Wrapped, (Value, String)> {
    let value: Value =
        serde_json::from_str(line).map_err(|e| (Value::Null, format!("invalid JSON: {e}")))?;
    let id = value["id"].clone();
    if let Some(version) = value.get("protocol_version")
        && version.as_u64() != Some(u64::from(PROTOCOL_VERSION))
    {
        return Err((id, format!("unsupported protocol_version, expected {PROTOCOL_VERSION}")));
    }
    match serde_json::from_value(value) {
        Ok(command) => Ok(Wrapped { id, command }),
        Err(e) => Err((id, e.to_string())),
    }
}

fn respond(send: Send<'_>, id: &Value, result: Outcome<Value>) -> Outcome<()> {
    respond_with(send, id, result, Undelivered::default())
}

/// Commands without a final event return their undelivered messages in the response.
fn respond_with(
    send: Send<'_>,
    id: &Value,
    result: Outcome<Value>,
    undelivered: Undelivered,
) -> Outcome<()> {
    let mut value = match result {
        Ok(data) => json!({"type":"response","id":id,"ok":true,"data":data}),
        Err(error) => json!({"type":"response","id":id,"ok":false,"error":error.to_string()}),
    };
    if !undelivered.is_empty() {
        value["undelivered"] = json!(undelivered);
    }
    send(&value).map_err(gone)
}

pub async fn serve(
    agent: &mut Agent,
    events: &mut mpsc::UnboundedReceiver<Event>,
    input: &mut mpsc::Receiver<String>,
    send: Send<'_>,
) -> Outcome<Status> {
    send(&json!({
        "type":"ready", "protocol_version":PROTOCOL_VERSION,
        "agent_version":env!("CARGO_PKG_VERSION"), "capabilities":CAPABILITIES,
        "state":state(agent, false)
    }))
    .map_err(gone)?;
    loop {
        let line = tokio::select! {
            biased;
            Some(event) = events.recv() => {
                send(&json!(event)).map_err(gone)?;
                continue;
            },
            line = input.recv() => line,
        };
        let Some(line) = line else { return Ok(Status::Completed) };
        if line.trim().is_empty() {
            continue;
        }
        let Wrapped { id, command } = match decode(&line) {
            Ok(command) => command,
            Err((id, error)) => {
                respond(send, &id, Err(Fault::Failed(error)))?;
                continue;
            },
        };
        match command {
            Command::Quit => {
                respond(send, &id, Ok(Value::Null))?;
                return Ok(Status::Completed);
            },
            Command::Prompt { message } => {
                let text = match expand(agent, &message) {
                    Ok(text) => text.unwrap_or(message),
                    Err(error) => {
                        respond(send, &id, Err(error))?;
                        continue;
                    },
                };
                respond(send, &id, Ok(Value::Null))?;
                let content = agent.attach(&text);
                let control = agent.control.clone();
                let work = agent.prompt(content);
                if !busy(work, &control, events, input, send).await? {
                    return Ok(Status::Cancelled);
                }
            },
            Command::Compact { instructions } => {
                let control = agent.control.clone();
                let mut result = Ok(0);
                let work = async { result = agent.compact(&instructions).await };
                let open = busy(work, &control, events, input, send).await?;
                let result = result.map(|n| json!({"tokens_before":n}));
                respond_with(send, &id, result, control.take_back())?;
                if !open {
                    return Ok(Status::Cancelled);
                }
            },
            Command::Bash { command } => {
                let control = agent.control.clone();
                let mut result = Ok(());
                let work = async { result = agent.user_shell(&command, true).await };
                let open = busy(work, &control, events, input, send).await?;
                respond_with(send, &id, result.map(|()| Value::Null), control.take_back())?;
                if !open {
                    return Ok(Status::Cancelled);
                }
            },
            other => {
                let result = simple(agent, other).await;
                respond(send, &id, result)?;
            },
        }
    }
}

/// Forward events and accept the commands that make sense while something runs. Returns false
/// once the controlling program has gone away and the work has stopped.
async fn busy<T>(
    work: impl Future<Output = T>,
    control: &super::agent::Control,
    events: &mut mpsc::UnboundedReceiver<Event>,
    input: &mut mpsc::Receiver<String>,
    send: Send<'_>,
) -> Outcome<bool> {
    tokio::pin!(work);
    let mut open = true;
    let mut broken = None;
    // A pipelined abort or EOF must target this turn's token. All three
    // operations install it in their first poll, before yielding to I/O.
    let mut done =
        std::future::poll_fn(|cx| std::task::Poll::Ready(work.as_mut().poll(cx).is_ready())).await;
    while !done {
        tokio::select! {
            biased;
            Some(event) = events.recv() => {
                if broken.is_none() && let Err(error) = send(&json!(event)) {
                    broken = Some(gone(error));
                    open = false;
                    control.abort();
                }
            },
            line = input.recv(), if open => match line {
                // Stop the work, then let it clean up.
                None => {
                    open = false;
                    control.abort();
                },
                Some(line) => {
                    let (id, result) = match decode(&line) {
                        Err((id, error)) => (id, Err(Fault::Failed(error))),
                        Ok(Wrapped { id, command }) => (id, running(control, command)),
                    };
                    if broken.is_none() && let Err(error) = respond(send, &id, result) {
                        broken = Some(error);
                        open = false;
                        control.abort();
                    }
                },
            },
            _ = &mut work => done = true,
        }
    }
    while let Ok(event) = events.try_recv() {
        if broken.is_none() {
            send(&json!(event)).map_err(gone)?;
        }
    }
    match broken {
        Some(error) => Err(error),
        None => Ok(open),
    }
}

fn running(control: &super::agent::Control, command: Command) -> Outcome<Value> {
    let answer = |call: &str, decision| {
        if control.answer(call, decision) {
            Ok(Value::Null)
        } else {
            Err(Fault::failed("no approval is waiting for this call"))
        }
    };
    match command {
        Command::Steer { message } => {
            control.steer(message);
            Ok(Value::Null)
        },
        Command::FollowUp { message } => {
            control.follow(message);
            Ok(Value::Null)
        },
        Command::Abort => {
            control.abort();
            Ok(Value::Null)
        },
        Command::Approve { call, always } => {
            answer(&call, if always { Decision::Always } else { Decision::Once })
        },
        Command::Deny { call, reason } => answer(&call, Decision::Deny(reason)),
        Command::GetState => {
            let (steering, following) = control.queued();
            Ok(json!({"busy":true,"steering":steering,"following":following}))
        },
        _ => Err(Fault::failed("busy, wait for prompt_finished or send abort")),
    }
}

/// Only expose capabilities. A Model also contains keys, proxy URLs and private headers.
fn describe(model: &Model) -> Value {
    let cost = |[input, output, read, write]: [f64; 4]| json!({"input":input,"output":output,"cacheRead":read,"cacheWrite":write});
    let mut meta = json!({
        "provider":model.provider,"id":model.id,"name":model.label.as_ref().unwrap_or(&model.id),
        "api":model.api,"contextWindow":model.context_window,"maxTokens":model.max_output,
        "reasoning":model.thinking!=ThinkingStyle::None,"thinkingLevelMap":model.levels,
        "input":if model.images {vec!["text","image"]}else{vec!["text"]},
        "cost":cost(model.cost.unwrap_or_default()),
    });
    if !model.tiers.is_empty() {
        meta["cost"]["tiers"] = model
            .tiers
            .iter()
            .map(|(above, rates)| {
                let mut tier = cost(*rates);
                tier["inputTokensAbove"] = (*above).into();
                tier
            })
            .collect();
    }
    if !model.input_limits.is_null() {
        meta["inputLimits"] = model.input_limits.clone();
    }
    if !model.prompt_cache.is_null() {
        meta["promptCache"] = model.prompt_cache.clone();
    }
    meta
}

async fn simple(agent: &mut Agent, command: Command) -> Outcome<Value> {
    let home = agent.home.clone();
    Ok(match command {
        Command::GetState => state(agent, false),
        Command::GetMessages => json!(agent.session.context().messages),
        Command::GetTree => json!(agent.session.tree()),
        Command::GetCommands => json!(commands(agent)),
        Command::GetAvailableModels => {
            agent.reload_models()?;
            let profiles = agent.registry.available_profiles().await?;
            json!({"models":profiles.iter().map(describe).collect::<Vec<_>>()})
        },
        Command::ListModels { provider } => {
            agent.reload_models()?;
            match provider {
                Some(provider) => json!(agent.registry.list(&provider).await?),
                None => json!(agent.registry.ready()),
            }
        },
        Command::ListSessions { all } => {
            json!(list(&home, (!all).then_some(agent.tools.cwd.as_path())))
        },
        Command::SetModel { model, provider } => {
            agent.select_model(&model, provider.as_deref()).await?;
            if provider.is_some() {
                describe(&agent.model)
            } else {
                json!({"model":agent.model.name()})
            }
        },
        Command::CycleModel { backward } => {
            if let Some(scoped) = agent.cycle_model(backward).await? {
                json!({"model":describe(&agent.model),"thinkingLevel":agent.thinking,"isScoped":scoped})
            } else {
                Value::Null
            }
        },
        Command::CycleThinkingLevel => {
            agent.cycle_thinking()?.map_or(Value::Null, |level| json!({"level":level}))
        },
        Command::SetThinking { level } => {
            agent.set_thinking(level)?;
            Value::Null
        },
        Command::SetApprove { mode } => {
            agent.approve = mode;
            Value::Null
        },
        Command::SetName { name } => {
            agent.session.note(Kind::Name { name })?;
            Value::Null
        },
        Command::NewSession => {
            agent.fresh()?;
            state(agent, false)
        },
        Command::OpenSession { session } => {
            agent.switch(reopen(&home, &agent.tools.cwd, &session)?).await?;
            state(agent, false)
        },
        Command::Rewind { entry } => json!({"text":agent.session.rewind(&entry)?}),
        Command::Fork { entry } => {
            let (session, text) = agent.session.fork(&home, entry.as_deref())?;
            agent.switch(session).await?;
            json!({"text":text,"session":agent.session.header.id})
        },
        Command::Export { path } => {
            let path = agent.tools.cwd.join(path);
            export::write(&agent.session, &path)?;
            json!({"path":path})
        },
        Command::Steer { .. }
        | Command::FollowUp { .. }
        | Command::Abort
        | Command::Approve { .. }
        | Command::Deny { .. } => return Err(Fault::failed("nothing is running")),
        Command::Prompt { .. } | Command::Compact { .. } | Command::Bash { .. } | Command::Quit => {
            return Err(Fault::failed("unexpected command"));
        },
    })
}

/// Open a saved session. Its tools act on files, so it must belong to this workspace.
pub fn reopen(home: &Path, cwd: &Path, name: &str) -> Outcome<Session> {
    Session::open(home, cwd, &locate(home, name)?)
}
