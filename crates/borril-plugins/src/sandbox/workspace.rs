use borril_kernel::InstanceId;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

const NAME_LEN: usize = 64;
const LOCK_SUFFIX: &str = ".lock";

/// Keeps a workspace in use, so the expiry sweep and
/// [`SandboxPlugin::remove_workspace`](crate::SandboxPlugin::remove_workspace) leave it alone.
///
/// Every sandbox tool call holds one for as long as it runs. Hosts that read or change a
/// workspace's files themselves should hold one too. Dropping it records the time as the
/// workspace's last use and releases it.
#[derive(Debug)]
pub struct WorkspaceLease {
    file: File,
    dir: PathBuf,
}

impl WorkspaceLease {
    /// Returns the workspace directory, which exists while the lease is held.
    pub fn path(&self) -> &Path {
        &self.dir
    }
}

impl Drop for WorkspaceLease {
    fn drop(&mut self) {
        let _ = self.file.set_modified(SystemTime::now());
    }
}

/// What an expiry sweep did, as returned by
/// [`SandboxPlugin::sweep_expired_workspaces_at`](crate::SandboxPlugin::sweep_expired_workspaces_at).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SweepReport {
    /// Workspace directories that were removed.
    pub removed: Vec<PathBuf>,
    /// Workspaces skipped because a call or a lease was using them.
    pub in_use: usize,
    /// Workspaces used within the expiry period.
    pub kept: usize,
    /// Workspaces that could not be removed, with the reason.
    pub failed: Vec<(PathBuf, String)>,
}

pub(crate) fn workspace_name(instance: &InstanceId) -> String {
    format!("{:x}", Sha256::digest(instance.canonical().as_bytes()))
}

pub(crate) fn workspace_dir(root: &Path, instance: &InstanceId) -> PathBuf {
    root.join(workspace_name(instance))
}

fn lock_path(root: &Path, name: &str) -> PathBuf {
    root.join(format!("{name}{LOCK_SUFFIX}"))
}

fn is_workspace_name(name: &str) -> bool {
    name.len() == NAME_LEN && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn create_private_dir(path: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

fn open_lock(path: &Path) -> io::Result<(File, bool)> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).mode(0o600);
    loop {
        match options.clone().create_new(true).open(path) {
            Ok(file) => return Ok((file, true)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        match options.open(path) {
            Ok(file) => return Ok((file, false)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
}

fn is_current(file: &File, path: &Path) -> io::Result<bool> {
    let held = file.metadata()?;
    match fs::symlink_metadata(path) {
        Ok(linked) => Ok(held.dev() == linked.dev() && held.ino() == linked.ino()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e),
    }
}

pub(crate) fn acquire(root: &Path, instance: &InstanceId) -> io::Result<WorkspaceLease> {
    create_private_dir(root)?;
    let name = workspace_name(instance);
    let lock = lock_path(root, &name);
    let dir = root.join(&name);
    loop {
        let (file, _) = open_lock(&lock)?;
        file.lock_shared()?;
        if !is_current(&file, &lock)? {
            continue;
        }
        file.set_modified(SystemTime::now())?;
        create_private_dir(&dir)?;
        return Ok(WorkspaceLease { file, dir });
    }
}

pub(crate) fn remove(root: &Path, instance: &InstanceId) -> io::Result<bool> {
    let name = workspace_name(instance);
    let lock = lock_path(root, &name);
    let dir = root.join(&name);
    if !dir.exists() && !lock.exists() {
        return Ok(false);
    }
    loop {
        let (file, _) = match open_lock(&lock) {
            Ok(opened) => opened,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        };
        file.lock()?;
        if !is_current(&file, &lock)? {
            continue;
        }
        let existed = dir.exists();
        remove_tree(&dir)?;
        fs::remove_file(&lock)?;
        return Ok(existed);
    }
}

enum Swept {
    Removed,
    InUse,
    Kept,
}

pub(crate) fn sweep(root: &Path, expiry: Duration, now: SystemTime) -> io::Result<SweepReport> {
    let mut report = SweepReport::default();
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(report),
        Err(e) => return Err(e),
    };
    let mut names: Vec<String> = Vec::new();
    for entry in entries {
        let entry = entry?;
        let Ok(file_name) = entry.file_name().into_string() else {
            continue;
        };
        let file_type = entry.file_type()?;
        let name = if file_type.is_dir() {
            file_name
        } else if let Some(stem) = file_name.strip_suffix(LOCK_SUFFIX)
            && file_type.is_file()
        {
            stem.to_owned()
        } else {
            continue;
        };
        if is_workspace_name(&name) {
            names.push(name);
        }
    }
    names.sort();
    names.dedup();
    for name in names {
        let dir = root.join(&name);
        match sweep_one(root, &name, expiry, now) {
            Ok(Swept::Removed) => report.removed.push(dir),
            Ok(Swept::InUse) => report.in_use += 1,
            Ok(Swept::Kept) => report.kept += 1,
            Err(e) => report.failed.push((dir, e.to_string())),
        }
    }
    Ok(report)
}

fn sweep_one(root: &Path, name: &str, expiry: Duration, now: SystemTime) -> io::Result<Swept> {
    let lock = lock_path(root, name);
    let dir = root.join(name);
    let (file, created) = open_lock(&lock)?;
    match file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(Swept::InUse),
        Err(TryLockError::Error(e)) => return Err(e),
    }
    if !is_current(&file, &lock)? {
        return Ok(Swept::InUse);
    }
    let last_used = if created {
        let used = fs::symlink_metadata(&dir)
            .and_then(|m| m.modified())
            .unwrap_or(now);
        file.set_modified(used)?;
        used
    } else {
        file.metadata()?.modified()?
    };
    if now.duration_since(last_used).unwrap_or_default() < expiry {
        return Ok(Swept::Kept);
    }
    remove_tree(&dir)?;
    fs::remove_file(&lock)?;
    Ok(Swept::Removed)
}

fn remove_tree(dir: &Path) -> io::Result<()> {
    match fs::remove_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            open_up(dir);
            match fs::remove_dir_all(dir) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
                other => other,
            }
        }
        Err(e) => Err(e),
    }
}

fn open_up(dir: &Path) {
    let mut pending = vec![dir.to_path_buf()];
    while let Some(current) = pending.pop() {
        let _ = fs::set_permissions(&current, fs::Permissions::from_mode(0o700));
        let Ok(entries) = fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            if entry.file_type().is_ok_and(|t| t.is_dir()) {
                pending.push(entry.path());
            }
        }
    }
}

pub(crate) fn disk_usage(dir: &Path) -> io::Result<u64> {
    let mut total = 0u64;
    let mut linked: HashSet<(u64, u64)> = HashSet::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(current) = pending.pop() {
        let entries = match fs::read_dir(&current) {
            Ok(entries) => entries,
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                fs::set_permissions(&current, fs::Permissions::from_mode(0o700))?;
                fs::read_dir(&current)?
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        for entry in entries {
            let entry = entry?;
            let meta = match entry.metadata() {
                Ok(meta) => meta,
                Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            if meta.nlink() > 1 && !meta.is_dir() && !linked.insert((meta.dev(), meta.ino())) {
                continue;
            }
            total = total.saturating_add(meta.blocks().saturating_mul(512).max(meta.len()));
            if meta.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_names_are_hex_digests() {
        let name = workspace_name(&InstanceId::new("t", "u"));
        assert!(is_workspace_name(&name));
        assert!(!is_workspace_name("lost+found"));
        assert!(!is_workspace_name(&name.to_uppercase()));
    }
}
