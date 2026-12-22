//! Run commands in their own process group, so that stopping one also stops its children.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

use rustix::process::{Pid, Signal, kill_process_group};
use serde_json::{Value, json};
use std::os::unix::process::ExitStatusExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::unix::pipe;
use tokio::process::{Child, Command};
use tokio_util::sync::CancellationToken;

use super::{Answer, MAX_BYTES, MAX_LINES, Output, Progress};
use crate::config::Secrets;
use crate::message::Block;

/// A runaway command must not fill the disk.
const MAX_LOG: u64 = 100 * 1024 * 1024;

fn prepare(command: &mut Command, cwd: &Path, secrets: &Secrets) {
    command.current_dir(cwd).process_group(0).kill_on_drop(true);
    for name in secrets.variables() {
        command.env_remove(name);
    }
    command
        .env("XU_CODE", "1")
        .env("XAYA_CODE", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("PAGER", "cat");
}

async fn stop(child: &mut Child) {
    let Some(group) = child.id().and_then(|id| Pid::from_raw(id as i32)) else { return };
    let _ = kill_process_group(group, Signal::TERM);
    // The shell can exit before its children, so always finish with a kill of the group.
    let _ = tokio::time::timeout(Duration::from_millis(500), child.wait()).await;
    let _ = kill_process_group(group, Signal::KILL);
    let _ = child.wait().await;
}

/// The end of the output in memory, and all of it in a file once it is long.
#[derive(Default)]
struct Capture {
    tail: Vec<u8>,
    total: u64,
    lines: u64,
    file: Option<(std::fs::File, PathBuf)>,
    pending: Vec<u8>,
}

impl Capture {
    fn add(&mut self, data: &[u8]) {
        self.total += data.len() as u64;
        self.lines += data.iter().filter(|b| **b == b'\n').count() as u64;
        if self.file.is_none() {
            self.pending.extend_from_slice(data);
            if self.pending.len() > MAX_BYTES || self.lines > MAX_LINES as u64 {
                // NamedTempFile creates it readable by this user only.
                let kept = tempfile::Builder::new()
                    .prefix("xu-")
                    .suffix(".log")
                    .tempfile()
                    .ok()
                    .and_then(|f| f.keep().ok());
                if let Some((mut file, path)) = kept {
                    let _ = file.write_all(&self.pending);
                    self.file = Some((file, path));
                }
                self.pending = Vec::new();
            }
        } else if let Some((file, _)) = &mut self.file
            && self.total <= MAX_LOG
        {
            let _ = file.write_all(data);
        }
        self.tail.extend_from_slice(data);
        if self.tail.len() > 4 * MAX_BYTES {
            self.tail.drain(..self.tail.len() - 2 * MAX_BYTES);
        }
    }

    /// The last lines that fit, and how many lines there were.
    fn text(&self) -> (String, bool) {
        let text = clean(&String::from_utf8_lossy(&self.tail));
        let text = text.trim_end();
        let lines: Vec<&str> = text.lines().collect();
        let mut size = 0;
        let mut first = lines.len();
        while first > 0 && lines.len() - first < MAX_LINES {
            size += lines[first - 1].len() + 1;
            if size > MAX_BYTES {
                break;
            }
            first -= 1;
        }
        if first == lines.len() && first > 0 {
            // One enormous line: keep its end.
            let line = lines[first - 1];
            let mut start = line.len().saturating_sub(MAX_BYTES);
            while !line.is_char_boundary(start) {
                start += 1;
            }
            return (line[start..].into(), true);
        }
        let cut = first > 0 || self.total > self.tail.len() as u64;
        (lines[first..].join("\n"), cut)
    }
}

/// Drop terminal styling and keep the last state of lines redrawn with carriage returns.
fn clean(text: &str) -> String {
    static STYLE: std::sync::LazyLock<Option<regex::Regex>> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\)|[@-Z\\-_])")
            .ok()
    });
    let text = match &*STYLE {
        Some(style) => style.replace_all(text, ""),
        None => text.into(),
    };
    text.split('\n')
        .map(|line| {
            let line = line.trim_end_matches('\r');
            line.rsplit('\r').next().unwrap_or(line)
        })
        .collect::<Vec<_>>()
        .join("\n")
        .replace(|c: char| c.is_control() && c != '\n' && c != '\t', "")
}

