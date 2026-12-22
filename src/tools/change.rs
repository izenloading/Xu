//! A review covers one resolved path, one version of its bytes and one replacement.
//! Checks protect against ordinary concurrent edits. This is not an OS sandbox.

use std::fs::{self, OpenOptions, Permissions};
use std::io::{ErrorKind, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use rustix::fs::OFlags;
use serde_json::{Value, json};
use tempfile::NamedTempFile;
use tokio_util::sync::CancellationToken;

use super::{Answer, Output, Toolbox, edit, files, need, real};
use crate::message::Block;
use crate::policy::digest;

pub(super) fn workspace_file(root: &Path, path: &Path) -> bool {
    path.strip_prefix(root).is_ok_and(|rest| {
        !rest.components().any(|c| {
            let name = c.as_os_str().to_string_lossy().to_lowercase();
            matches!(name.as_str(), ".git" | ".xu" | ".xaya" | ".xaya-code" | ".xaya-coding")
        })
    })
}

#[derive(PartialEq, Eq)]
struct Version {
    device: u64,
    inode: u64,
    mode: u32,
    hash: String,
}

/// Resolve the parent only. Never replace a symlink or follow its leaf.
fn destination(path: &Path) -> Answer<PathBuf> {
    let parent = path.parent().ok_or("invalid destination")?;
    let leaf = path.file_name().ok_or("missing file name")?;
    Ok(real(parent).join(leaf))
}

fn snapshot(path: &Path) -> Answer<(Option<Version>, String)> {
    let failed = |e: std::io::Error| format!("Cannot inspect {}: {e}", path.display());
    match path.symlink_metadata() {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok((None, String::new())),
        Err(e) => return Err(failed(e)),
        Ok(m) if !m.is_file() || m.nlink() != 1 => {
            return Err("Expected a regular file without symlinks or hard links".into());
        },
        Ok(_) => (),
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(path)
        .map_err(failed)?;
    let meta = file.metadata().map_err(failed)?;
    if !meta.is_file() || meta.nlink() != 1 || meta.permissions().readonly() {
        return Err("Expected a writable regular file without links".into());
    }
    if meta.len() > files::MAX_FILE {
        return Err("File too large for a reviewed change".into());
    }
    let mut data = String::new();
    file.take(files::MAX_FILE + 1).read_to_string(&mut data).map_err(failed)?;
    if data.len() as u64 > files::MAX_FILE || data.contains('\0') {
        return Err("Expected a UTF-8 text file within the file size limit".into());
    }
    let version = Version {
        device: meta.dev(),
        inode: meta.ino(),
        mode: meta.mode() & 0o777,
        hash: digest(&data),
    };
    Ok((Some(version), data))
}

pub(crate) struct Change {
    name: String,
    original: PathBuf,
    target: PathBuf,
    version: Option<Version>,
    after: String,
    diff: String,
    message: String,
}

impl Change {
    pub(super) fn prepare(tools: &Toolbox, tool: &str, args: &Value) -> Answer<Self> {
        let name = need(args, "path")?;
        let original = tools.path(name);
        let target = destination(&original)?;
        let (version, before) = snapshot(&target)?;
        let (after, message) = match tool {
            "edit" => {
                if version.is_none() {
                    return Err(format!("Cannot read {name}: file not found"));
                }
                let (text, blocks) = edit::replace(&before, args)?;
                (text, format!("Replaced {blocks} block(s) in {name}."))
            },
            "write" => {
                let text = need(args, "content")?;
                let verb = if version.is_some() { "Replaced" } else { "Created" };
                (text.to_owned(), format!("{verb} {name} ({} bytes)", text.len()))
            },
            _ => return Err("Expected a file change".into()),
        };
        let diff = edit::diff(&before, &after);
        Ok(Self { name: name.to_owned(), original, target, version, after, diff, message })
    }

    pub(super) fn preview(&self) -> String {
        format!("{}\n{}", self.name, self.diff)
    }

    pub(super) fn in_workspace(&self, root: &Path) -> bool {
        workspace_file(root, &self.target)
    }

    pub(super) fn apply(self, cancel: &CancellationToken) -> Answer {
        let changed = || {
            format!("{} changed since review. Read it again and request a new change.", self.name)
        };
        let failed = |e: std::io::Error| format!("Cannot write {}: {e}", self.name);
        let active = || if cancel.is_cancelled() { Err("cancelled") } else { Ok(()) };
        active()?;
        if destination(&self.original)? != self.target {
            return Err(changed());
        }
        let parent = self.target.parent().ok_or("missing parent directory")?;
        fs::create_dir_all(parent).map_err(failed)?;
        if parent.canonicalize().map_err(failed)? != parent {
            return Err(changed());
        }
        let mut temp = NamedTempFile::new_in(parent).map_err(failed)?;
        temp.write_all(self.after.as_bytes()).map_err(failed)?;
        if let Some(version) = &self.version {
            temp.as_file().set_permissions(Permissions::from_mode(version.mode)).map_err(failed)?;
        }
        temp.as_file().sync_all().map_err(failed)?;
        if destination(&self.original)? != self.target
            || snapshot(&self.target).map_err(|_| changed())?.0 != self.version
        {
            return Err(changed());
        }
        active()?;
        if self.version.is_some() {
            temp.persist(&self.target).map_err(|e| failed(e.error))?;
        } else {
            temp.persist_noclobber(&self.target).map_err(|e| failed(e.error))?;
        }
        Ok(Output {
            content: vec![Block::text(self.message)],
            error: false,
            details: json!({"path":self.name,"diff":self.diff}),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::test_box;
    use std::os::unix::fs::symlink;

    #[test]
    fn preserve_executable_bits_and_reject_replaced_inodes_and_links() {
        let dir = tempfile::tempdir().unwrap();
        let tools = test_box(dir.path());
        let file = dir.path().join("run");
        fs::write(&file, "first").unwrap();
        fs::set_permissions(&file, Permissions::from_mode(0o751)).unwrap();
        let args = json!({"path":"run","content":"next"});
        let proposal = || Change::prepare(&tools, "write", &args).unwrap();
        let token = CancellationToken::new();
        let replaced = proposal();
        let held = fs::File::open(&file).unwrap();
        fs::rename(&file, dir.path().join("original")).unwrap();
        fs::copy(dir.path().join("original"), &file).unwrap();
        assert!(replaced.apply(&token).is_err());
        assert_eq!(fs::read_to_string(&file).unwrap(), "first");
        assert!(proposal().apply(&token).is_ok());
        assert_eq!(fs::read_to_string(&file).unwrap(), "next");
        assert_eq!(file.metadata().unwrap().mode() & 0o777, 0o751);
        drop(held);
        let redirected = proposal();
        fs::rename(&file, dir.path().join("other")).unwrap();
        symlink("other", &file).unwrap();
        assert!(redirected.apply(&token).is_err());
        assert!(Change::prepare(&tools, "write", &args).is_err());
        assert!(file.is_symlink());
    }

    #[test]
    fn cancelled_new_file_does_not_create_directories() {
        let dir = tempfile::tempdir().unwrap();
        let tools = test_box(dir.path());
        let args = json!({"path":"new/nested/file","content":"new"});
        let plan = Change::prepare(&tools, "write", &args).unwrap();
        let token = CancellationToken::new();
        token.cancel();
        assert!(plan.apply(&token).is_err());
        assert!(!dir.path().join("new").exists());
    }
}
