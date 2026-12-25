use std::io::Read as _;
use std::path::Path;

use serde_json::Value;

use super::{Answer, MAX_BYTES, MAX_LINES, Output, Toolbox, count, head, need};
use crate::message::Block;

pub(super) const MAX_FILE: u64 = 256 * 1024 * 1024;

pub fn mime(data: &[u8]) -> Option<&'static str> {
    match data {
        [0x89, b'P', b'N', b'G', ..] => Some("image/png"),
        [0xFF, 0xD8, 0xFF, ..] => Some("image/jpeg"),
        [b'G', b'I', b'F', b'8', ..] => Some("image/gif"),
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => Some("image/webp"),
        _ => None,
    }
}

/// How much of a file is examined to tell what it holds.
const PROBE: u64 = 8192;

/// A regular file of an acceptable size, and its first bytes.
fn open(path: &Path) -> Answer<(impl std::io::Read, Vec<u8>, u64)> {
    let error = |e: std::io::Error| format!("Cannot read {}: {e}", path.display());
    let meta = path.metadata().map_err(error)?;
    if !meta.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    if meta.len() > MAX_FILE {
        return Err(format!("{} is too large to read, use bash", path.display()));
    }
    let mut file = std::fs::File::open(path).map_err(error)?.take(MAX_FILE);
    let mut probe = Vec::new();
    file.by_ref().take(PROBE).read_to_end(&mut probe).map_err(error)?;
    Ok((file, probe, meta.len()))
}

fn image(path: &Path, rest: impl std::io::Read, probe: Vec<u8>, kind: &str) -> Answer<Block> {
    let mut data = probe;
    let mut rest = rest;
    rest.read_to_end(&mut data).map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
    crate::images::from_file(&data, kind).map_err(|e| format!("{}: {e}", path.display()))
}

/// Load a picture within the default coding-agent limits, without running a shell helper.
pub fn picture(path: &Path) -> Answer<Option<Block>> {
    let (rest, probe, _) = open(path)?;
    let Some(kind) = mime(&probe) else { return Ok(None) };
    image(path, rest, probe, kind).map(Some)
}

/// Up to `limit` lines from line `start`, and how many lines there are. Only this window is
/// kept, and no more of it than `head` could show.
fn window(
    mut source: impl std::io::Read,
    start: usize,
    limit: usize,
) -> std::io::Result<(Vec<String>, usize)> {
    let mut lines = Vec::new();
    let mut line = Vec::new();
    let mut number = 1;
    let mut size = 0;
    let mut full = false;
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let count = match source.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        let mut rest = &buffer[..count];
        while !full && !rest.is_empty() {
            let end = rest.iter().position(|b| *b == b'\n');
            if number >= start {
                line.extend_from_slice(&rest[..end.unwrap_or(rest.len())]);
                if size + line.len() > MAX_BYTES + 1 {
                    // This line can't be shown. What is left of it only counts.
                    lines.push(String::from_utf8_lossy(&line).into_owned());
                    full = true;
                    break;
                }
            }
            let Some(end) = end else {
                rest = &[];
                break;
            };
            if number >= start {
                size += line.len() + 1;
                lines.push(String::from_utf8_lossy(&line).into_owned());
                line.clear();
                full = lines.len() == limit;
            }
            number += 1;
            rest = &rest[end + 1..];
        }
        number += rest.iter().filter(|b| **b == b'\n').count();
    }
    if !full && number >= start {
        lines.push(String::from_utf8_lossy(&line).into_owned());
    }
    Ok((lines, number))
}

pub fn read(tools: &Toolbox, args: &Value) -> Answer {
    let name = need(args, "path")?;
    let path = tools.path(name);
    if path.is_dir() {
        return ls(tools, args);
    }
    let (rest, probe, size) = open(&path)?;
    if let Some(kind) = mime(&probe) {
        let image = image(&path, rest, probe, kind)?;
        return Ok(Output {
            content: vec![Block::text(format!("Image file {name}")), image],
            error: false,
            details: Value::Null,
        });
    }
    if probe.contains(&0) {
        return Err(format!("{name} is a binary file of {size} bytes"));
    }
    let start = count(args, "offset")?.unwrap_or(1).max(1);
    let asked = count(args, "limit")?.unwrap_or(usize::MAX).max(1);
    let (lines, total) = window(probe.chain(rest), start, asked.min(MAX_LINES))
        .map_err(|e| format!("Cannot read {}: {e}", path.display()))?;
    if start > total {
        return Err(format!("offset {start} is past the end of the file ({total} lines)"));
    }
    let (mut text, shown) = head(&lines);
    if shown == 0 {
        return Err(format!(
            "line {start} is longer than {MAX_BYTES} bytes, use bash: sed -n '{start}p' {name} | \
             head -c {MAX_BYTES}"
        ));
    }
    let end = start + shown - 1;
    if end < total {
        text.push_str(&format!(
            "\n\n[Lines {start}-{end} of {total}. Use offset={} to continue.]",
            end + 1
        ));
    }
    Ok(Output::ok(text))
}

