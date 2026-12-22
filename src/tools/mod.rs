//! Tools offered to the model. A failed call is an ordinary result that the model can act on.

mod change;
mod edit;
mod files;
mod search;
pub mod shell;

pub use files::picture;
pub use search::complete;

use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::config::{CommandTool, Secrets};
use super::mcp::Servers;
use super::message::Block;

pub const MAX_LINES: usize = 2000;
pub const MAX_BYTES: usize = 50 * 1024;
pub const BUILTIN: [&str; 7] = ["read", "bash", "edit", "write", "grep", "find", "ls"];

pub struct Output {
    pub content: Vec<Block>,
    pub error: bool,
    pub details: Value,
}

impl Output {
    pub fn ok(text: impl Into<String>) -> Self {
        Self { content: vec![Block::text(text)], error: false, details: Value::Null }
    }

    pub fn error(text: impl Into<String>) -> Self {
        Self { content: vec![Block::text(text)], error: true, details: Value::Null }
    }
}

/// `Err` is text for the model.
type Answer<T = Output> = Result<T, String>;

pub type Progress = Arc<dyn Fn(String) + Send + Sync>;

/// What a call needs before it may run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Risk {
    Read,
    /// Changes one file inside the workspace.
    Change,
    /// Runs a program, or changes something outside the workspace.
    Run,
}

/// Only an interactive approval binds a specific file proposal. Automatic edits
/// prepare their proposal at execution time, in order, under the writer lock.
pub(crate) enum Permit {
    Unrestricted,
    Workspace,
    Reviewed(Box<change::Change>),
}

pub struct Toolbox {
    pub cwd: PathBuf,
    pub secrets: Secrets,
    pub servers: Servers,
    pub commands: Vec<CommandTool>,
    names: Mutex<Vec<String>>,
    /// Parallel calls must not interleave reads and writes of a file.
    writer: tokio::sync::Mutex<()>,
}

fn definition(name: &str) -> Option<Value> {
    let text = |description: &str| json!({"type":"string","description":description});
    let number = |description: &str| json!({"type":"integer","description":description});
    let (description, properties, required) = match name {
        "read" => (
            "Read a text file or an image (png, jpg, gif, webp). Text output stops at 2000 lines \
             or 50KB, whichever comes first. Use offset and limit for large files, and continue \
             with offset until you have what you need.",
            json!({"path":text("File path, relative or absolute"),
                "offset":number("First line to read, starting at 1"),
                "limit":number("Maximum number of lines")}),
            json!(["path"]),
        ),
        "bash" => (
            "Run a bash command in the working directory. Returns stdout and stderr together. \
             Output keeps the last 2000 lines or 50KB, and longer output is saved to a file whose \
             path is reported. There is no timeout unless you set one.",
            json!({"command":text("Command to run"),
                "timeout":{"type":"number","description":"Optional timeout in seconds"}}),
            json!(["command"]),
        ),
        "edit" => (
            "Edit one file by replacing exact text. Every oldText is matched against the original \
             file, must be unique in it, and must not overlap another edit. Merge changes that \
             touch the same or neighbouring lines into one edit. Put all changes to a file in one \
             call.",
            json!({"path":text("File path, relative or absolute"),
                "edits":{"type":"array","minItems":1,"items":{"type":"object","properties":{
                    "oldText":text("Exact text to replace, unique in the original file"),
                    "newText":text("Replacement text")},
                    "required":["oldText","newText"],"additionalProperties":false}}}),
            json!(["path", "edits"]),
        ),
        "write" => (
            "Write a whole file, creating it and its parent directories or replacing its content.",
            json!({"path":text("File path, relative or absolute"),"content":text("Full content")}),
            json!(["path", "content"]),
        ),
        "grep" => (
            "Search file contents. Returns matching lines with paths and line numbers. Respects \
             .gitignore. Stops at 100 matches or 50KB.",
            json!({"pattern":text("Regular expression, or plain text with literal"),
                "path":text("File or directory, default the working directory"),
                "glob":text("Only files that match, such as *.rs or src/**/*.ts"),
                "ignoreCase":{"type":"boolean"},"literal":{"type":"boolean"},
                "context":number("Lines to show around each match"),
                "limit":number("Maximum number of matches, default 100")}),
            json!(["pattern"]),
        ),
        "find" => (
            "Find files by glob pattern. Returns paths relative to the search directory. Respects \
             .gitignore. Stops at 1000 results or 50KB.",
            json!({"pattern":text("Glob such as *.ts, **/*.json or src/**/*.test.ts"),
                "path":text("Directory, default the working directory"),
                "limit":number("Maximum number of results, default 1000")}),
            json!(["pattern"]),
        ),
        "ls" => (
            "List a directory alphabetically, with a trailing / for directories. Includes \
             dotfiles. Stops at 500 entries.",
            json!({"path":text("Directory, default the working directory"),
                "limit":number("Maximum number of entries, default 500")}),
            json!([]),
        ),
        _ => return None,
    };
    Some(json!({"name":name,"description":description,"parameters":{"type":"object",
        "properties":properties,"required":required,"additionalProperties":false}}))
}

