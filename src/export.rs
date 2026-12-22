//! Standalone copies of a conversation.

use std::path::Path;

use super::message::{Block, Fault, Message, Outcome, text_of};
use super::session::{Kind, Session};

fn escape(text: &str) -> String {
    text.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;")
}

const STYLE: &str = "body{font:15px/1.6 system-ui,sans-serif;max-width:860px;margin:2rem auto;padding:0 \
     1rem;color:#1d1d1f;background:#fff}pre{white-space:pre-wrap;overflow-wrap:anywhere;font:13px/\
     1.5 ui-monospace,monospace;margin:.4rem 0}section{margin:1.2rem \
     0}.user{background:#eef4ff;border-radius:8px;padding:.6rem \
     1rem}.error{color:#b3261e}details{border-left:3px solid \
     #c9c9ce;padding-left:.8rem;margin:.5rem \
     0}summary{cursor:pointer;color:#5b5b60}img{max-width:100%}@media(prefers-color-scheme:\
     dark){body{color:#e8e8ea;background:#161618}.user{background:#1f2a3d}.error{color:#\
     ff8a80}details{border-color:#48484c}summary{color:#a0a0a6}}";

/// The current branch as one page without scripts or external files.
pub fn html(session: &Session) -> String {
    let title = session.name().unwrap_or_else(|| session.header.id[..8].to_owned());
    let mut body = String::new();
    let image = |block: &Block| match block {
        Block::Image { mime, data } => {
            format!("<img alt=\"\" src=\"data:{};base64,{}\">", escape(mime), escape(data))
        },
        _ => String::new(),
    };
    for entry in session.current() {
        match &entry.kind {
            Kind::Message { message: message @ Message::User { content } } => {
                let images: String = message.content().iter().map(image).collect();
                body.push_str(&format!(
                    "<section class=\"user\"><pre>{}</pre>{images}</section>\n",
                    escape(&text_of(content))
                ));
            },
            Kind::Message { message: Message::Assistant(reply) } => {
                body.push_str("<section>");
                for block in &reply.content {
                    match block {
                        Block::Text { text } => {
                            body.push_str(&format!("<pre>{}</pre>", escape(text)));
                        },
                        Block::Thinking { text, .. } if !text.is_empty() => {
                            body.push_str(&format!(
                                "<details><summary>Thinking</summary><pre>{}</pre></details>",
                                escape(text)
                            ));
                        },
                        Block::ToolCall { name, arguments, .. } => {
                            let text = serde_json::to_string_pretty(arguments).unwrap_or_default();
                            body.push_str(&format!(
                                "<details><summary>{}</summary><pre>{}</pre></details>",
                                escape(name),
                                escape(&text)
                            ));
                        },
                        _ => (),
                    }
                }
                body.push_str("</section>\n");
            },
            Kind::Message { message: Message::ToolResult { name, content, error, .. } } => {
                let images: String = content.iter().map(image).collect();
                body.push_str(&format!(
                    "<details><summary{}>{} result</summary><pre>{}</pre>{images}</details>\n",
                    if *error { " class=\"error\"" } else { "" },
                    escape(name),
                    escape(&text_of(content))
                ));
            },
            Kind::Compaction { summary, .. } => body.push_str(&format!(
                "<details><summary>Compacted</summary><pre>{}</pre></details>\n",
                escape(summary)
            )),
            _ => (),
        }
    }
    format!(
        "<!doctype html>\n<html><head><meta charset=\"utf-8\"><meta name=\"viewport\" \
         content=\"width=device-width\"><title>{0}</title><style>{STYLE}</style></head>\n\
         <body><h1>{0}</h1>\n{body}</body></html>\n",
        escape(&title)
    )
}

/// The format follows the extension: `.jsonl` can be imported again, anything else is HTML.
pub fn write(session: &Session, path: &Path) -> Outcome<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt;
    let text = if path.extension().is_some_and(|ext| ext == "jsonl") {
        session.jsonl()
    } else {
        html(session)
    };
    std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .and_then(|mut file| file.write_all(text.as_bytes()))
        .map_err(|e| Fault::failed(format!("{}: {e}", path.display())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pages_escape_everything() {
        let home = tempfile::TempDir::new().unwrap();
        let mut session = Session::create(home.path(), Path::new("/w"), None).unwrap();
        let text = "<script>alert('x')</script>";
        session.append(Kind::Message { message: Message::user(text) }).unwrap();
        session.append(Kind::Name { name: "</title><b>".into() }).unwrap();
        let page = html(&session);
        assert!(page.contains("</head>\n<body>"));
        assert!(page.contains("&lt;script&gt;") && !page.contains("<script"));
        assert!(!page.contains("</title><b>"));
        let path = home.path().join("out.html");
        write(&session, &path).unwrap();
        assert!(write(&session, &path).is_err(), "never overwrites");
    }
}
