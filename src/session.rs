//! One append-only JSONL file per session. Entries form a tree, so moving back keeps every branch.

use std::collections::{HashMap, HashSet};
use std::fs::{DirBuilder, File, OpenOptions};
use std::io::{Read as _, Seek, SeekFrom, Write as _};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use rustix::fs::{FlockOperation, OFlags, flock};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::config::Thinking;
use super::message::{Block, Fault, Message, Outcome, StopReason, Usage, text_of};
use crate::policy::digest;
use crate::state::{nonce, now_ms};

const VERSION: u32 = 1;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Header {
    #[serde(rename = "type")]
    kind: String,
    version: u32,
    pub id: String,
    pub cwd: PathBuf,
    pub created: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forked_from: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Kind {
    Message {
        message: Message,
    },
    Model {
        model: String,
    },
    Thinking {
        level: Thinking,
    },
    Name {
        name: String,
    },
    /// Replaces everything before `keep` with a summary.
    Compaction {
        summary: String,
        keep: Option<String>,
        tokens_before: u64,
        #[serde(default)]
        usage: Usage,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cost: Option<f64>,
    },
    /// The user went back to `target`, or to the very beginning.
    Move {
        target: Option<String>,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Entry {
    pub id: String,
    pub parent: Option<String>,
    pub at: u64,
    #[serde(flatten)]
    pub kind: Kind,
}

pub struct Session {
    pub header: Header,
    pub path: PathBuf,
    file: Option<File>,
    needs_separator: bool,
    entries: Vec<Entry>,
    index: HashMap<String, usize>,
    leaf: Option<String>,
}

impl Drop for Session {
    fn drop(&mut self) {
        // A child between fork and exec can briefly share this file description.
        // Release ownership on session close, even if it isn't the last descriptor.
        if let Some(file) = &self.file {
            let _ = flock(file, FlockOperation::Unlock);
        }
    }
}

/// What the model sees, and what it was built from.
pub struct Context {
    pub messages: Vec<Message>,
    /// The entry of each message. A summary has the entry of its compaction.
    pub sources: Vec<String>,
    /// Changes whenever earlier messages are rewritten.
    pub epoch: String,
    pub summary: Option<String>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Totals {
    pub usage: Usage,
    /// Sum of the known prices. `None` if there are none.
    pub cost: Option<f64>,
    /// Some saved reply has no known price or usage, so `cost` is a lower bound.
    pub cost_incomplete: bool,
}

#[derive(Serialize)]
pub struct Listed {
    pub id: String,
    pub path: PathBuf,
    pub cwd: PathBuf,
    pub name: String,
    pub messages: usize,
    pub modified: u64,
}

#[derive(Serialize)]
pub struct Node {
    pub entry: String,
    pub depth: usize,
    /// Whether it lies on the current branch.
    pub current: bool,
    pub text: String,
}

fn error(path: &Path, e: std::io::Error) -> Fault {
    Fault::failed(format!("{}: {e}", path.display()))
}

fn folder(home: &Path, cwd: &Path) -> PathBuf {
    let name: String = cwd
        .file_name()
        .map(|n| n.to_string_lossy().chars().filter(|c| c.is_alphanumeric()).take(32).collect())
        .unwrap_or_default();
    home.join("code-sessions")
        .join(format!("{name}-{}", &digest(cwd.to_string_lossy().as_bytes())[..12]))
}

impl Session {
    pub fn create(home: &Path, cwd: &Path, forked_from: Option<String>) -> Outcome<Self> {
        let dir = folder(home, cwd);
        DirBuilder::new().recursive(true).mode(0o700).create(&dir).map_err(|e| error(&dir, e))?;
        let id = nonce()?;
        // Nothing is written until the first message, so that opening and closing leaves no file.
        let path = dir.join(format!("{}-{id}.jsonl", now_ms()));
        Ok(Self::empty(path, cwd, forked_from, id))
    }

    fn empty(path: PathBuf, cwd: &Path, forked_from: Option<String>, id: String) -> Self {
        let header = Header {
            kind: "session".into(),
            version: VERSION,
            id,
            cwd: cwd.into(),
            created: now_ms(),
            forked_from,
        };
        Self {
            header,
            path,
            file: None,
            needs_separator: false,
            entries: Vec::new(),
            index: HashMap::new(),
            leaf: None,
        }
    }

    /// Another conversation that is saved only if this one is.
    pub fn sibling(&self, home: &Path, forked_from: Option<String>) -> Outcome<Self> {
        if self.path.as_os_str().is_empty() {
            return Self::transient(&self.header.cwd);
        }
        Self::create(home, &self.header.cwd, forked_from)
    }

    /// A conversation that is never saved.
    pub fn transient(cwd: &Path) -> Outcome<Self> {
        Ok(Self::empty(PathBuf::new(), cwd, None, nonce()?))
    }

    /// Validate the complete session and workspace before considering crash recovery.
    pub fn open(home: &Path, cwd: &Path, path: &Path) -> Outcome<Self> {
        let mut file = OpenOptions::new()
            .read(true)
            .append(true)
            .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
            .open(path)
            .map_err(|e| error(path, e))?;
        let invalid = || Fault::failed(format!("{} is not a session", path.display()));
        let meta = file.metadata().map_err(|e| error(path, e))?;
        if !meta.is_file() || meta.uid() != rustix::process::getuid().as_raw() || meta.nlink() != 1
        {
            return Err(invalid());
        }
        flock(&file, FlockOperation::NonBlockingLockExclusive)
            .map_err(|_| Fault::failed("this session is open in another process"))?;
        let mut data = Vec::new();
        file.read_to_end(&mut data).map_err(|e| error(path, e))?;
        let complete = complete_records(&data);
        let needs_separator = !complete.ends_with(b"\n");
        let (header, entries) = parse(complete).ok_or_else(invalid)?;
        if header.cwd != cwd {
            return Err(Fault::failed(format!(
                "this session belongs to {}, start there with --session",
                header.cwd.display()
            )));
        }
        if complete.len() != data.len() {
            // A copy or an arbitrary JSONL file is never repaired in place.
            let owned = path
                .file_stem()
                .and_then(|s| s.to_str())
                .and_then(|name| name.split_once('-'))
                .is_some_and(|(time, id)| {
                    !time.is_empty() && time.bytes().all(|b| b.is_ascii_digit()) && id == header.id
                });
            if !owned
                || path.extension().is_none_or(|ext| ext != "jsonl")
                || path.parent() != Some(folder(home, cwd).as_path())
                || meta.mode() & 0o077 != 0
            {
                return Err(invalid());
            }
            file.set_len(complete.len() as u64).map_err(|e| error(path, e))?;
        }
        let mut session = Self {
            header,
            path: path.into(),
            file: Some(file),
            needs_separator,
            entries: Vec::new(),
            index: HashMap::new(),
            leaf: None,
        };
        for entry in entries {
            session.add(entry);
        }
        Ok(session)
    }

    fn add(&mut self, entry: Entry) {
        self.leaf = match &entry.kind {
            Kind::Move { target } => target.clone(),
            _ => Some(entry.id.clone()),
        };
        self.index.insert(entry.id.clone(), self.entries.len());
        self.entries.push(entry);
    }

    /// Save an entry before anything that depends on it happens.
    pub fn append(&mut self, kind: Kind) -> Outcome<String> {
        let id = nonce()?[..16].to_owned();
        let entry = Entry { id: id.clone(), parent: self.leaf.clone(), at: now_ms(), kind };
        if !self.path.as_os_str().is_empty() {
            let failed = |e: std::io::Error| Fault::failed(format!("cannot save session: {e}"));
            let mut data = String::new();
            if self.needs_separator {
                data.push('\n');
            }
            if self.file.is_none() {
                let file = OpenOptions::new()
                    .create_new(true)
                    .append(true)
                    .mode(0o600)
                    .open(&self.path)
                    .map_err(failed)?;
                flock(&file, FlockOperation::NonBlockingLockExclusive)
                    .map_err(|_| Fault::failed("cannot lock the session"))?;
                self.file = Some(file);
                data = json!(self.header).to_string() + "\n";
                // Settings chosen before the first message.
                for entry in &self.entries {
                    data.push_str(&format!("{}\n", json!(entry)));
                }
            }
            data.push_str(&format!("{}\n", json!(entry)));
            if let Some(file) = &mut self.file {
                let before = file.metadata().map_err(failed)?.len();
                if let Err(e) = file.write_all(data.as_bytes()).and_then(|()| file.sync_data()) {
                    // A partial line would corrupt whatever follows it.
                    let _ = file.set_len(before).and_then(|()| file.seek(SeekFrom::End(0)));
                    if before == 0 {
                        // Write the header again next time.
                        let _ = std::fs::remove_file(&self.path);
                        self.file = None;
                    }
                    return Err(failed(e));
                }
            }
        }
        self.needs_separator = false;
        self.add(entry);
        Ok(id)
    }

    /// Record a setting without creating a file for an empty conversation.
    pub fn note(&mut self, kind: Kind) -> Outcome<()> {
        if self.file.is_some() {
            self.append(kind)?;
        } else {
            let id = nonce()?[..16].to_owned();
            self.add(Entry { id, parent: self.leaf.clone(), at: now_ms(), kind });
        }
        Ok(())
    }

    /// Entries from the root to `leaf`.
    fn branch(&self, leaf: Option<&str>) -> Vec<&Entry> {
        let mut path = Vec::new();
        let mut at = leaf;
        while let Some(entry) = at.and_then(|id| self.index.get(id)).map(|i| &self.entries[*i]) {
            // Each parent was written earlier, unless the file has been tampered with.
            if path.len() > self.entries.len() {
                break;
            }
            path.push(entry);
            at = entry.parent.as_deref();
        }
        path.reverse();
        path
    }

    pub fn current(&self) -> Vec<&Entry> {
        self.branch(self.leaf.as_deref())
    }

    pub fn context(&self) -> Context {
        let path = self.current();
        let last = path.iter().rposition(|e| matches!(e.kind, Kind::Compaction { .. }));
        let mut context = Context {
            messages: Vec::new(),
            sources: Vec::new(),
            epoch: String::new(),
            summary: None,
        };
        let mut start = 0;
        if let Some(at) = last
            && let Kind::Compaction { summary, keep, .. } = &path[at].kind
        {
            context.epoch = path[at].id.clone();
            context.summary = Some(summary.clone());
            context.messages.push(Message::user(format!(
                "The conversation before this point was compacted into the following \
                 summary:\n\n<summary>\n{summary}\n</summary>"
            )));
            context.sources.push(path[at].id.clone());
            start = keep
                .as_ref()
                .and_then(|keep| path.iter().position(|e| e.id == *keep))
                .unwrap_or(at);
        }
        for entry in &path[start..] {
            if let Kind::Message { message } = &entry.kind {
                context.messages.push(message.clone());
                context.sources.push(entry.id.clone());
            }
        }
        repair(&mut context);
        context
    }

    pub fn model(&self) -> Option<String> {
        self.current().iter().rev().find_map(|e| match &e.kind {
            Kind::Model { model } => Some(model.clone()),
            Kind::Message { message: Message::Assistant(reply) } => Some(reply.model.clone()),
            _ => None,
        })
    }

    pub fn thinking(&self) -> Option<Thinking> {
        self.current().iter().rev().find_map(|e| match &e.kind {
            Kind::Thinking { level } => Some(*level),
            _ => None,
        })
    }

    pub fn name(&self) -> Option<String> {
        self.entries.iter().rev().find_map(|e| match &e.kind {
            Kind::Name { name } => Some(name.clone()),
            _ => None,
        })
    }

    pub(crate) fn position(&self) -> usize {
        self.entries.len()
    }

    /// Include all billable replies, even on abandoned branches or during compaction.
    pub(crate) fn totals_since(&self, at: usize) -> Totals {
        let mut usage = Usage::default();
        let mut cost = None;
        let mut unknown = false;
        for entry in &self.entries[at..] {
            let (tokens, price) = match &entry.kind {
                Kind::Message { message: Message::Assistant(reply) } => (&reply.usage, reply.cost),
                Kind::Compaction { usage, cost, .. } => (usage, *cost),
                _ => continue,
            };
            usage.add(tokens);
            // Interrupted replies and some servers report no usage at all.
            unknown |= price.is_none() || tokens.context() == 0;
            if let Some(price) = price {
                *cost.get_or_insert(0.0) += price;
            }
        }
        Totals { usage, cost, cost_incomplete: cost.is_some() && unknown }
    }

    /// User messages of the whole tree, in the order they were sent.
    pub fn tree(&self) -> Vec<Node> {
        let place = |id: &Option<String>| id.as_ref().and_then(|id| self.index.get(id)).copied();
        let mut current = vec![false; self.entries.len()];
        let mut at = place(&self.leaf);
        while let Some(i) = at.filter(|i| !current[*i]) {
            current[i] = true;
            at = place(&self.entries[i].parent);
        }
        // User messages from the root through each entry. Parents always come first.
        let mut through: Vec<usize> = Vec::with_capacity(self.entries.len());
        let mut nodes = Vec::new();
        for (i, entry) in self.entries.iter().enumerate() {
            let depth = place(&entry.parent).and_then(|p| through.get(p)).copied().unwrap_or(0);
            if let Kind::Message { message: Message::User { content } } = &entry.kind {
                nodes.push(Node {
                    entry: entry.id.clone(),
                    depth,
                    current: current[i],
                    text: text_of(content),
                });
                through.push(depth + 1);
            } else {
                through.push(depth);
            }
        }
        nodes
    }

    /// Continue from just before a user message. Returns its text for editing.
    pub fn rewind(&mut self, entry: &str) -> Outcome<String> {
        let (parent, text) = self.user(entry)?;
        self.append(Kind::Move { target: parent })?;
        Ok(text)
    }

    fn user(&self, entry: &str) -> Outcome<(Option<String>, String)> {
        let found = self.index.get(entry).map(|i| &self.entries[*i]);
        match found.map(|e| (&e.parent, &e.kind)) {
            Some((parent, Kind::Message { message: Message::User { content } })) => {
                Ok((parent.clone(), text_of(content)))
            },
            _ => Err(Fault::failed("expected one of the messages listed by /tree")),
        }
    }

    /// Copy the current branch, or the branch before a user message, into a new session.
    pub fn fork(&self, home: &Path, before: Option<&str>) -> Outcome<(Self, String)> {
        let (leaf, text) = match before {
            Some(entry) => self.user(entry)?,
            None => (self.leaf.clone(), String::new()),
        };
        let mut copy = self.sibling(home, Some(self.header.id.clone()))?;
        let entries: Vec<Entry> = self.branch(leaf.as_deref()).into_iter().cloned().collect();
        for entry in entries {
            copy.add(entry);
        }
        if copy.entries.iter().any(|e| matches!(e.kind, Kind::Message { .. })) {
            let name = self.name().map_or("fork".into(), |name| format!("{name} (fork)"));
            copy.append(Kind::Name { name })?;
        }
        Ok((copy, text))
    }

    /// Import a session file, keeping its content and giving it a new identity.
    pub fn import(home: &Path, cwd: &Path, source: &Path) -> Outcome<Self> {
        let data = std::fs::read(source).map_err(|e| error(source, e))?;
        let (header, entries) = parse(&data)
            .ok_or_else(|| Fault::failed(format!("{} is not a session", source.display())))?;
        let mut copy = Self::create(home, cwd, Some(header.id))?;
        for entry in entries {
            copy.add(entry);
        }
        copy.append(Kind::Name { name: copy.name().unwrap_or_else(|| "imported".into()) })?;
        Ok(copy)
    }

    pub fn jsonl(&self) -> String {
        let mut out = json!(self.header).to_string() + "\n";
        for entry in &self.entries {
            out.push_str(&format!("{}\n", json!(entry)));
        }
        out
    }
}

/// Every call needs a result. One that is missing was cut off by a crash or a move.
fn repair(context: &mut Context) {
    let messages = std::mem::take(&mut context.messages);
    let sources = std::mem::take(&mut context.sources);
    let mut open: Vec<(String, String, String)> = Vec::new();
    let close = |open: &mut Vec<(String, String, String)>, context: &mut Context| {
        for (id, name, source) in open.drain(..) {
            context.messages.push(Message::ToolResult {
                id,
                name,
                content: vec![Block::text(
                    "No result was recorded because the session was interrupted. The call may \
                     have run partly or completely. Check the current state before repeating it.",
                )],
                error: true,
                details: Value::Null,
            });
            context.sources.push(source);
        }
    };
    for (message, source) in messages.into_iter().zip(sources) {
        match &message {
            Message::ToolResult { id, .. } => {
                let Some(at) = open.iter().position(|(call, ..)| call == id) else { continue };
                open.remove(at);
            },
            Message::Assistant(reply) => {
                close(&mut open, context);
                if reply.content.is_empty() || reply.stop == StopReason::Error {
                    continue;
                }
                open = reply
                    .calls()
                    .map(|(id, name, ..)| (id.into(), name.into(), source.clone()))
                    .collect();
            },
            Message::User { .. } => close(&mut open, context),
        }
        context.messages.push(message);
        context.sources.push(source);
    }
    close(&mut open, context);
}

/// A writer can be in the middle of a final object. A complete object without
/// a newline, including a malformed record, must still be validated.
fn complete_records(data: &[u8]) -> &[u8] {
    let end = data.iter().rposition(|b| *b == b'\n').map_or(0, |n| n + 1);
    let tail = &data[end..];
    if tail.starts_with(b"{") && serde_json::from_slice::<Value>(tail).is_err_and(|e| e.is_eof()) {
        &data[..end]
    } else {
        data
    }
}

fn parse(data: &[u8]) -> Option<(Header, Vec<Entry>)> {
    let mut lines = data.split(|b| *b == b'\n').filter(|line| !line.is_empty());
    let header: Header = serde_json::from_slice(lines.next()?).ok()?;
    let valid = |id: &str, len| id.len() == len && id.bytes().all(|b| b.is_ascii_hexdigit());
    if header.kind != "session" || header.version != VERSION || !valid(&header.id, 32) {
        return None;
    }
    let entries: Vec<Entry> =
        lines.map(|line| serde_json::from_slice(line).ok()).collect::<Option<_>>()?;
    // All references point backwards in a v1 log, including across rewinds.
    let mut seen = HashSet::new();
    for entry in &entries {
        let reference = match &entry.kind {
            Kind::Move { target } => target.as_deref(),
            Kind::Compaction { keep, .. } => keep.as_deref(),
            _ => None,
        };
        if !valid(&entry.id, 16)
            || entry.parent.as_deref().is_some_and(|id| !seen.contains(id))
            || reference.is_some_and(|id| !seen.contains(id))
            || !seen.insert(entry.id.as_str())
        {
            return None;
        }
    }
    Some((header, entries))
}

/// Saved sessions, newest first. `cwd` limits them to one workspace.
pub fn list(home: &Path, cwd: Option<&Path>) -> Vec<Listed> {
    scan(home, cwd, "")
}

/// Whether the first line names a session that cannot have this prefix. Anything unusual is left
/// to the complete check.
fn other_session(data: &[u8], prefix: &str) -> bool {
    let line = data.split(|b| *b == b'\n').next().unwrap_or_default();
    serde_json::from_slice::<Header>(line).is_ok_and(|header| !header.id.starts_with(prefix))
}

fn scan(home: &Path, cwd: Option<&Path>, prefix: &str) -> Vec<Listed> {
    let dirs = match cwd {
        Some(cwd) => vec![folder(home, cwd)],
        None => std::fs::read_dir(home.join("code-sessions"))
            .map(|dir| dir.flatten().map(|e| e.path()).collect())
            .unwrap_or_default(),
    };
    let mut found = Vec::new();
    for path in dirs.iter().flat_map(std::fs::read_dir).flatten().flatten().map(|e| e.path()) {
        if path.extension().is_none_or(|ext| ext != "jsonl") {
            continue;
        }
        let Ok(mut file) = OpenOptions::new()
            .read(true)
            .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
            .open(&path)
        else {
            continue;
        };
        let mut data = Vec::new();
        if !file.metadata().is_ok_and(|m| {
            m.is_file() && m.nlink() == 1 && m.uid() == rustix::process::getuid().as_raw()
        }) {
            continue;
        }
        if !prefix.is_empty()
            && ((&mut file).take(4096).read_to_end(&mut data).is_err()
                || other_session(&data, prefix))
        {
            continue;
        }
        if file.read_to_end(&mut data).is_err() {
            continue;
        }
        let Some((header, entries)) = parse(complete_records(&data)) else {
            continue;
        };
        if cwd.is_some_and(|expected| expected != header.cwd) {
            continue;
        }
        let name = entries.iter().rev().find_map(|e| match &e.kind {
            Kind::Name { name } => Some(name.clone()),
            _ => None,
        });
        let first = entries.iter().find_map(|e| match &e.kind {
            Kind::Message { message: Message::User { content } } => Some(text_of(content)),
            _ => None,
        });
        let title = name.or(first).unwrap_or_default();
        found.push(Listed {
            id: header.id,
            path,
            cwd: header.cwd,
            name: title.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(80).collect(),
            messages: entries.iter().filter(|e| matches!(e.kind, Kind::Message { .. })).count(),
            modified: entries.last().map_or(header.created, |e| e.at),
        });
    }
    found.sort_by_key(|s| std::cmp::Reverse(s.modified));
    found
}

/// Find a session by path, or by the start of its id.
pub fn locate(home: &Path, name: &str) -> Outcome<PathBuf> {
    let path = Path::new(name);
    if path.extension().is_some_and(|ext| ext == "jsonl") {
        return Ok(path.into());
    }
    let hits: Vec<_> = scan(home, None, name)
        .into_iter()
        .filter(|s| !name.is_empty() && s.id.starts_with(name))
        .collect();
    match hits.as_slice() {
        [one] => Ok(one.path.clone()),
        [] => Err(Fault::failed(format!("no session starts with {name:?}"))),
        _ => Err(Fault::failed(format!("several sessions start with {name:?}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::message::Assistant;

    fn say(session: &mut Session, text: &str) -> String {
        session.append(Kind::Message { message: Message::user(text) }).unwrap()
    }

    fn reply(content: Vec<Block>) -> Kind {
        Kind::Message {
            message: Message::Assistant(Assistant {
                signatures: Default::default(),
                api: None,
                provider_thinking_level: None,
                content,
                model: "p/m".into(),
                usage: crate::message::Usage { input: 5, ..Default::default() },
                stop: StopReason::End,
                error: None,
                prefix: String::new(),
                cost: None,
            }),
        }
    }

    fn texts(session: &Session) -> Vec<String> {
        session.context().messages.iter().map(|m| text_of(m.content())).collect()
    }

    #[test]
    fn damaged_session_identity_or_history_is_skipped_without_modifying_it() {
        let home = tempfile::tempdir().unwrap();
        let cwd = Path::new("/work");
        let mut session = Session::create(home.path(), cwd, None).unwrap();
        let first = say(&mut session, "first");
        let second = say(&mut session, "second");
        let data = session.jsonl();
        let path = session.path.clone();
        let id = session.header.id.clone();
        drop(session);
        for broken in [
            data.replace(&id, "短"),
            data.replace(&second, &first),
            data.replace(&format!("\"parent\":\"{first}\""), &format!("\"parent\":\"{second}\"")),
            data.clone() + "{}",
        ] {
            assert_ne!(broken, data);
            std::fs::write(&path, &broken).unwrap();
            assert!(list(home.path(), Some(cwd)).is_empty());
            assert!(Session::open(home.path(), cwd, &path).is_err());
            assert!(Session::import(home.path(), cwd, &path).is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), broken);
        }
        std::fs::write(&path, &data).unwrap();
        std::os::unix::fs::symlink(&path, path.with_file_name("alias.jsonl")).unwrap();
        assert_eq!(list(home.path(), Some(cwd)).len(), 1);
    }

    #[test]
    fn reopening_does_not_wait_for_a_forked_descriptor_to_close() {
        let home = tempfile::tempdir().unwrap();
        let mut session = Session::create(home.path(), Path::new("/work"), None).unwrap();
        say(&mut session, "first");
        let path = session.path.clone();
        // A credential command can be between fork and exec when the user
        // switches sessions. Its duplicate file description is still alive.
        let duplicate = session.file.as_ref().unwrap().try_clone().unwrap();
        assert!(Session::open(home.path(), Path::new("/work"), &path).is_err());
        drop(session);
        let reopened = Session::open(home.path(), Path::new("/work"), &path).unwrap();
        drop(duplicate);
        assert!(Session::open(home.path(), Path::new("/work"), &path).is_err());
        assert_eq!(reopened.context().messages.len(), 1);
    }

    #[test]
    fn survives_a_torn_write_and_answers_open_calls() {
        let home = tempfile::TempDir::new().unwrap();
        let mut session = Session::create(home.path(), Path::new("/work"), None).unwrap();
        assert!(!session.path.exists(), "an empty session leaves no file");
        session.note(Kind::Model { model: "a/b".into() }).unwrap();
        say(&mut session, "one");
        session
            .append(reply(vec![Block::ToolCall {
                id: "c".into(),
                name: "bash".into(),
                arguments: json!({}),
                invalid: None,
            }]))
            .unwrap();
        let path = session.path.clone();
        assert!(
            Session::open(home.path(), Path::new("/work"), &path).is_err(),
            "locked by the first owner"
        );
        drop(session);
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"{\"id\":\"torn").unwrap();
        drop(file);
        let mut session = Session::open(home.path(), Path::new("/work"), &path).unwrap();
        let context = session.context();
        assert!(matches!(&context.messages[2], Message::ToolResult { id, error: true, .. }
            if id == "c"));
        say(&mut session, "two");
        drop(session);
        let session = Session::open(home.path(), Path::new("/work"), &path).unwrap();
        assert_eq!(session.context().messages.len(), 4);
        assert_eq!(session.model().as_deref(), Some("p/m"));
        let listed = list(home.path(), Some(Path::new("/work")));
        assert_eq!((listed[0].name.as_str(), listed[0].messages), ("one", 3));
        assert_eq!(locate(home.path(), &listed[0].id[..6]).unwrap(), path);
    }

    #[test]
    fn complete_last_entry_survives_a_missing_newline() {
        let home = tempfile::tempdir().unwrap();
        let cwd = Path::new("/work");
        let mut s = Session::create(home.path(), cwd, None).unwrap();
        say(&mut s, "first");
        let path = s.path.clone();
        let data = s.jsonl().trim_end().to_owned();
        drop(s);
        std::fs::write(&path, &data).unwrap();
        let mut session = Session::open(home.path(), cwd, &path).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), data);
        assert_eq!(texts(&session), ["first"]);
        say(&mut session, "second");
        drop(session);
        let reopened = Session::open(home.path(), cwd, &path).unwrap();
        assert_eq!(texts(&reopened), ["first", "second"]);
    }

    #[test]
    fn only_this_workspaces_managed_file_can_have_a_torn_tail_repaired() {
        let home = tempfile::tempdir().unwrap();
        let cwd = Path::new("/work");
        let mut s = Session::create(home.path(), cwd, None).unwrap();
        say(&mut s, "first");
        let path = s.path.clone();
        let data = s.jsonl() + "{\"id\":\"torn";
        drop(s);
        std::fs::write(&path, &data).unwrap();
        assert!(Session::open(home.path(), Path::new("/other"), &path).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), data);
        let copy = home.path().join("scratch.jsonl");
        std::fs::copy(&path, &copy).unwrap();
        assert!(Session::open(home.path(), cwd, &copy).is_err());
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), data);
        let link = home.path().join("link.jsonl");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(Session::open(home.path(), cwd, &link).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), data);
    }

    #[test]
    fn branches_forks_and_compaction() {
        let home = tempfile::TempDir::new().unwrap();
        let mut session = Session::create(home.path(), Path::new("/work"), None).unwrap();
        say(&mut session, "one");
        session.append(reply(vec![Block::text("r1")])).unwrap();
        let two = say(&mut session, "two");
        session.append(reply(vec![Block::text("r2")])).unwrap();
        assert_eq!(session.rewind(&two).unwrap(), "two");
        say(&mut session, "other");
        assert_eq!(texts(&session), ["one", "r1", "other"]);
        let tree: Vec<_> =
            session.tree().into_iter().map(|n| (n.text, n.depth, n.current)).collect();
        assert_eq!(
            tree,
            [("one".into(), 0, true), ("two".into(), 1, false), ("other".into(), 1, true)]
        );
        let (fork, text) = session.fork(home.path(), Some(&two)).unwrap();
        assert_eq!((texts(&fork), text.as_str()), (vec!["one".into(), "r1".into()], "two"));
        let keep = say(&mut session, "kept");
        session
            .append(Kind::Compaction {
                summary: "S".into(),
                keep: Some(keep),
                tokens_before: 9,
                usage: Usage::default(),
                cost: None,
            })
            .unwrap();
        say(&mut session, "after");
        let context = session.context();
        assert_eq!(context.messages.len(), 3);
        assert!(text_of(context.messages[0].content()).contains("<summary>\nS\n"));
        assert!(!context.epoch.is_empty());
        let out = home.path().join("x.jsonl");
        std::fs::write(&out, session.jsonl()).unwrap();
        let copy = Session::import(home.path(), Path::new("/else"), &out).unwrap();
        assert_eq!(texts(&copy), texts(&session));
        assert_ne!(copy.header.id, session.header.id);
    }

    #[test]
    fn tree_matches_a_walk_from_every_message() {
        let walk = |session: &Session| -> Vec<(String, usize, bool, String)> {
            let current: Vec<_> = session.current().iter().map(|e| e.id.clone()).collect();
            let user =
                |e: &Entry| matches!(&e.kind, Kind::Message { message: Message::User { .. } });
            let found = session.entries.iter().filter(|e| user(e)).map(|e| {
                let above = session.branch(e.parent.as_deref());
                let Kind::Message { message } = &e.kind else { unreachable!() };
                let depth = above.iter().filter(|e| user(e)).count();
                (e.id.clone(), depth, current.contains(&e.id), text_of(message.content()))
            });
            found.collect()
        };
        let check = |session: &Session| {
            let tree = session.tree().into_iter().map(|n| (n.entry, n.depth, n.current, n.text));
            assert_eq!(tree.collect::<Vec<_>>(), walk(session));
        };
        let home = tempfile::tempdir().unwrap();
        let mut session = Session::create(home.path(), Path::new("/work"), None).unwrap();
        check(&session);
        let mut sent = Vec::new();
        for round in 0..60 {
            sent.push(say(&mut session, &format!("question {round}")));
            session.append(reply(vec![Block::text("answer")])).unwrap();
            match round % 7 {
                // Back to the very start, to the middle, and to the message just sent.
                2 => drop(session.rewind(&sent[0]).unwrap()),
                4 => drop(session.rewind(&sent[round / 2]).unwrap()),
                5 => drop(session.rewind(&sent[round]).unwrap()),
                6 => {
                    let keep = session.leaf.clone();
                    let usage = Usage::default();
                    let summary = "s".into();
                    let kind =
                        Kind::Compaction { summary, keep, tokens_before: 1, usage, cost: None };
                    session.append(kind).unwrap();
                },
                _ => (),
            }
            check(&session);
        }
        let (copy, _) = session.fork(home.path(), Some(&sent[40])).unwrap();
        check(&copy);
        let path = session.path.clone();
        drop(session);
        check(&Session::open(home.path(), Path::new("/work"), &path).unwrap());
        check(&Session::import(home.path(), Path::new("/work"), &path).unwrap());
    }
}