pub async fn shell(
    cwd: &Path,
    script: &str,
    timeout: Option<f64>,
    secrets: &Secrets,
    cancel: &CancellationToken,
    progress: Progress,
) -> Answer {
    let failed = |e: std::io::Error| format!("Cannot start bash: {e}");
    // One pipe for both streams keeps their order.
    let (reader, writer) = std::io::pipe().map_err(failed)?;
    let mut command = Command::new("/bin/bash");
    command.arg("-c").arg(script).stdin(Stdio::null());
    command.stdout(writer.try_clone().map_err(failed)?).stderr(writer);
    prepare(&mut command, cwd, secrets);
    if cancel.is_cancelled() {
        return Err("cancelled".into());
    }
    let mut child = command.spawn().map_err(failed)?;
    // Close our copies of the write end, or the pipe never ends.
    drop(command);
    let mut reader = pipe::Receiver::from_owned_fd(reader.into()).map_err(failed)?;
    let started = Instant::now();
    let deadline = async {
        match timeout {
            Some(secs) => tokio::time::sleep(Duration::from_secs_f64(secs)).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(deadline);
    let mut capture = Capture::default();
    let mut shown = Instant::now();
    let mut status = None;
    let mut closed = false;
    let mut ended = None;
    let mut linger = tokio::time::Instant::now();
    let mut chunk = vec![0; 16 * 1024];
    // EOF on stdout does not mean the process exited. Continue to honour
    // cancellation and deadlines while waiting for its actual status.
    while !closed || status.is_none() {
        tokio::select! {
            biased;
            // What is left after the shell has exited is a background process. Let it run.
            _ = cancel.cancelled(), if status.is_some() => break,
            _ = tokio::time::sleep_until(linger), if status.is_some() => break,
            _ = cancel.cancelled(), if status.is_none() => {
                ended = Some("cancelled".to_owned());
                break;
            },
            _ = &mut deadline, if status.is_none() => {
                ended = Some(format!("timed out after {} seconds", timeout.unwrap_or(0.0)));
                break;
            },
            read = reader.read(&mut chunk), if !closed => match read {
                Ok(0) | Err(_) => closed = true,
                Ok(n) => {
                    capture.add(&chunk[..n]);
                    if shown.elapsed() > Duration::from_millis(150) {
                        shown = Instant::now();
                        progress(secrets.hide(&capture.text().0));
                    }
                },
            },
            done = child.wait(), if status.is_none() => {
                status = Some(done.map_err(failed)?);
                linger = tokio::time::Instant::now() + Duration::from_secs(2);
            },
            // A background process may keep the pipe open after the shell has exited.
            _ = tokio::time::sleep(Duration::from_millis(250)), if status.is_some() => break,
        }
    }
    if ended.is_some() {
        stop(&mut child).await;
    }
    let status = match status {
        Some(status) => status,
        None => child.wait().await.map_err(failed)?,
    };
    let (mut text, cut) = capture.text();
    if text.is_empty() {
        text = "(no output)".into();
    }
    if cut {
        let shown = text.lines().count() as u64;
        let total = capture.lines.max(shown);
        match &capture.file {
            Some((_, path)) => text.push_str(&format!(
                "\n\n[Last {shown} of {total} lines. {}: {}]",
                if capture.total > MAX_LOG { "First 100 MB" } else { "Full output" },
                path.display()
            )),
            None => text.push_str(&format!("\n\n[Last {shown} of {total} lines]")),
        }
    }
    let code = status.code().or_else(|| status.signal().map(|s| 128 + s));
    let details = json!({"exit_code":code,"ms":started.elapsed().as_millis() as u64,
        "log":capture.file.as_ref().map(|(_, path)| path.display().to_string())});
    let error = if let Some(reason) = ended {
        text.push_str(&format!("\n\nCommand {reason}"));
        true
    } else if code != Some(0) {
        text.push_str(&format!("\n\nCommand exited with code {}", code.unwrap_or(-1)));
        true
    } else {
        false
    };
    Ok(Output { content: vec![Block::text(text)], error, details })
}

pub struct Finished {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

/// Run a configured program that reads JSON on stdin, as command tools and hooks do.
pub async fn pipe(
    cwd: &Path,
    argv: &[String],
    input: &Value,
    secrets: &Secrets,
    cancel: &CancellationToken,
) -> Answer<Finished> {
    let (program, args) = argv.split_first().ok_or("the configured command is empty")?;
    let mut command = Command::new(program);
    command.args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    prepare(&mut command, cwd, secrets);
    if cancel.is_cancelled() {
        return Err("cancelled".into());
    }
    let mut child = command.spawn().map_err(|e| format!("Cannot start {program}: {e}"))?;
    let (Some(mut stdin), Some(mut stdout), Some(mut stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        return Err("no pipes to the command".into());
    };
    let data = input.to_string();
    let (mut out, mut err) = (Capture::default(), Capture::default());
    let feed = async move {
        // A program may exit without reading its input.
        let _ = stdin.write_all(data.as_bytes()).await;
        drop(stdin);
    };
    let drain = async |from: &mut (dyn tokio::io::AsyncRead + Unpin + Send), to: &mut Capture| {
        let mut chunk = vec![0; 8192];
        while let Ok(n) = from.read(&mut chunk).await {
            if n == 0 {
                break;
            }
            to.add(&chunk[..n]);
        }
    };
    let completion = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err("cancelled"),
        _ = tokio::time::sleep(Duration::from_secs(600)) => Err("timed out after 600 seconds"),
        result = async {
            tokio::join!(feed, drain(&mut stdout, &mut out), drain(&mut stderr, &mut err));
            child.wait().await
        } => Ok(result),
    };
    let status = match completion {
        Ok(result) => result.map_err(|e| format!("{program}: {e}"))?,
        Err(reason) => {
            stop(&mut child).await;
            return Err(format!("{program} {reason}"));
        },
    };
    Ok(Finished { code: status.code(), stdout: out.text().0, stderr: err.text().0 })
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::super::{test_box, test_call};
    use super::*;

    #[tokio::test]
    async fn timeout_is_enforced_after_bash_closes_its_streams() {
        let dir = tempfile::tempdir().unwrap();
        let tools = test_box(dir.path());
        let (ok, text) = test_call(
            &tools,
            "bash",
            json!({
                "command":"exec > /dev/null 2>&1; exec sleep 1.5", "timeout":0.1
            }),
        )
        .await;
        assert!(!ok && text.contains("timed out"), "{text}");
    }

    #[tokio::test]
    async fn hooks_still_respond_to_cancellation_after_closing_their_streams() {
        let dir = tempfile::tempdir().unwrap();
        let tools = test_box(dir.path());
        let token = CancellationToken::new();
        let cancel = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(150)).await;
            cancel.cancel();
        });
        let args = ["/bin/sh".into(), "-c".into(), "exec > /dev/null 2>&1; exec sleep 1.5".into()];
        let result = pipe(dir.path(), &args, &Value::Null, &tools.secrets, &token).await;
        assert!(result.is_err_and(|error| error.contains("cancelled")));
    }

    #[tokio::test]
    async fn order_exit_codes_and_styles() {
        let dir = tempfile::TempDir::new().unwrap();
        let tools = test_box(dir.path());
        let run = async |script: &str| test_call(&tools, "bash", json!({"command":script})).await;
        assert_eq!(run("echo a; echo b >&2; echo c").await, (true, "a\nb\nc".into()));
        assert_eq!(run("printf '\\033[31mred\\033[0m 10%%\\r100%%'").await.1, "100%");
        let (ok, text) = run("echo x; exit 3").await;
        assert!(!ok && text == "x\n\nCommand exited with code 3");
        assert_eq!(run("true").await.1, "(no output)");
        assert_eq!(run("cat").await.1, "(no output)", "stdin is closed");
    }

    #[tokio::test]
    async fn long_output_keeps_the_end_and_saves_everything() {
        let dir = tempfile::TempDir::new().unwrap();
        let tools = test_box(dir.path());
        let (_, text) = test_call(&tools, "bash", json!({"command":"seq 1 5000"})).await;
        assert!(text.starts_with("3001\n") && text.contains("5000\n\n[Last 2000 of 5000 lines."));
        let path = text.rsplit("Full output: ").next().unwrap().trim_end_matches(']');
        assert_eq!(std::fs::read_to_string(path).unwrap().lines().count(), 5000);
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn timeouts_and_cancellation_stop_the_whole_group() {
        let dir = tempfile::TempDir::new().unwrap();
        let tools = test_box(dir.path());
        let started = Instant::now();
        let script = "(sleep 3; touch late) & echo hi; sleep 30";
        let args = json!({"command":script,"timeout":0.3});
        let (ok, text) = test_call(&tools, "bash", args).await;
        assert!(!ok && text.starts_with("hi") && text.contains("timed out after 0.3"));
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        let seen = Arc::new(Mutex::new(String::new()));
        let copy = seen.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            token.cancel();
        });
        let script = "echo one; sleep 0.2; echo two; sleep 30";
        let output = tools
            .clone()
            .run(
                "bash",
                json!({"command":script}),
                super::super::Permit::Unrestricted,
                cancel,
                Arc::new(move |t| {
                    *copy.lock().unwrap() = t;
                }),
            )
            .await;
        assert!(output.error && started.elapsed() < Duration::from_secs(3));
        assert!(seen.lock().unwrap().contains("one"));
        tokio::time::sleep(Duration::from_millis(3000)).await;
        assert!(!dir.path().join("late").exists());
    }

    #[tokio::test]
    async fn a_background_process_does_not_hold_the_call() {
        let dir = tempfile::TempDir::new().unwrap();
        let tools = test_box(dir.path());
        let started = Instant::now();
        let args = json!({"command":"sleep 5 & echo started"});
        assert_eq!(test_call(&tools, "bash", args).await, (true, "started".into()));
        assert!(started.elapsed() < Duration::from_secs(3));
        // Not even one that keeps writing.
        let script = "(for i in $(seq 400); do echo $i; sleep 0.01; done) & echo started";
        let (ok, text) = test_call(&tools, "bash", json!({"command":script})).await;
        assert!(ok && text.contains("started") && started.elapsed() < Duration::from_secs(4));
    }
}
