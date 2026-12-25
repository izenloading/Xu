//! Command line of `xu`: interactive, print, JSON and RPC modes.

use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};

use clap::{Args as ClapArgs, ValueEnum};
use serde_json::json;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;
use xu_code::agent::{Agent, Event, Setup, Status};
use xu_code::auth::oauth::{Method, Prompt};
use xu_code::config::{Approve, Model, Registry, Settings, Thinking, home};
use xu_code::message::{Block, Fault, Outcome};
use xu_code::session::{Kind, Session, list};
use xu_code::{auth, export, prompt, rpc, tools};

use crate::terminal::safe;

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Mode {
    /// Print the final answer.
    Text,
    /// Print every event as a JSON line.
    Json,
    /// Read commands and write events as JSON lines until stdin closes.
    Rpc,
}

#[derive(ClapArgs)]
pub struct Args {
    /// Task. `@path` adds a file or an image. Piped input is added to it.
    message: Vec<String>,
    /// Workspace, default the current directory.
    #[arg(long)]
    cwd: Option<PathBuf>,
    /// `provider/id`, an id, or part of an id or name, with an optional `:level`, such as
    /// anthropic/claude-opus-5-5, sonnet or gpt-5:high.
    #[arg(short, long)]
    model: Option<String>,
    /// Cycle these comma-separated models or globs in order, e.g. "openai/gpt-*:high,sonnet".
    #[arg(long, value_delimiter = ',', value_name = "PATTERNS")]
    models: Option<Vec<String>>,
    /// Provider of --model, when its name fits several.
    #[arg(long)]
    provider: Option<String>,
    /// Key for the chosen model's provider, used before every stored key.
    #[arg(long)]
    api_key: Option<String>,
    /// Sign in and store credentials in auth.json. Piped input supplies an API key.
    #[arg(long, value_name = "PROVIDER", conflicts_with = "logout")]
    login: Option<String>,
    /// Select the login method without prompting.
    #[arg(long, value_enum, requires = "login")]
    login_method: Option<Method>,
    /// Remove the stored credentials of a provider and exit.
    #[arg(long, value_name = "PROVIDER")]
    logout: Option<String>,
    /// Reasoning level: off, minimal, low, medium, high, xhigh or max.
    #[arg(long, value_parser = |s: &str| Thinking::parse(s).ok_or("unknown level"))]
    thinking: Option<Thinking>,
    /// ask: ask before commands and changes. edits: only ask before commands. all: never ask.
    #[arg(long, value_parser = |s: &str| Approve::parse(s).ok_or("expected ask, edits or all"))]
    approve: Option<Approve>,
    /// Run the task without the interface and print the answer.
    #[arg(short, long)]
    print: bool,
    /// Output format without the interface. Implies --print.
    #[arg(long, value_enum)]
    mode: Option<Mode>,
    /// Continue the latest session of this workspace.
    #[arg(short = 'c', long = "continue", conflicts_with_all = ["session", "fork", "import"])]
    latest: bool,
    /// Open a session by file or by the start of its id.
    #[arg(short, long, value_name = "ID", conflicts_with_all = ["fork", "import"])]
    session: Option<String>,
    /// Copy a session and continue in the copy.
    #[arg(long, value_name = "ID", conflicts_with = "import")]
    fork: Option<String>,
    /// Start from an exported .jsonl file.
    #[arg(long, value_name = "FILE")]
    import: Option<PathBuf>,
    /// Do not save the new session transcript.
    #[arg(long, conflicts_with_all = ["latest", "session", "fork", "import"])]
    no_session: bool,
    /// Name of the session.
    #[arg(long)]
    name: Option<String>,
    /// Built-in tools to offer, such as read,grep,find,ls for a read-only session.
    #[arg(long, value_delimiter = ',')]
    tools: Option<Vec<String>>,
    /// Port of the `local` provider on 127.0.0.1.
    #[arg(long, value_parser = clap::value_parser!(u16).range(1..))]
    local_port: Option<u16>,
    /// Replace the built-in instructions with this text.
    #[arg(long)]
    system_prompt: Option<String>,
    /// Add this text to the instructions.
    #[arg(long)]
    append_system_prompt: Option<String>,
    /// Ignore AGENTS.md and CLAUDE.md files.
    #[arg(long)]
    no_context_files: bool,
    /// Trust project skills, templates and .xu/code.json (legacy .xaya/code.json). This can start programs.
    #[arg(long)]
    trust_project: bool,
    /// Stop after this many replies per task. Unlimited by default.
    #[arg(long, value_parser = clap::value_parser!(u32).range(1..))]
    max_turns: Option<u32>,
    /// Run this trusted Bash command after each completed task. A failure fails the task.
    #[arg(long, value_name = "COMMAND", value_parser = check_command)]
    check: Option<String>,
    /// List available provider/model names. Filter by provider, model id or display name.
    #[arg(long, value_name = "SEARCH", num_args = 0..=1, default_missing_value = "")]
    list_models: Option<String>,
    /// List the sessions of this workspace and exit.
    #[arg(long)]
    list_sessions: bool,
    /// Write the chosen session to a new .html or .jsonl file and exit.
    #[arg(long, value_name = "FILE")]
    export: Option<PathBuf>,
}

