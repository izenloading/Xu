//! Replacements are matched exactly first, then with typographic differences ignored.

use serde_json::Value;
use similar::TextDiff;
use unicode_normalization::UnicodeNormalization;

use super::{Answer, need};

struct Edit {
    old: String,
    new: String,
}

fn field<'a>(value: &'a Value, names: &[&str]) -> Option<&'a str> {
    names.iter().find_map(|name| value[*name].as_str())
}

/// Accept the shapes that models produce: a list, one object, JSON text, or top-level fields.
fn edits(args: &Value) -> Answer<Vec<Edit>> {
    let parsed;
    let list = match &args["edits"] {
        Value::String(text) => {
            parsed = serde_json::from_str::<Value>(text)
                .map_err(|e| format!("edits is not valid JSON: {e}"))?;
            &parsed
        },
        Value::Null => args,
        other => other,
    };
    let items: Vec<&Value> = match list {
        Value::Array(items) => items.iter().collect(),
        other => vec![other],
    };
    let edits: Vec<Edit> = items
        .iter()
        .enumerate()
        .map(|(i, item)| {
            let old = field(item, &["oldText", "old_text", "oldString", "old_string"]);
            let new = field(item, &["newText", "new_text", "newString", "new_string"]);
            match (old, new) {
                (Some(""), _) => Err(format!("edits[{i}].oldText must not be empty")),
                (Some(old), Some(new)) => {
                    Ok(Edit { old: old.replace("\r\n", "\n"), new: new.replace("\r\n", "\n") })
                },
                _ => Err(format!("edits[{i}] needs oldText and newText")),
            }
        })
        .collect::<Answer<_>>()?;
    if edits.is_empty() { Err("edits must not be empty".into()) } else { Ok(edits) }
}

/// One line as it compares when typography is ignored.
fn plain(line: &str) -> String {
    let text: String = line
        .nfkc()
        .map(|c| match c {
            '\u{2018}'..='\u{201B}' => '\'',
            '\u{201C}'..='\u{201F}' => '"',
            '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
            '\u{A0}' | '\u{2002}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
            c => c,
        })
        .collect();
    text.trim_end().to_owned()
}

fn plain_text(text: &str) -> String {
    text.split('\n').map(plain).collect::<Vec<_>>().join("\n")
}

fn locate(
    content: &str,
    edits: &[Edit],
    name: &str,
    fuzzy: bool,
) -> Answer<Vec<(usize, usize, usize)>> {
    let mut found = Vec::new();
    for (i, edit) in edits.iter().enumerate() {
        let old = if fuzzy { plain_text(&edit.old) } else { edit.old.clone() };
        let which = if edits.len() == 1 { "the text".into() } else { format!("edits[{i}]") };
        let hits = if old.is_empty() { 0 } else { content.matches(&old).count() };
        match hits {
            0 => {
                return Err(format!(
                    "Could not find {which} in {name}. oldText must match the file exactly, \
                     including whitespace and newlines. Read the file again if it has changed."
                ));
            },
            1 => {
                let start = content.find(&old).unwrap_or(0);
                found.push((start, start + old.len(), i));
            },
            n => {
                return Err(format!(
                    "Found {n} occurrences of {which} in {name}. Add surrounding lines to make it \
                     unique."
                ));
            },
        }
    }
    found.sort_unstable();
    if let Some(pair) = found.windows(2).find(|pair| pair[0].1 > pair[1].0) {
        return Err(format!(
            "edits[{}] and edits[{}] overlap in {name}. Merge them into one edit.",
            pair[0].2, pair[1].2
        ));
    }
    Ok(found)
}

fn splice(content: &str, found: &[(usize, usize, usize)], edits: &[Edit]) -> String {
    let mut out = String::with_capacity(content.len());
    let mut at = 0;
    for (start, end, i) in found {
        out.push_str(&content[at..*start]);
        out.push_str(&edits[*i].new);
        at = *end;
    }
    out.push_str(&content[at..]);
    out
}

/// Match in the simplified text, then rewrite only the lines that a match touches.
fn fuzzy(content: &str, edits: &[Edit], name: &str) -> Answer<String> {
    let simple = plain_text(content);
    let found = locate(&simple, edits, name, true)?;
    let starts = |text: &str| -> Vec<usize> {
        std::iter::once(0).chain(text.match_indices('\n').map(|(i, _)| i + 1)).collect()
    };
    let (from, to) = (starts(content), starts(&simple));
    let line = |offset: usize| to.partition_point(|start| *start <= offset) - 1;
    let end_of =
        |starts: &[usize], n: usize, text: &str| starts.get(n + 1).copied().unwrap_or(text.len());
    let mut out = String::with_capacity(content.len());
    let mut at = 0;
    let mut i = 0;
    while i < found.len() {
        let first = line(found[i].0);
        let mut last = line(found[i].1 - 1);
        let mut next = i + 1;
        while next < found.len() && line(found[next].0) <= last {
            last = last.max(line(found[next].1 - 1));
            next += 1;
        }
        let base = to[first];
        let group: Vec<_> =
            found[i..next].iter().map(|(s, e, n)| (s - base, e - base, *n)).collect();
        out.push_str(&content[at..from[first]]);
        out.push_str(&splice(&simple[base..end_of(&to, last, &simple)], &group, edits));
        at = end_of(&from, last, content);
        i = next;
    }
    out.push_str(&content[at..]);
    Ok(out)
}