fn expand(path: &str) -> PathBuf {
    let path = path.trim();
    let path = path.strip_prefix('@').unwrap_or(path);
    if let Some(rest) = path.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(path)
}

/// Resolve `..` and existing symlinks without needing the last components to exist.
pub fn real(path: &Path) -> PathBuf {
    let mut plain = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                plain = plain.canonicalize().unwrap_or(plain);
                plain.pop();
            },
            Component::CurDir => (),
            other => plain.push(other),
        }
    }
    let mut missing = Vec::new();
    let mut base = plain.as_path();
    loop {
        if let Ok(found) = base.canonicalize() {
            return missing.iter().rev().fold(found, |path, name| path.join(name));
        }
        match (base.parent(), base.file_name()) {
            (Some(parent), Some(name)) => {
                missing.push(name.to_owned());
                base = parent;
            },
            _ => return plain,
        }
    }
}

impl Toolbox {
    pub fn new(
        cwd: PathBuf,
        names: Option<Vec<String>>,
        secrets: Secrets,
        servers: Servers,
        commands: Vec<CommandTool>,
    ) -> Result<Self, String> {
        let names = names.unwrap_or_else(|| BUILTIN.map(String::from).to_vec());
        if let Some(unknown) = names.iter().find(|n| !BUILTIN.contains(&n.as_str())) {
            return Err(format!("unknown tool {unknown}, expected {}", BUILTIN.join(", ")));
        }
        let mut seen: Vec<&str> = BUILTIN.to_vec();
        for tool in &commands {
            let valid = !tool.name.is_empty()
                && tool.name.len() <= 64
                && tool.name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
            if !valid || tool.command.is_empty() || seen.contains(&tool.name.as_str()) {
                return Err(format!("invalid or duplicate command tool {:?}", tool.name));
            }
            seen.push(&tool.name);
        }
        Ok(Self {
            cwd,
            secrets,
            servers,
            commands,
            names: Mutex::new(names),
            writer: tokio::sync::Mutex::new(()),
        })
    }

    pub fn definitions(&self) -> Vec<Value> {
        let names = self.names.lock().map(|n| n.clone()).unwrap_or_default();
        let mut all: Vec<Value> = names.iter().filter_map(|n| definition(n)).collect();
        all.extend(self.commands.iter().map(|tool| {
            json!({"name":tool.name,"description":tool.description,"parameters":tool.parameters})
        }));
        all.extend(self.servers.definitions());
        all
    }

    pub fn has(&self, name: &str) -> bool {
        self.names.lock().is_ok_and(|names| names.iter().any(|n| n == name))
            || self.commands.iter().any(|tool| tool.name == name)
            || self.servers.has(name)
    }

    pub fn path(&self, path: &str) -> PathBuf {
        self.cwd.join(expand(path))
    }

    fn shown(&self, path: &Path) -> String {
        path.strip_prefix(&self.cwd).unwrap_or(path).display().to_string()
    }