fn check_command(command: &str) -> Result<String, &'static str> {
    if command.trim().is_empty() {
        return Err("supply a nonblank check command");
    }
    Ok(command.into())
}

fn line(text: &str) -> Outcome<()> {
    writeln!(io::stdout().lock(), "{text}").map_err(|_| Fault::failed("stdout was closed"))
}

/// `@path` as a whole argument includes the file itself.
fn include(message: &[String], cwd: &Path) -> Outcome<(String, Vec<Block>)> {
    let (mut files, mut words, mut images) = (String::new(), Vec::new(), Vec::new());
    for word in message {
        let Some(name) = word.strip_prefix('@').filter(|n| !n.is_empty()) else {
            words.push(word.as_str());
            continue;
        };
        let path = cwd.join(name);
        if let Some(image) = tools::picture(&path).map_err(Fault::Failed)? {
            files.push_str(&format!("<file name=\"{name}\">attached image</file>\n"));
            images.push(image);
        } else {
            let text = std::fs::read_to_string(&path)
                .map_err(|e| Fault::failed(format!("{name}: {e}")))?;
            files.push_str(&format!("<file name=\"{name}\">\n{text}\n</file>\n"));
        }
    }
    Ok((format!("{files}{}", words.join(" ")).trim().to_owned(), images))
}

