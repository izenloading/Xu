//! Replacements are matched exactly first, then with typographic differences ignored. Either way
//! only the matched bytes change.

use serde_json::Value;
use similar::TextDiff;
use unicode_normalization::UnicodeNormalization;
use unicode_segmentation::UnicodeSegmentation;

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

/// Text as it compares when typography is ignored.
fn fold(text: &str) -> String {
    text.nfkc()
        .map(|c| match c {
            '\u{2018}'..='\u{201B}' => '\'',
            '\u{201C}'..='\u{201F}' => '"',
            '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
            '\u{A0}' | '\u{2002}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => ' ',
            c => c,
        })
        .collect()
}

/// Start of every occurrence, including ones that overlap.
fn hits<'a>(text: &'a str, wanted: &'a str) -> impl Iterator<Item = usize> + 'a {
    let step = wanted.chars().next().map_or(1, char::len_utf8);
    let mut from = 0;
    std::iter::from_fn(move || {
        let at = from + text.get(from..)?.find(wanted)?;
        from = at + step;
        Some(at)
    })
}

/// A copy to search in, without typography or space at the end of lines. Every match is mapped
/// back, so that nothing outside of it is rewritten.
struct Folded<'a> {
    content: &'a str,
    simple: String,
    /// Start of each line in `content` and in `simple`.
    starts: Vec<(usize, usize)>,
}

impl<'a> Folded<'a> {
    fn new(content: &'a str) -> Self {
        let mut simple = String::with_capacity(content.len());
        let mut starts = Vec::new();
        let mut from = 0;
        for line in content.split('\n') {
            if from > 0 {
                simple.push('\n');
            }
            starts.push((from, simple.len()));
            simple.push_str(fold(line).trim_end());
            from += line.len() + 1;
        }
        Self { content, simple, starts }
    }

    /// Up to two matches as (start, end, whether they include the space that ends the line).
    fn find(&self, old: &str) -> Vec<(usize, usize, bool)> {
        let (mut full, last) = match old.rsplit_once('\n') {
            Some((head, last)) => (Folded::new(head).simple + "\n", last),
            None => (String::new(), old),
        };
        full.push_str(&fold(last));
        let mut found: Vec<_> =
            hits(&self.simple, &full).take(2).map(|at| (at, at + full.len(), false)).collect();
        let short = &full[..full.len() - fold(last).len() + fold(last).trim_end().len()];
        if short.len() < full.len() && !short.is_empty() {
            let ends = |at: &usize| matches!(self.simple.as_bytes().get(*at), None | Some(b'\n'));
            let ending = hits(&self.simple, short).map(|at| (at, at + short.len(), true));
            found.extend(ending.filter(|(_, end, _)| ends(end)).take(2));
        }
        found
    }

    /// Where a position of `simple` is in `content`, unless it is inside of a character.
    fn original(&self, offset: usize, end: bool, spaces: bool) -> Option<usize> {
        let n = self.starts.partition_point(|(_, start)| *start <= offset) - 1;
        let (from, start) = self.starts[n];
        let next = self.starts.get(n + 1);
        let line = &self.content[from..next.map_or(self.content.len(), |(from, _)| from - 1)];
        let width = next.map_or(self.simple.len(), |(_, start)| start - 1) - start;
        let at = offset - start;
        if spaces || !end && at == width {
            // The line ending itself, which may include a carriage return.
            return Some(from + line.strip_suffix('\r').unwrap_or(line).len());
        }
        if at == 0 {
            return Some(from);
        }
        let parts: Vec<_> = line.grapheme_indices(true).map(|(i, g)| (i, g, fold(g))).collect();
        if parts.iter().map(|(_, _, simple)| simple.as_str()).collect::<String>() != fold(line) {
            return None;
        }
        let mut sum = 0;
        for (i, grapheme, simple) in parts {
            if !end && sum == at {
                return Some(from + i);
            }
            sum += simple.len();
            if end && sum == at {
                return Some(from + i + grapheme.len());
            }
        }
        None
    }
}

struct Found {
    start: usize,
    end: usize,
    edit: usize,
    /// The matched lines end in CRLF although other lines of the file do not.
    crlf: bool,
}

/// Find each text once, exactly if possible.
fn locate(content: &str, edits: &[Edit], name: &str) -> Answer<Vec<Found>> {
    let mut folded = None;
    let mut found = Vec::new();
    for (i, edit) in edits.iter().enumerate() {
        let which = if edits.len() == 1 { "the text".into() } else { format!("edits[{i}]") };
        let old = &edit.old;
        let mut matches: Vec<_> =
            hits(content, old).take(2).map(|at| (at, at + old.len(), false)).collect();
        let exact = !matches.is_empty();
        if !exact {
            matches = folded.get_or_insert_with(|| Folded::new(content)).find(old);
        }
        let (mut start, mut end, spaces) = match matches[..] {
            [] => {
                return Err(format!(
                    "Could not find {which} in {name}. oldText must match the file exactly, \
                     including whitespace and newlines. Read the file again if it has changed."
                ));
            },
            [one] => one,
            _ => {
                return Err(format!(
                    "Found at least 2 occurrences of {which} in {name}. Add surrounding lines to \
                     make it unique."
                ));
            },
        };
        if let Some(folded) = folded.as_ref().filter(|_| !exact) {
            let range =
                folded.original(start, false, false).zip(folded.original(end, true, spaces));
            (start, end) = range.ok_or_else(|| {
                format!(
                    "{which} starts or ends with part of a character in {name}. Copy the text \
                     exactly or include more of the line."
                )
            })?;
        }
        let lines = content[start..end].matches('\n').count();
        let crlf = lines > 0 && lines == content[start..end].matches("\r\n").count();
        found.push(Found { start, end, edit: i, crlf });
    }
    found.sort_unstable_by_key(|found| (found.start, found.end));
    if let Some(pair) = found.windows(2).find(|pair| pair[0].end > pair[1].start) {
        return Err(format!(
            "edits[{}] and edits[{}] overlap in {name}. Merge them into one edit.",
            pair[0].edit, pair[1].edit
        ));
    }
    Ok(found)
}

