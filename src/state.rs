//! Private user data and opaque session identifiers.

use std::fs::DirBuilder;
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::message::{Fault, Outcome};

pub(crate) fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64
}

fn random_bytes() -> Outcome<[u8; 16]> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|_| Fault::failed("cannot generate identifier"))?;
    Ok(bytes)
}

pub(crate) fn nonce() -> Outcome<String> {
    Ok(format!("{:032x}", u128::from_be_bytes(random_bytes()?)))
}

pub(crate) fn new_uuid() -> Outcome<String> {
    let mut bytes = random_bytes()?;
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex = format!("{:032x}", u128::from_be_bytes(bytes));
    Ok(format!("{}-{}-{}-{}-{}", &hex[..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..]))
}

fn default_home(home: &Path) -> PathBuf {
    // Reuse credentials in place. A broken link or inaccessible home must fail validation.
    [".xu", ".xaya-code", ".xaya-coding"]
        .iter()
        .map(|name| home.join(name))
        .find(|path| !matches!(path.symlink_metadata(), Err(e) if e.kind() == ErrorKind::NotFound))
        .unwrap_or_else(|| home.join(".xu"))
}

pub(crate) fn private_home() -> Outcome<PathBuf> {
    let dir = std::env::var_os("XU_HOME")
        .or_else(|| std::env::var_os("XAYA_CODE_HOME"))
        .or_else(|| std::env::var_os("XAYA_CODING_HOME"))
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| default_home(Path::new(&home))))
        .ok_or_else(|| Fault::failed("set XU_HOME to an absolute private directory"))?;
    ensure_private(&dir)
}

fn ensure_private(raw: &Path) -> Outcome<PathBuf> {
    let invalid = || Fault::failed("XU_HOME must be an absolute private directory");
    if !raw.is_absolute() {
        return Err(invalid());
    }
    let unavailable = |err| Fault::failed(format!("cannot access Xu home: {err}"));
    let dir = raw
        .parent()
        .ok_or_else(invalid)?
        .canonicalize()
        .map_err(unavailable)?
        .join(raw.file_name().ok_or_else(invalid)?);
    if let Err(e) = DirBuilder::new().mode(0o700).create(&dir)
        && e.kind() != ErrorKind::AlreadyExists
    {
        return Err(unavailable(e));
    }
    let meta = dir.symlink_metadata().map_err(unavailable)?;
    if !meta.is_dir()
        || meta.uid() != rustix::process::getuid().as_raw()
        || meta.mode() & 0o7777 != 0o700
    {
        return Err(Fault::failed("Xu home must be private (0700), owned and not a symlink"));
    }
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};

    use super::*;

    #[test]
    fn existing_users_keep_their_home_without_copying_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let current = dir.path().join(".xu");
        let previous = dir.path().join(".xaya-code");
        let legacy = dir.path().join(".xaya-coding");
        assert_eq!(default_home(dir.path()), current);
        ensure_private(&legacy).unwrap();
        assert_eq!(default_home(dir.path()), legacy);
        ensure_private(&previous).unwrap();
        assert_eq!(default_home(dir.path()), previous);
        ensure_private(&current).unwrap();
        assert_eq!(default_home(dir.path()), current);
        fs::set_permissions(&current, fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(default_home(dir.path()), current);
        assert!(ensure_private(&current).is_err());
        let link = dir.path().join("link");
        symlink(legacy, &link).unwrap();
        assert!(ensure_private(&link).is_err());
        assert!(ensure_private(Path::new("relative")).is_err());
    }
}
