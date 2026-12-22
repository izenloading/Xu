//! Private, provider-scoped API keys and subscription credentials in pi auth.json format.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rustix::fs::{FlockOperation, flock};
use serde_json::{Map, Value, json};

use super::message::{Fault, Outcome};

pub mod oauth;

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

pub struct Credential {
    /// A key, or a `!command` that prints one.
    pub key: String,
    /// Variables that take priority over the environment for this provider.
    pub env: BTreeMap<String, String>,
}

pub fn path(home: &Path) -> PathBuf {
    home.join("auth.json")
}

pub(super) fn load(home: &Path) -> Outcome<Map<String, Value>> {
    read_map(path(home))
}

fn read_map(path: PathBuf) -> Outcome<Map<String, Value>> {
    let failed = |what: String| Fault::failed(format!("{}: {what}", path.display()));
    match std::fs::read(&path) {
        Ok(data) if data.iter().all(u8::is_ascii_whitespace) => Ok(Map::new()),
        Ok(data) => {
            match serde_json::from_slice(data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&data)) {
                Ok(Value::Object(map)) => Ok(map),
                Ok(_) => Err(failed("expected an object".into())),
                Err(e) => Err(failed(e.to_string())),
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Map::new()),
        Err(e) => Err(failed(e.to_string())),
    }
}

pub(super) fn credential(entry: &Value) -> Option<Credential> {
    if entry["type"] != "api_key" {
        return None;
    }
    let key = entry["key"].as_str().map(str::trim).filter(|k| !k.is_empty())?.to_owned();
    let env = entry["env"]
        .as_object()
        .map(|env| {
            env.iter().filter_map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned()))).collect()
        })
        .unwrap_or_default();
    Some(Credential { key, env })
}

/// Every stored API key, by provider.
pub fn keys(home: &Path) -> Outcome<Vec<(String, Credential)>> {
    Ok(load(home)?
        .iter()
        .filter_map(|(provider, entry)| Some((provider.clone(), credential(entry)?)))
        .collect())
}

pub fn key(home: &Path, provider: &str) -> Outcome<Option<Credential>> {
    Ok(load(home)?.get(provider).and_then(credential))
}

fn save(home: &Path, map: &Map<String, Value>) -> Outcome<()> {
    save_map(home, path(home), map)
}

fn save_map(home: &Path, path: PathBuf, map: &Map<String, Value>) -> Outcome<()> {
    let failed = |e: std::io::Error| Fault::failed(format!("{}: {e}", path.display()));
    // A temporary file is readable by this user only, and the rename keeps that.
    let mut file = tempfile::NamedTempFile::new_in(home).map_err(failed)?;
    file.write_all(format!("{:#}\n", Value::Object(map.clone())).as_bytes()).map_err(failed)?;
    file.as_file().sync_all().map_err(failed)?;
    file.persist(&path).map_err(|e| failed(e.error))?;
    Ok(())
}

/// pi keeps account-specific model metadata separate from credentials. Never
/// publish a catalog obtained while another process was changing the login.
pub(super) fn catalogs(home: &Path) -> Outcome<Map<String, Value>> {
    read_map(home.join("models-store.json"))
}

pub(super) fn cache_catalog(
    home: &Path,
    provider: &str,
    credential: &Value,
    models: Value,
) -> Outcome<()> {
    let _lock = write_lock(home)?;
    if load(home)?.get(provider) != Some(credential) {
        return Err(Fault::failed(format!("credentials for {provider} changed, please retry")));
    }
    let mut entries = catalogs(home)?;
    entries.insert(provider.into(), json!({"models":models,"checkedAt":now()}));
    save_map(home, home.join("models-store.json"), &entries)
}

/// Called with the writer lock held. A broken cache must not block logout.
fn forget_catalog(home: &Path, provider: &str) {
    if let Ok(mut entries) = catalogs(home)
        && entries.remove(provider).is_some()
    {
        let _ = save_map(home, home.join("models-store.json"), &entries);
    }
}

fn lock_file(home: &Path, name: &str) -> Outcome<File> {
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .mode(0o600)
        .open(home.join(name))
        .map_err(|e| Fault::failed(format!("cannot open {name}: {e}")))
}

// Lock a separate inode because save() replaces auth.json. Never wait on HTTP while holding it.
fn write_lock(home: &Path) -> Outcome<File> {
    let file = lock_file(home, ".auth.lock")?;
    flock(&file, FlockOperation::LockExclusive)
        .map_err(|_| Fault::failed("cannot lock auth.json"))?;
    Ok(file)
}

pub fn store_oauth(home: &Path, provider: &str, entry: Value) -> Outcome<()> {
    validate_oauth(&entry, provider)?;
    replace(home, provider, entry)
}

fn replace(home: &Path, provider: &str, entry: Value) -> Outcome<()> {
    let _lock = write_lock(home)?;
    let mut map = load(home)?;
    map.insert(provider.into(), entry);
    forget_catalog(home, provider);
    save(home, &map)
}

fn validate_oauth(entry: &Value, provider: &str) -> Outcome<u64> {
    if entry["type"] == "oauth"
        && entry["access"].as_str().is_some_and(|v| !v.trim().is_empty())
        && entry["refresh"].is_string()
        && let Some(expires) = entry["expires"].as_u64()
    {
        return Ok(expires);
    }
    Err(Fault::failed(format!("invalid credentials, run /login {provider}")))
}