fn splice(content: &str, found: &[Found], edits: &[Edit]) -> String {
    let mut out = String::with_capacity(content.len());
    let mut at = 0;
    for one in found {
        out.push_str(&content[at..one.start]);
        let new = &edits[one.edit].new;
        if one.crlf {
            out.push_str(&new.replace('\n', "\r\n"));
        } else {
            out.push_str(new);
        }
        at = one.end;
    }
    out.push_str(&content[at..]);
    out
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
    let changed = splice(&content, &locate(&content, &edits, name)?, &edits);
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
    fn typography_is_ignored_only_to_find_the_text() {
        let content = "keep “this”  \nsay “hi” \nend—\n";
        let edit = json!({"oldText":"say \"hi\"\n","newText":"say \"bye\"\n"});
        assert_eq!(apply(content, edit).unwrap(), "keep “this”  \nsay \"bye\"\nend—\n");
        let edit = json!({"edits":[{"oldText":"end-","newText":"fin"},
            {"oldText":"keep \"this\"","newText":"kept"}]});
        assert_eq!(apply(content, edit).unwrap(), "kept  \nsay “hi” \nfin\n");
        assert!(apply(content, json!({"oldText":"nope","newText":""})).is_err());
        assert!(apply("same", json!({"oldText":"same","newText":"same"})).is_err());
    }

    fn swap(content: &str, old: &str, new: &str) -> Answer<String> {
        apply(content, json!({"oldText":old,"newText":new}))
    }

    #[test]
    fn overlapping_candidates_are_ambiguous() {
        for (content, old) in [
            ("banana", "ana"),
            ("\n\n\n", "\n\n"),
            ("中中中", "中中"),
            ("“a” “a” “a”", "\"a\" \"a\""),
            ("“x” ＂x＂", "\"x\""),
        ] {
            assert!(swap(content, old, "X").unwrap_err().contains("2 occurrences"), "{content}");
        }
        // An exact match wins over a loose one elsewhere.
        assert_eq!(swap("“x” \"x\"", "\"x\"", "y").unwrap(), "“x” y");
        let both = json!({"edits":[{"oldText":"\"x\"","newText":"y"},
            {"oldText":"z-z","newText":"w"}]});
        assert_eq!(apply("“x” \"x\" z—z", both).unwrap(), "“x” y w");
    }

    #[test]
    fn loose_matches_change_only_the_selected_bytes() {
        for (content, old, new, after) in [
            ("[\"Ａ—１\", “old”]  \n", "\"old\"", "new", "[\"Ａ—１\", new]  \n"),
            ("ﬁ “a” ﬁ e\u{301}\n", "\"a\"", "b", "ﬁ b ﬁ e\u{301}\n"),
            ("“苹果”，ＡＢ\t\n", "\"苹果\"", "梨", "梨，ＡＢ\t\n"),
            ("x ﬁne —\n", "fine -", "ok", "x ok\n"),
            ("caf\u{e9} — e\u{301}\n", "cafe\u{301} -", "tea", "tea e\u{301}\n"),
            ("ｶﾞ “a”", "ガ \"a\"", "b", "b"),
            // Trailing space is part of the match only if it was asked for or lies inside.
            ("“a”  \nb  \n", "\"a\"\nb", "c", "c  \n"),
            ("“a” \t\nb", "\"a\" ", "c", "c\nb"),
            ("“a” b", "\"a\" ", "c ", "c b"),
            ("a  \n“b”", "\n\"b\"", "\nc", "a  \nc"),
            // Files with mixed line endings keep each of them.
            ("k  \r\na “q”\r\nb\r\nc\n", "a \"q\"\nb", "a\nd", "k  \r\na\r\nd\r\nc\n"),
            ("a “q”\r\nb\n", "\"q\"", "r", "a r\r\nb\n"),
            ("\u{feff}“a”  \r\nb\r\n", "\"a\"", "c", "\u{feff}c  \r\nb\r\n"),
        ] {
            assert_eq!(swap(content, old, new).as_deref(), Ok(after), "{content:?} {old:?}");
        }
        assert!(swap("“foobar”", "\"foo ", "x").is_err());
        // The match would start or end within one written character.
        for (content, old) in [("ﬁ “a”", "i \"a\""), ("“a” ﬁ", "\"a\" f"), ("— ½", "- 1")]
        {
            assert!(swap(content, old, "x").unwrap_err().contains("part of a character"));
        }
        let overlap = json!({"edits":[{"oldText":"\"a\" b","newText":"1"},
            {"oldText":"b","newText":"2"}]});
        assert!(apply("“a” b", overlap).unwrap_err().contains("overlap"));
    }
}