    pub fn risk(&self, name: &str, args: &Value) -> Risk {
        match name {
            "read" | "grep" | "find" | "ls" => Risk::Read,
            "edit" | "write" => {
                let root = real(&self.cwd);
                let path = real(&self.path(args["path"].as_str().unwrap_or_default()));
                let inside = change::workspace_file(&root, &path);
                if inside { Risk::Change } else { Risk::Run }
            },
            _ => Risk::Run,
        }
    }

    pub(crate) async fn review(
        self: &Arc<Self>,
        name: &str,
        args: &Value,
    ) -> Answer<(Permit, String)> {
        let (permit, text) = match name {
            "edit" | "write" => {
                let (tools, name, args) = (self.clone(), name.to_owned(), args.clone());
                let change = tokio::task::spawn_blocking(move || {
                    change::Change::prepare(&tools, &name, &args)
                })
                .await
                .map_err(|_| "could not prepare file preview".to_owned())??;
                let preview = change.preview();
                (Permit::Reviewed(Box::new(change)), preview)
            },
            "bash" => (Permit::Unrestricted, need(args, "command")?.to_owned()),
            _ => (Permit::Unrestricted, serde_json::to_string_pretty(args).unwrap_or_default()),
        };
        Ok((permit, self.secrets.hide(&text)))
    }

    pub(crate) async fn run(
        self: Arc<Self>,
        name: &str,
        args: Value,
        permit: Permit,
        cancel: CancellationToken,
        progress: Progress,
    ) -> Output {
        let result = if cancel.is_cancelled() {
            Err("cancelled".into())
        } else if !self.has(name) {
            Err(format!("Tool {name} not found"))
        } else {
            self.clone().dispatch(name, args, permit, &cancel, progress).await
        };
        let mut output = result.unwrap_or_else(Output::error);
        for block in &mut output.content {
            if let Block::Text { text } = block {
                *text = self.secrets.hide(text);
            }
        }
        if let Some(diff) = output.details["diff"].as_str() {
            output.details["diff"] = self.secrets.hide(diff).into();
        }
        output
    }

    async fn dispatch(
        self: Arc<Self>,
        name: &str,
        args: Value,
        permit: Permit,
        cancel: &CancellationToken,
        progress: Progress,
    ) -> Answer {
        match name {
            "bash" => {
                let command = need(&args, "command")?;
                let timeout = match &args["timeout"] {
                    Value::Null => None,
                    value => {
                        let secs = number(value).filter(|s| *s > 0.0 && *s <= 86400.0 * 7.0);
                        Some(secs.ok_or("timeout must be a positive number of seconds")?)
                    },
                };
                shell::shell(&self.cwd, command, timeout, &self.secrets, cancel, progress).await
            },
            "edit" | "write" => {
                let _guard = self.writer.lock().await;
                let (tools, token, name) = (self.clone(), cancel.clone(), name.to_owned());
                blocking(move || {
                    if token.is_cancelled() {
                        return Err("cancelled".into());
                    }
                    let change = match permit {
                        Permit::Reviewed(change) => *change,
                        policy => {
                            let change = change::Change::prepare(&tools, &name, &args)?;
                            if matches!(policy, Permit::Workspace)
                                && !change.in_workspace(&tools.cwd)
                            {
                                return Err(
                                    "destination changed, explicit approval required".into()
                                );
                            }
                            change
                        },
                    };
                    change.apply(&token)
                })
                .await
            },
            "read" | "ls" => {
                let tools = self.clone();
                let read = name == "read";
                blocking(
                    move || {
                        if read { files::read(&tools, &args) } else { files::ls(&tools, &args) }
                    },
                )
                .await
            },
            "grep" | "find" => {
                let tools = self.clone();
                let token = cancel.clone();
                let grep = name == "grep";
                blocking(move || {
                    if grep {
                        search::grep(&tools, &args, &token)
                    } else {
                        search::find(&tools, &args, &token)
                    }
                })
                .await
            },
            _ => {
                if let Some(tool) = self.commands.iter().find(|tool| tool.name == name) {
                    let env = &self.secrets;
                    let run = shell::pipe(&self.cwd, &tool.command, &args, env, cancel).await?;
                    let text = if run.code == Some(0) || run.stderr.is_empty() {
                        run.stdout
                    } else {
                        format!("{}\n{}", run.stdout, run.stderr)
                    };
                    let text = if text.trim().is_empty() { "(no output)".into() } else { text };
                    return if run.code == Some(0) { Ok(Output::ok(text)) } else { Err(text) };
                }
                self.servers.call(name, args, cancel).await
            },
        }
    }
}