pub async fn start(args: Args) -> Outcome<Status> {
    let cwd = args
        .cwd
        .clone()
        .unwrap_or_else(|| ".".into())
        .canonicalize()
        .map_err(|e| Fault::failed(format!("workspace: {e}")))?;
    if !cwd.is_dir() {
        return Err(Fault::failed("the workspace is not a directory"));
    }
    let home = home()?;
    if args.list_sessions {
        for s in list(&home, Some(&cwd)) {
            line(&format!("{}  {:>4}  {}", &s.id[..12], s.messages, safe(&s.name)))?;
        }
        return Ok(Status::Completed);
    }
    let mut settings = Settings::load(&home, args.trust_project.then_some(cwd.as_path()))?;
    if args.tools.is_some() {
        settings.tools = args.tools;
    }
    let mut registry = Registry::new(settings, args.local_port, &home)?;
    if let Some(provider) = &args.login {
        return login(&registry, provider, args.login_method).await;
    }
    if let Some(provider) = &args.logout {
        let found = xu_code::auth::remove(&home, &registry.provider_name(provider)?)?;
        line(if found { "removed" } else { "nothing was stored for this provider" })?;
        return Ok(Status::Completed);
    }
    if let Some(filter) = args.list_models {
        if let Some(key) = args.api_key {
            let selected = args.provider.as_deref().unwrap_or(&filter);
            registry.set_runtime_key(&registry.provider_name(selected)?, key);
        }
        if let Ok(name) = registry.provider_name(args.provider.as_deref().unwrap_or(&filter)) {
            registry.discover_catalog(&name).await?;
        }
        for name in registry.search_models(args.provider.as_deref(), &filter).await? {
            line(&safe(&name))?;
        }
        return Ok(Status::Completed);
    }
    let mut session = if let Some(name) = &args.session {
        rpc::reopen(&home, &cwd, name)?
    } else if args.latest {
        match list(&home, Some(&cwd)).first() {
            Some(latest) => Session::open(&home, &cwd, &latest.path)?,
            None => return Err(Fault::failed("this workspace has no session to continue")),
        }
    } else if let Some(name) = &args.fork {
        let source = rpc::reopen(&home, &cwd, name)?;
        source.fork(&home, None)?.0
    } else if let Some(file) = &args.import {
        Session::import(&home, &cwd, file)?
    } else if args.no_session {
        Session::transient(&cwd)?
    } else {
        Session::create(&home, &cwd, None)?
    };
    if let Some(path) = &args.export {
        export::write(&session, path)?;
        line(&path.display().to_string())?;
        return Ok(Status::Completed);
    }
    let piped = !io::stdin().is_terminal();
    let mode = args.mode.or((args.print || piped).then_some(Mode::Text));
    let (mut text, images) = include(&args.message, &cwd)?;
    if matches!(mode, Some(Mode::Text | Mode::Json)) && piped {
        const LIMIT: usize = 16 * 1024 * 1024;
        let mut input = Vec::new();
        io::stdin()
            .take(LIMIT as u64 + 1)
            .read_to_end(&mut input)
            .map_err(|e| Fault::failed(format!("cannot read stdin: {e}")))?;
        // Checked before decoding, because the limit may fall inside of a character.
        if input.len() > LIMIT {
            return Err(Fault::failed(
                "stdin is larger than 16 MiB and nothing was sent. Split the input, or save it to \
                 a file and name the file in the task",
            ));
        }
        let input =
            String::from_utf8(input).map_err(|_| Fault::failed("stdin is not UTF-8 text"))?;
        text = format!("{}\n\n{text}", input.trim_end()).trim().to_owned();
    }
    if matches!(mode, Some(Mode::Text | Mode::Json)) && text.is_empty() {
        return Err(Fault::failed("no task, pass it as an argument or on stdin"));
    }
    if let Some(name) = args.name {
        session.note(Kind::Name { name })?;
    }
    if mode.is_none() && !(io::stderr().is_terminal() && crate::tui::supported()) {
        return Err(Fault::failed("no terminal, use --print or --mode json"));
    }

    if args.model.is_none() && args.provider.is_none() && args.api_key.is_some() {
        return Err(Fault::failed("use --provider or --model with --api-key"));
    }
    registry.scope = args.models;
    let requested = args
        .model
        .or_else(|| args.provider.as_ref().map(|_| String::new()))
        .or_else(|| session.model());
    let (name, scoped_level) = if let Some(name) = requested {
        (name, None)
    } else if registry.scope.is_none()
        && let Some(name) = &registry.settings.model
    {
        (name.clone(), None)
    } else if (registry.scope.is_some() || args.local_port.is_none())
        && let Some(choice) = registry.scoped_models()?.into_iter().next()
    {
        choice
    } else {
        if registry.scope.is_some() {
            return Err(Fault::failed("no available model matches --models, see --list-models"));
        }
        (registry.default_model()?, None)
    };
    let selection = registry
        .initial(&name, args.provider.as_deref(), args.api_key, args.thinking.is_some())
        .await;
    let (model, level) = match selection {
        Ok(selected) => selected,
        Err(error)
            if (mode.is_none() || matches!(mode, Some(Mode::Rpc)))
                && text.is_empty()
                && images.is_empty() =>
        {
            // A first launch without a running local server must still allow /login and /model.
            eprintln!("xu: {}", safe(&registry.secrets.hide(&error.to_string())));
            (Model::unselected(), None)
        },
        Err(error) => return Err(Fault::failed(registry.secrets.hide(&error.to_string()))),
    };
    let thinking = args
        .thinking
        .or(level)
        .or(scoped_level)
        .or_else(|| {
            session.thinking().filter(|_| session.model().as_deref() == Some(&model.name()))
        })
        .or_else(|| registry.settings.model_thinking_levels.get(&model.name()).copied())
        .or(registry.settings.thinking)
        .unwrap_or_default();
    let approve = args.approve.or(registry.settings.approve).unwrap_or_default();
    let (send, mut events) = mpsc::unbounded_channel();
    let mut agent = Agent::new(
        Setup {
            home,
            cwd,
            registry,
            model,
            thinking,
            approve,
            unattended: matches!(mode, Some(Mode::Text | Mode::Json)),
            prompt: prompt::Options {
                context_files: !args.no_context_files,
                trusted: args.trust_project,
                replace: args.system_prompt,
                append: args.append_system_prompt,
            },
            max_turns: args.max_turns,
            check: args.check,
            session,
        },
        send,
    )
    .await?;

    let Some(mode) = mode else {
        return crate::tui::run(agent, events, text, images).await;
    };
    let control = agent.control.clone();
    let failed = |_| Fault::failed("cannot handle signals");
    let mut interrupt = signal(SignalKind::interrupt()).map_err(failed)?;
    let mut terminate = signal(SignalKind::terminate()).map_err(failed)?;
    let signals = tokio::spawn(async move {
        loop {
            tokio::select! { _ = interrupt.recv() => {}, _ = terminate.recv() => {} }
            control.abort();
        }
    });
    let result = match mode {
        Mode::Rpc => {
            let mut input = lines();
            let mut send = |v: &serde_json::Value| {
                let mut out = io::stdout().lock();
                writeln!(out, "{v}")?;
                out.flush()
            };
            rpc::serve(&mut agent, &mut events, &mut input, &mut send).await
        },
        Mode::Text | Mode::Json => {
            let text = rpc::expand(&agent, &text)?.unwrap_or(text);
            let mut content = vec![Block::text(text)];
            content.extend(images);
            once(&mut agent, &mut events, content, mode == Mode::Json).await
        },
    };
    signals.abort();
    result
}

