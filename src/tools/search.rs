use std::path::Path;

use globset::{Glob, GlobBuilder, GlobMatcher};
use ignore::WalkBuilder;
use regex::RegexBuilder;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use super::{Answer, Output, Toolbox, clip_line, count, head, need};

const MAX_FILE: u64 = 32 * 1024 * 1024;

fn glob(pattern: &str) -> Answer<(GlobMatcher, bool)> {
    let pattern = pattern.strip_prefix("./").unwrap_or(pattern);
    let error = |e: globset::Error| format!("invalid glob: {e}");
    let built: Glob = GlobBuilder::new(pattern).literal_separator(true).build().map_err(error)?;
    // A bare name such as *.rs matches at any depth.
    Ok((built.compile_matcher(), !pattern.contains('/')))
}

fn matches(glob: &(GlobMatcher, bool), relative: &Path) -> bool {
    if glob.1 {
        relative.file_name().is_some_and(|name| glob.0.is_match(name))
    } else {
        glob.0.is_match(relative)
    }
}

fn walk(root: &Path) -> impl Iterator<Item = ignore::DirEntry> {
    WalkBuilder::new(root)
        .hidden(false)
        .require_git(false)
        .filter_entry(|entry| entry.file_name() != ".git")
        .sort_by_file_path(|a, b| a.cmp(b))
        .build()
        .flatten()
}

pub fn grep(tools: &Toolbox, args: &Value, cancel: &CancellationToken) -> Answer {
    let pattern = need(args, "pattern")?;
    let literal = args["literal"] == true;
    let regex = RegexBuilder::new(&if literal { regex::escape(pattern) } else { pattern.into() })
        .case_insensitive(args["ignoreCase"] == true)
        .build()
        .map_err(|e| format!("invalid pattern: {e}"))?;
    let filter = args["glob"].as_str().map(glob).transpose()?;
    let context = count(args, "context")?.unwrap_or(0).min(50);
    let limit = count(args, "limit")?.unwrap_or(100).max(1);
    let root = tools.path(args["path"].as_str().unwrap_or("."));
    if !root.exists() {
        return Err(format!("Path not found: {}", root.display()));
    }
    let mut out = Vec::new();
    let mut found = 0;
    'files: for entry in walk(&root) {
        if cancel.is_cancelled() {
            return Err("cancelled".into());
        }
        let path = entry.path();
        let relative = path.strip_prefix(&root).unwrap_or(path);
        let relative = if relative.as_os_str().is_empty() { path } else { relative };
        if !entry.file_type().is_some_and(|t| t.is_file())
            || entry.metadata().is_ok_and(|m| m.len() > MAX_FILE)
            || filter.as_ref().is_some_and(|f| !matches(f, relative))
        {
            continue;
        }
        let Ok(data) = std::fs::read(path) else { continue };
        if data.iter().take(8192).any(|b| *b == 0) {
            continue;
        }
        let text = String::from_utf8_lossy(&data);
        let lines: Vec<&str> = text.lines().collect();
        let name = tools.shown(path);
        let mut printed = 0;
        for (i, line) in lines.iter().enumerate() {
            if !regex.is_match(line) {
                continue;
            }
            if found == limit {
                out.push(String::new());
                out.push(format!(
                    "[Stopped at {limit} matches. Narrow the search or raise limit.]"
                ));
                break 'files;
            }
            found += 1;
            let first = i.saturating_sub(context).max(printed);
            if context > 0 && first > printed && printed > 0 {
                out.push("--".into());
            }
            let last = (i + context + 1).min(lines.len());
            for (n, line) in lines.iter().enumerate().take(last).skip(first) {
                let mark = if regex.is_match(line) { ':' } else { '-' };
                out.push(format!("{name}{mark}{}{mark} {}", n + 1, clip_line(line, 500)));
            }
            printed = printed.max(last);
        }
    }
    if found == 0 {
        return Ok(Output::ok("No matches found"));
    }
    let (mut text, shown) = head(&out);
    if shown < out.len() {
        text.push_str("\n\n[Output stopped at 50KB. Narrow the search.]");
    }
    Ok(Output::ok(text))
}