/// Single-use refresh tokens must be rotated only once across concurrent processes.
/// A login or logout made while the provider is responding always wins.
pub(super) async fn fresh(
    home: &Path,
    provider: &str,
    entry: &Value,
    refresh: impl AsyncFnOnce(&Value) -> Outcome<Value>,
) -> Outcome<Value> {
    if validate_oauth(entry, provider)? > now() {
        return Ok(entry.clone());
    }
    let guard = lock_file(home, ".refresh.lock")?;
    tokio::time::timeout(Duration::from_secs(70), async {
        loop {
            match flock(&guard, FlockOperation::NonBlockingLockExclusive) {
                Ok(()) => return Ok(()),
                Err(rustix::io::Errno::WOULDBLOCK) => {
                    tokio::time::sleep(Duration::from_millis(50)).await
                },
                Err(_) => return Err(Fault::failed("cannot lock credential refresh")),
            }
        }
    })
    .await
    .map_err(|_| Fault::failed("timed out waiting for credential refresh"))??;
    let old = load(home)?.remove(provider).unwrap_or_default();
    if validate_oauth(&old, provider)? > now() {
        return Ok(old);
    }
    let updated = refresh(&old).await;
    let _lock = write_lock(home)?;
    let mut current = load(home)?;
    if current.get(provider) != Some(&old) {
        return Err(Fault::failed(format!("credentials for {provider} changed, please retry")));
    }
    let updated = updated?;
    if validate_oauth(&updated, provider)? <= now() {
        return Err(Fault::failed(format!("expired credentials, run /login {provider}")));
    }
    current.insert(provider.to_owned(), updated.clone());
    save(home, &current)?;
    Ok(updated)
}

/// Store a key or a `!command`, keeping the provider's other stored settings.
pub fn store(home: &Path, provider: &str, key: &str) -> Outcome<()> {
    store_key(home, provider, key).map(|_| ())
}

fn store_key(home: &Path, provider: &str, key: &str) -> Outcome<Value> {
    let key = key.trim();
    if key.is_empty() {
        return Err(Fault::failed("the key is empty"));
    }
    let _lock = write_lock(home)?;
    let mut map = load(home)?;
    let env = map.get(provider).and_then(|e| e.get("env").cloned());
    let mut entry = json!({"type":"api_key","key":key});
    if let Some(env) = env {
        entry["env"] = env;
    }
    map.insert(provider.into(), entry.clone());
    forget_catalog(home, provider);
    save(home, &map)?;
    Ok(entry)
}

/// Returns whether anything was stored for the provider.
pub fn remove(home: &Path, provider: &str) -> Outcome<bool> {
    let _lock = write_lock(home)?;
    let mut map = load(home)?;
    let found = map.remove(provider).is_some();
    if found {
        forget_catalog(home, provider);
        save(home, &map)?;
    }
    Ok(found)
}

/// Providers with any stored entry, usable or not.
pub fn stored(home: &Path) -> Outcome<Vec<String>> {
    Ok(load(home)?.keys().cloned().collect())
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[tokio::test]
    async fn refresh_rotates_once_and_does_not_restore_a_logged_out_account() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let expired = json!({"type":"oauth","access":"old","refresh":"before","expires":1});
        let rotated =
            json!({"type":"oauth","access":"new","refresh":"after","expires":now()+60_000});
        store_oauth(home, "openai", expired.clone()).unwrap();
        let calls = std::cell::Cell::new(0);
        let operation = async |old: &Value| {
            assert_eq!(old["refresh"], "before");
            calls.set(calls.get() + 1);
            tokio::task::yield_now().await;
            store(home, "other", "changed")?;
            Ok(rotated.clone())
        };
        let (left, right) = tokio::join!(
            fresh(home, "openai", &expired, operation),
            fresh(home, "openai", &expired, operation)
        );
        assert_eq!(left.unwrap(), rotated);
        assert_eq!(right.unwrap(), rotated);
        assert_eq!(calls.get(), 1);
        assert_eq!(load(home).unwrap()["other"]["key"], "changed");
        store_oauth(home, "openai", expired.clone()).unwrap();
        let result = fresh(home, "openai", &expired, async |_| {
            remove(home, "openai")?;
            Ok(rotated.clone())
        })
        .await;
        assert!(result.is_err());
        assert!(!load(home).unwrap().contains_key("openai"));
    }

    #[test]
    fn keys_are_private_and_other_entries_survive() {
        let home = tempfile::TempDir::new().unwrap();
        let oauth = json!({"openai":{"type":"oauth","access":"a","refresh":"r","expires":1}});
        std::fs::write(path(home.path()), oauth.to_string()).unwrap();
        store(home.path(), "anthropic", " sk-ant-test ").unwrap();
        let mode = std::fs::metadata(path(home.path())).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(key(home.path(), "anthropic").unwrap().unwrap().key, "sk-ant-test");
        assert!(key(home.path(), "openai").unwrap().is_none(), "OAuth entries are not keys");
        assert_eq!(stored(home.path()).unwrap(), ["anthropic", "openai"]);
        assert!(remove(home.path(), "anthropic").unwrap());
        assert!(!remove(home.path(), "anthropic").unwrap());
        let text = std::fs::read_to_string(path(home.path())).unwrap();
        assert!(text.contains("refresh") && !text.contains("sk-ant"));
        assert!(store(home.path(), "x", "  ").is_err());
    }
}
