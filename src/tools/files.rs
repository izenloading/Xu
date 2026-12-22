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

fn bytes(path: &Path) -> Answer<Vec<u8>> {
    let error = |e: std::io::Error| format!("Cannot read {}: {e}", path.display());
    let meta = path.metadata().map_err(error)?;
    if !meta.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    if meta.len() > MAX_FILE {
        return Err(format!("{} is too large to read, use bash", path.display()));
    }
    let mut data = Vec::new();
    std::fs::File::open(path)
        .and_then(|f| f.take(MAX_FILE).read_to_end(&mut data))
        .map_err(error)?;
    Ok(data)
}

/// Load a picture within the default coding-agent limits, without running a shell helper.
pub fn picture(path: &Path) -> Answer<Option<Block>> {
    let data = bytes(path)?;
    let Some(kind) = mime(&data) else { return Ok(None) };
    crate::images::from_file(&data, kind).map(Some).map_err(|e| format!("{}: {e}", path.display()))
}

pub fn read(tools: &Toolbox, args: &Value) -> Answer {
    let name = need(args, "path")?;
    let path = tools.path(name);
    if path.is_dir() {
        return ls(tools, args);
    }
    if let Some(image) = picture(&path)? {
        return Ok(Output {
            content: vec![Block::text(format!("Image file {name}")), image],
            error: false,
            details: Value::Null,
        });
    }
    let data = bytes(&path)?;
    if data.iter().take(8192).any(|b| *b == 0) {
        return Err(format!("{name} is a binary file of {} bytes", data.len()));
    }
    let text = String::from_utf8_lossy(&data);
    let lines: Vec<String> = text.split('\n').map(str::to_owned).collect();
    let total = lines.len();
    let start = count(args, "offset")?.unwrap_or(1).max(1);
    if start > total {
        return Err(format!("offset {start} is past the end of the file ({total} lines)"));
    }
    let asked = count(args, "limit")?.unwrap_or(usize::MAX).max(1);
    let wanted = &lines[start - 1..total.min((start - 1).saturating_add(asked.min(MAX_LINES)))];
    let (mut text, shown) = head(wanted);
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
}