async fn blocking(work: impl FnOnce() -> Answer + Send + 'static) -> Answer {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|_| "the tool failed unexpectedly".to_owned())?
}

fn need<'a>(args: &'a Value, key: &str) -> Answer<&'a str> {
    args[key].as_str().ok_or_else(|| format!("missing required string argument: {key}"))
}

/// Models sometimes quote numbers.
fn number(value: &Value) -> Option<f64> {
    value.as_f64().or_else(|| value.as_str()?.trim().parse().ok())
}

fn count(args: &Value, key: &str) -> Answer<Option<usize>> {
    match &args[key] {
        Value::Null => Ok(None),
        value => match number(value) {
            Some(n) if n >= 0.0 && n <= u32::MAX as f64 => Ok(Some(n as usize)),
            _ => Err(format!("{key} must be a non-negative integer")),
        },
    }
}

fn clip_line(line: &str, max: usize) -> String {
    if line.chars().count() > max {
        let head: String = line.chars().take(max).collect();
        format!("{head}... [truncated]")
    } else {
        line.to_owned()
    }
}

/// Keep whole lines from the start, within `MAX_BYTES`.
fn head(lines: &[String]) -> (String, usize) {
    let mut text = String::new();
    for (i, line) in lines.iter().enumerate() {
        if text.len() + line.len() + 1 > MAX_BYTES {
            return (text, i);
        }
        if i > 0 {
            text.push('\n');
        }
        text.push_str(line);
    }
    (text, lines.len())
}

#[cfg(test)]
pub(super) fn test_box(root: &Path) -> Arc<Toolbox> {
    let secrets = Secrets::new(vec!["sekrit-value".into()], Vec::new());
    let tools = Toolbox::new(real(root), None, secrets, Servers::default(), Vec::new()).unwrap();
    Arc::new(tools)
}

#[cfg(test)]
pub(super) async fn test_call(tools: &Arc<Toolbox>, name: &str, args: Value) -> (bool, String) {
    let cancel = CancellationToken::new();
    let output =
        tools.clone().run(name, args, Permit::Unrestricted, cancel, Arc::new(|_| ())).await;
    (!output.error, super::message::text_of(&output.content))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_workspace_files_count_as_changes() {
        let dir = tempfile::TempDir::new().unwrap();
        let tools = test_box(dir.path());
        let external = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(external.path(), dir.path().join("out")).unwrap();
        let risk = |path: &str| tools.risk("write", &json!({"path":path}));
        assert_eq!(risk("new/dir/a.txt"), Risk::Change);
        for path in [
            "../a",
            "/etc/hosts",
            ".git/hooks/pre-commit",
            "x/../.GIT/config",
            "out/a",
            ".xu/code.json",
            "project/.XU/auth.json",
            ".xaya/code.json",
            ".xaya-code/auth.json",
            ".xaya-coding/auth.json",
            "~/a",
        ] {
            assert_eq!(risk(path), Risk::Run, "{path}");
        }
        assert_eq!(tools.risk("bash", &json!({"command":"ls"})), Risk::Run);
    }

    #[tokio::test]
    async fn unknown_tools_and_bad_arguments_are_answers() {
        let dir = tempfile::TempDir::new().unwrap();
        let tools = test_box(dir.path());
        assert_eq!(test_call(&tools, "fly", json!({})).await, (false, "Tool fly not found".into()));
        let (ok, text) = test_call(&tools, "read", json!({})).await;
        assert!(!ok && text.contains("path"));
        std::fs::write(dir.path().join("k"), "a sekrit-value b").unwrap();
        assert_eq!(test_call(&tools, "read", json!({"path":"k"})).await.1, "a [redacted key] b");
    }
}