/// Share the TUI credential flow with terminal and piped input.
async fn login(registry: &Registry, provider: &str, selected: Option<Method>) -> Outcome<Status> {
    let provider = registry.provider_name(provider)?;
    let terminal = io::stdin().is_terminal();
    let methods = registry.methods(&provider)?;
    let method = if let Some(method) = selected {
        if !methods.contains(&method) {
            return Err(Fault::failed(format!("{} does not support {}", provider, method.label())));
        }
        method
    } else if !terminal && methods.contains(&Method::Key) {
        Method::Key
    } else if methods.len() == 1 || !terminal {
        *methods.first().ok_or_else(|| Fault::failed("no login methods"))?
    } else {
        for (i, method) in methods.iter().enumerate() {
            eprintln!("  {}. {}", i + 1, method.label());
        }
        eprint!("Login method for {provider} [1]: ");
        let mut answer = String::new();
        io::stdin().read_line(&mut answer).map_err(|_| Fault::failed("cannot read selection"))?;
        let n =
            if answer.trim().is_empty() { 1 } else { answer.trim().parse::<usize>().unwrap_or(0) };
        *n.checked_sub(1)
            .and_then(|n| methods.get(n))
            .ok_or_else(|| Fault::failed("invalid choice"))?
    };
    let (events, mut prompts) = mpsc::unbounded_channel();
    let sign_in = registry.login(&provider, method, events);
    let mut terminate = signal(SignalKind::terminate())
        .map_err(|_| Fault::failed("cannot handle login cancellation"))?;
    tokio::pin!(sign_in);
    loop {
        let prompt = tokio::select! {
            _ = tokio::signal::ctrl_c() => return Err(Fault::Aborted),
            _ = terminate.recv() => return Err(Fault::Aborted),
            result = &mut sign_in => {
                result?;
                break;
            },
            Some(prompt) = prompts.recv() => prompt,
        };
        let _quiet = QuietInput::new(terminal)?;
        let (sender, required) = match prompt {
            Prompt::Input { label, answer } => {
                if terminal {
                    eprint!("{} for {}: ", label, safe(&provider));
                }
                (answer, true)
            },
            Prompt::Visit { url, code, notice, manual } => {
                eprintln!("Open this link to sign in\n{}", safe(&url));
                if let Some(notice) = notice {
                    eprintln!("{notice}");
                }
                if let Some(code) = code {
                    eprintln!("Enter code {}", safe(&code));
                }
                let Some(sender) = manual else { continue };
                eprintln!(
                    "Waiting for sign-in. You can also paste the final redirect URL or code here."
                );
                (sender, false)
            },
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => return Err(Fault::Aborted),
            _ = terminate.recv() => return Err(Fault::Aborted),
            result = &mut sign_in => {
                result?;
                break;
            },
            input = read_line() => {
                let input = input?;
                if required || !input.is_empty() {
                    let _ = sender.send(input);
                }
            }
        }
    }
    line(&format!("stored in {}", auth::path(registry.home()).display()))?;
    Ok(Status::Completed)
}