pub fn ls(tools: &Toolbox, args: &Value) -> Answer {
    let name = args["path"].as_str().unwrap_or(".");
    let path = tools.path(name);
    let limit = count(args, "limit")?.unwrap_or(500).max(1);
    let entries = std::fs::read_dir(&path).map_err(|e| format!("Cannot list {name}: {e}"))?;
    let mut names: Vec<String> = entries
        .flatten()
        .map(|entry| {
            let mut name = entry.file_name().to_string_lossy().into_owned();
            if entry.path().is_dir() {
                name.push('/');
            }
            name
        })
        .collect();
    names.sort_by_key(|name| name.to_lowercase());
    let total = names.len();
    names.truncate(limit);
    let (mut text, shown) = head(&names);
    if total == 0 {
        text = "(empty directory)".into();
    } else if shown < total {
        text.push_str(&format!("\n\n[{shown} of {total} entries]"));
    }
    Ok(Output::ok(text))
}

#[cfg(test)]
mod tests {
    use super::super::{test_box, test_call};
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn pages_create_parents_and_overwrite() {
        let dir = tempfile::TempDir::new().unwrap();
        let tools = test_box(dir.path());
        let text: String = (1..=2500).map(|n| format!("line {n}\n")).collect();
        let args = json!({"path":"a/b/c.txt","content":text});
        assert!(test_call(&tools, "write", args).await.0);
        let (ok, page) = test_call(&tools, "read", json!({"path":"a/b/c.txt"})).await;
        assert!(ok && page.contains("line 2000\n") && !page.contains("line 2001\n"));
        assert!(page.ends_with("[Lines 1-2000 of 2501. Use offset=2001 to continue.]"));
        let args = json!({"path":"a/b/c.txt","offset":"2500","limit":5});
        assert_eq!(test_call(&tools, "read", args).await.1, "line 2500\n");
        assert!(!test_call(&tools, "read", json!({"path":"a/b/c.txt","offset":9999})).await.0);
        let args = json!({"path":"a/b/c.txt","content":"new"});
        assert!(test_call(&tools, "write", args).await.1.starts_with("Replaced"));
        std::fs::write(dir.path().join(".env"), "x").unwrap();
        assert_eq!(test_call(&tools, "ls", json!({})).await.1, ".env\na/");
    }

    #[tokio::test]
    async fn pictures_are_attached_and_binaries_are_refused() {
        let dir = tempfile::TempDir::new().unwrap();
        image::DynamicImage::new_rgb8(2, 1).save(dir.path().join("p.png")).unwrap();
        std::fs::write(dir.path().join("broken.png"), [0x89, b'P', b'N', b'G', 0, 1]).unwrap();
        std::fs::write(dir.path().join("b.bin"), [1, 0, 2]).unwrap();
        let tools = test_box(dir.path());
        let output = read(&tools, &json!({"path":"p.png"})).ok().unwrap();
        assert!(matches!(&output.content[1], Block::Image { mime, .. } if mime == "image/png"));
        assert!(read(&tools, &json!({"path":"broken.png"})).is_err());
        assert!(read(&tools, &json!({"path":"b.bin"})).is_err());
    }

    #[test]
    fn windows_match_splitting_the_whole_file() {
        // Returns short reads, so that lines and characters cross them.
        struct Slow<'a>(&'a [u8], usize);
        impl std::io::Read for Slow<'_> {
            fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
                let n = self.0.len().min(self.1).min(buffer.len());
                buffer[..n].copy_from_slice(&self.0[..n]);
                self.0 = &self.0[n..];
                Ok(n)
            }
        }
        let long = "x".repeat(MAX_BYTES);
        let mut bad = b"ok\n\xe5\xba\nabc\xff".to_vec();
        bad.extend(b"\xff".repeat(MAX_BYTES / 2));
        bad.extend(b"\nend");
        let files: Vec<Vec<u8>> = vec![
            vec![],
            b"\n".to_vec(),
            b"one".to_vec(),
            "序\r\n苹果\n\n尾".into(),
            format!("a\n{long}\nb\n").into(),
            format!("{}\nb", &long[1..]).into(),
            format!("{}\nb\n{long}{long}\nc", &long[4..]).into(),
            "line of text\n".repeat(9000).into(),
            "\n".repeat(70_000).into(),
            bad,
        ];
        for data in &files {
            let text = String::from_utf8_lossy(data);
            let all: Vec<String> = text.split('\n').map(str::to_owned).collect();
            for start in [1, 2, 3, 4, 2500, all.len(), all.len() + 1] {
                for limit in [1, 2, 3, MAX_LINES] {
                    for step in [7, 1 << 20] {
                        let (lines, total) = window(Slow(data, step), start, limit).unwrap();
                        assert_eq!(total, all.len());
                        let from = (start - 1).min(total);
                        let wanted = &all[from..total.min(from + limit)];
                        assert_eq!(head(&lines), head(wanted), "{start} {limit}");
                    }
                }
            }
        }
    }
}