pub(super) fn replace(before: &str, args: &Value) -> Answer<(String, usize)> {
    let name = need(args, "path")?;
    let edits = edits(args)?;
    let (mark, body) = match before.strip_prefix('\u{feff}') {
        Some(body) => ("\u{feff}", body),
        None => ("", before),
    };
    let crlf = body.matches("\r\n").count();
    let windows = crlf > 0 && crlf == body.matches('\n').count();
    let content = if windows { body.replace("\r\n", "\n") } else { body.to_owned() };
    let changed = match locate(&content, &edits, name, false) {
        Ok(found) => splice(&content, &found, &edits),
        Err(error) if error.starts_with("Could not find") => fuzzy(&content, &edits, name)?,
        Err(error) => return Err(error),
    };
    if changed == content {
        return Err(format!("No changes made to {name}: the replacement is identical."));
    }
    let changed = if windows { changed.replace('\n', "\r\n") } else { changed };
    let after = format!("{mark}{changed}");
    Ok((after, edits.len()))
}

pub fn diff(before: &str, after: &str) -> String {
    const LIMIT: usize = 64 * 1024;
    let mut text = TextDiff::configure()
        .timeout(std::time::Duration::from_secs(1))
        .diff_lines(before, after)
        .unified_diff()
        .context_radius(3)
        .to_string();
    if text.len() > LIMIT {
        let mut end = LIMIT;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push_str("\n[diff truncated]");
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn apply(content: &str, args: Value) -> Answer<String> {
        let mut args = args;
        args["path"] = "f".into();
        replace(content, &args).map(|(after, _)| after)
    }

    #[test]
    fn accepts_the_shapes_models_send() {
        let one = json!({"oldText":"a","newText":"b"});
        for args in [
            json!({"edits":[one]}),
            json!({"edits":one}),
            json!({"edits":json!([one]).to_string()}),
            json!({"oldText":"a","newText":"b"}),
            json!({"edits":[{"old_string":"a","new_string":"b"}]}),
        ] {
            assert_eq!(apply("x a\n", args).unwrap(), "x b\n");
        }
        assert!(apply("a", json!({"edits":[]})).is_err());
        assert!(apply("a", json!({"edits":[{"oldText":"a"}]})).is_err());
    }

    #[test]
    fn several_edits_match_the_original_text() {
        let edits = json!({"edits":[{"oldText":"two","newText":"one"},
            {"oldText":"one","newText":"two"}]});
        assert_eq!(apply("one two", edits).unwrap(), "two one");
        let overlap = json!({"edits":[{"oldText":"abc","newText":"1"},
            {"oldText":"cde","newText":"2"}]});
        assert!(apply("abcde", overlap).unwrap_err().contains("overlap"));
        let twice = json!({"oldText":"a","newText":"b"});
        assert!(apply("a a", twice).unwrap_err().contains("2 occurrences"));
    }

    #[test]
    fn line_endings_and_the_byte_order_mark_survive() {
        let edit = json!({"oldText":"b\nc","newText":"x\ny"});
        assert_eq!(apply("\u{feff}a\r\nb\r\nc\r\n", edit).unwrap(), "\u{feff}a\r\nx\r\ny\r\n");
    }

    #[test]
    fn typography_is_ignored_only_on_touched_lines() {
        let content = "keep “this”  \nsay “hi” \nend—\n";
        let edit = json!({"oldText":"say \"hi\"\n","newText":"say \"bye\"\n"});
        assert_eq!(apply(content, edit).unwrap(), "keep “this”  \nsay \"bye\"\nend—\n");
        let edit = json!({"edits":[{"oldText":"end-","newText":"fin"},
            {"oldText":"keep \"this\"","newText":"kept"}]});
        assert_eq!(apply(content, edit).unwrap(), "kept\nsay “hi” \nfin\n");
        assert!(apply(content, json!({"oldText":"nope","newText":""})).is_err());
        assert!(apply("same", json!({"oldText":"same","newText":"same"})).is_err());
    }
}