/// Restore echo even if an OAuth callback arrives before the optional pasted URL.
struct QuietInput(Option<rustix::termios::Termios>);

impl QuietInput {
    fn new(terminal: bool) -> Outcome<Self> {
        use rustix::termios::{LocalModes, OptionalActions, tcgetattr, tcsetattr};
        if !terminal {
            return Ok(Self(None));
        }
        let stdin = io::stdin();
        let failed = |_| Fault::failed("cannot disable terminal echo");
        let saved = tcgetattr(&stdin).map_err(failed)?;
        let mut quiet = saved.clone();
        quiet.local_modes.remove(LocalModes::ECHO);
        quiet.local_modes.insert(LocalModes::ECHONL);
        tcsetattr(&stdin, OptionalActions::Now, &quiet).map_err(failed)?;
        Ok(Self(Some(saved)))
    }
}

impl Drop for QuietInput {
    fn drop(&mut self) {
        if let Some(saved) = &self.0 {
            let _ = rustix::termios::tcsetattr(
                io::stdin(),
                rustix::termios::OptionalActions::Now,
                saved,
            );
        }
    }
}

// The CLI exits after sign-in. A pending terminal read must not hold Tokio shutdown open.
async fn read_line() -> Outcome<String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let mut line = String::new();
        let _ = tx.send(io::stdin().read_line(&mut line).map(|_| line.trim().to_owned()));
    });
    rx.await.map_err(|_| Fault::Aborted)?.map_err(|_| Fault::failed("cannot read stdin"))
}

async fn once(
    agent: &mut Agent,
    events: &mut mpsc::UnboundedReceiver<Event>,
    content: Vec<Block>,
    as_json: bool,
) -> Outcome<Status> {
    if as_json {
        line(&json!({"type":"session","state":rpc::state(agent, false)}).to_string())?;
    }
    let control = agent.control.clone();
    let mut answer = String::new();
    let mut broken = false;
    let mut show = |event: Event| {
        let result = if as_json {
            line(&json!(event).to_string())
        } else {
            match &event {
                Event::Reply { message, .. } => answer = message.text(),
                _ => progress(&event),
            }
            Ok(())
        };
        if result.is_err() && !broken {
            broken = true;
            control.abort();
        }
    };
    let status = {
        let work = agent.prompt(content);
        tokio::pin!(work);
        loop {
            tokio::select! {
                biased;
                Some(event) = events.recv() => show(event),
                status = &mut work => break status,
            }
        }
    };
    while let Ok(event) = events.try_recv() {
        show(event);
    }
    // A model can claim success before a mandatory check or finish hook fails.
    if !as_json && !answer.is_empty() && !matches!(status, Status::Failed | Status::Cancelled) {
        line(&safe(&answer))?;
    }
    Ok(status)
}

/// One short line per step on stderr.
fn progress(event: &Event) {
    let text = match event {
        Event::ToolStarted { tool, arguments, .. } => {
            format!("· {}", crate::tui::headline(tool, arguments))
        },
        Event::ToolFinished { tool, error: true, text, .. } => {
            format!("  {tool} failed: {}", text.lines().last().unwrap_or_default())
        },
        Event::Retry { attempt, error, .. } => format!("retry {attempt}: {error}"),
        Event::CompactionStarted { .. } => "compacting the conversation".into(),
        Event::Notice { text } => text.clone(),
        Event::PromptFinished { status, error, .. } if *status != Status::Completed => {
            format!("{status:?} {}", error.as_deref().unwrap_or_default())
        },
        _ => return,
    };
    let _ = writeln!(io::stderr().lock(), "{}", safe(&text));
}

fn lines() -> mpsc::Receiver<String> {
    let (send, receive) = mpsc::channel(64);
    std::thread::spawn(move || {
        for line in io::stdin().lines() {
            let Ok(line) = line else { break };
            if send.blocking_send(line).is_err() {
                break;
            }
        }
    });
    receive
}