pub fn find(tools: &Toolbox, args: &Value, cancel: &CancellationToken) -> Answer {
    let pattern = glob(need(args, "pattern")?)?;
    let limit = count(args, "limit")?.unwrap_or(1000).max(1);
    let root = tools.path(args["path"].as_str().unwrap_or("."));
    if !root.is_dir() {
        return Err(format!("Directory not found: {}", root.display()));
    }
    let mut out = Vec::new();
    let mut more = false;
    for entry in walk(&root) {
        if cancel.is_cancelled() {
            return Err("cancelled".into());
        }
        let Ok(relative) = entry.path().strip_prefix(&root) else { continue };
        if relative.as_os_str().is_empty() || !matches(&pattern, relative) {
            continue;
        }
        if out.len() == limit {
            more = true;
            break;
        }
        let dir = entry.file_type().is_some_and(|t| t.is_dir());
        out.push(format!("{}{}", relative.display(), if dir { "/" } else { "" }));
    }
    if out.is_empty() {
        return Ok(Output::ok("No files found"));
    }
    let (mut text, shown) = head(&out);
    if more || shown < out.len() {
        text.push_str(&format!("\n\n[Stopped at {shown} results. Use a narrower pattern.]"));
    }
    Ok(Output::ok(text))
}

/// Paths that contain every character of `part` in order, best matches first.
pub fn complete(cwd: &Path, part: &str, limit: usize) -> Vec<String> {
    let part = part.to_lowercase();
    let mut found: Vec<(usize, String)> = Vec::new();
    for entry in walk(cwd).take(50_000) {
        let Ok(relative) = entry.path().strip_prefix(cwd) else { continue };
        let mut name = relative.display().to_string();
        if name.is_empty() {
            continue;
        }
        let lower = name.to_lowercase();
        let file = lower.rsplit('/').next().unwrap_or(&lower);
        let rank = if lower.starts_with(&part) {
            0
        } else if file.starts_with(&part) {
            1
        } else if lower.contains(&part) {
            2
        } else {
            let mut rest = lower.chars();
            if !part.chars().all(|c| rest.any(|other| other == c)) {
                continue;
            }
            3
        };
        if entry.file_type().is_some_and(|t| t.is_dir()) {
            name.push('/');
        }
        found.push((rank * 1000 + name.len().min(999), name));
    }
    found.sort();
    found.into_iter().take(limit).map(|(_, name)| name).collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::{test_box, test_call};

    #[tokio::test]
    async fn searches_respect_ignore_files_and_include_hidden_ones() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path();
        for (path, text) in [
            (".gitignore", "target/\n"),
            (".hidden.rs", "needle hidden"),
            ("src/a.rs", "one\nNeedle.*\ntwo\nthree"),
            ("src/deep/b.ts", "needle"),
            ("target/c.rs", "needle"),
            (".git/d.rs", "needle"),
        ] {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let tools = test_box(root);
        let run = async |name: &str, args| test_call(&tools, name, args).await.1;
        assert_eq!(
            run("grep", json!({"pattern":"needle"})).await,
            ".hidden.rs:1: needle hidden\nsrc/deep/b.ts:1: needle"
        );
        assert_eq!(
            run("grep", json!({"pattern":"needle.*","literal":true,"ignoreCase":true,"context":1}))
                .await,
            "src/a.rs-1- one\nsrc/a.rs:2: Needle.*\nsrc/a.rs-3- two"
        );
        assert!(run("grep", json!({"pattern":"needle","limit":1})).await.contains("Stopped at 1"));
        assert_eq!(run("find", json!({"pattern":"*.rs"})).await, ".hidden.rs\nsrc/a.rs");
        assert_eq!(run("find", json!({"pattern":"src/**/*.ts"})).await, "src/deep/b.ts");
        assert!(!test_call(&tools, "grep", json!({"pattern":"("})).await.0);
    }
}
