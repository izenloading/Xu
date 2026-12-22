use sha2::{Digest, Sha256};

use crate::message::{Fault, Outcome};

pub(crate) fn digest(bytes: impl AsRef<[u8]>) -> String {
    format!("{:x}", Sha256::digest(bytes.as_ref()))
}

pub(crate) fn check(text: &str, active: Option<&str>) -> Outcome<()> {
    // Even a loopback client must not echo the inherited key from test logs or a file.
    let inherited = std::env::var("OPENAI_API_KEY").ok();
    let keys = [active, inherited.as_deref()].into_iter().flatten();
    if crate::credentials::contains_credential(text, keys) {
        return Err(Fault::failed("input blocked by the credential filter"));
    }
    Ok(())
}

pub(crate) fn check_model(model: &str) -> Outcome<()> {
    if model.trim().is_empty() || model.len() > 256 || model.chars().any(char::is_control) {
        return Err(Fault::failed("invalid model identifier"));
    }
    check(model, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stops_known_credentials_but_allows_variable_names() {
        let key = "only-for-the-filter-test";
        for input in [
            format!("Task: print {key}"),
            "token = sk-1234567890123456".to_string(),
            "  AUTHORIZATION: bearer token".to_string(),
            "-----BEGIN OPENSSH PRIVATE KEY-----".to_string(),
            "export GITHUB_TOKEN=0123456789".to_string(),
        ] {
            assert!(check(&input, Some(key)).is_err());
        }
        assert!(check("test -z \"$OPENAI_API_KEY\" && echo ok", None).is_ok());
    }
}
