//! Best-effort detection of known credential formats in model identifiers.
pub fn contains_credential<'a>(text: &str, keys: impl IntoIterator<Item = &'a str>) -> bool {
    keys.into_iter().any(|key| !key.is_empty() && text.contains(key))
        || text.lines().any(looks_private)
}

fn looks_private(line: &str) -> bool {
    if line.contains("-----BEGIN ") && line.contains("PRIVATE KEY-----") {
        return true;
    }
    if let Some((name, value)) = line.split_once('=')
        && matches!(
            name.trim().trim_start_matches("export "),
            "OPENAI_API_KEY" | "ANTHROPIC_API_KEY" | "AWS_SECRET_ACCESS_KEY" | "GITHUB_TOKEN"
        )
        && value.trim().len() >= 8
    {
        return true;
    }
    let auth = line.trim_start();
    if auth.get(..22).is_some_and(|s| s.eq_ignore_ascii_case("authorization: bearer ")) {
        return true;
    }
    ["sk-", "ghp_", "github_pat_", "AKIA", "xoxb-"].iter().any(|prefix| {
        line.match_indices(prefix).any(|(index, _)| {
            (index == 0 || !line.as_bytes()[index - 1].is_ascii_alphanumeric())
                && line[index + prefix.len()..]
                    .bytes()
                    .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
                    .take(16)
                    .count()
                    >= 16
        })
    })
}
