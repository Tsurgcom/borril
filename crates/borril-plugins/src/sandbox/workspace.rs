use crate::fsutil::{LOCK_SUFFIX, create_private_dir, lock_path, open_lock};
use borril_kernel::InstanceId;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, TryLockError};
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

const NAME_LEN: usize = 64;
const USAGE_CACHE_LIMIT: usize = 4096;

#[derive(Clone, Copy, Debug)]
struct CachedUsage {
    used: u64,
    lease_mtime: SystemTime,
}

#[derive(Default)]
pub(crate) struct UsageCache {
    entries: Mutex<HashMap<PathBuf, CachedUsage>>,
}

impl UsageCache {
    pub(crate) fn get(&self, dir: &Path, prev_modified: Option<SystemTime>) -> Option<u64> {
        let prev = prev_modified?;
        let map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        map.get(dir)
            .and_then(|entry| (entry.lease_mtime == prev).then_some(entry.used))
    }

    pub(crate) fn invalidate(&self, dir: &Path) {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(dir);
    }

    pub(crate) fn record_measured(&self, dir: PathBuf, used: u64, lease_mtime: Option<SystemTime>) {
        let Some(lease_mtime) = lease_mtime else {
            return;
        };
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= USAGE_CACHE_LIMIT && !map.contains_key(&dir) {
            map.clear();
        }
        map.insert(dir, CachedUsage { used, lease_mtime });
    }

    pub(crate) fn record_estimated(
        &self,
        dir: PathBuf,
        prev_modified: Option<SystemTime>,
        used: u64,
        lease_mtime: Option<SystemTime>,
    ) {
        let (Some(prev), Some(lease_mtime)) = (prev_modified, lease_mtime) else {
            return;
        };
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get_mut(&dir)
            && entry.lease_mtime == prev
        {
            entry.used = used;
            entry.lease_mtime = lease_mtime;
        }
    }

    pub(crate) fn refresh_mtime(
        &self,
        dir: &Path,
        prev_modified: Option<SystemTime>,
        lease_mtime: Option<SystemTime>,
    ) {
        let (Some(prev), Some(lease_mtime)) = (prev_modified, lease_mtime) else {
            return;
        };
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = map.get_mut(dir)
            && entry.lease_mtime == prev
        {
            entry.lease_mtime = lease_mtime;
        }
    }
}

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
    prev_modified: Option<SystemTime>,
    stamped: bool,
}

impl WorkspaceLease {
    /// Returns the workspace directory, which exists while the lease is held.
    pub fn path(&self) -> &Path {
        &self.dir
    }

    pub(crate) fn prev_modified(&self) -> Option<SystemTime> {
        self.prev_modified
    }

    pub(crate) fn stamp_modified(&mut self) -> Option<SystemTime> {
        let _ = self.file.set_modified(SystemTime::now());
        self.stamped = true;
        self.file
            .metadata()
            .ok()
            .and_then(|meta| meta.modified().ok())
    }
}

impl Drop for WorkspaceLease {
    fn drop(&mut self) {
        if !self.stamped {
            let _ = self.file.set_modified(SystemTime::now());
        }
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

fn workspace_lock(root: &Path, name: &str) -> PathBuf {
    lock_path(&root.join(name))
}

fn is_workspace_name(name: &str) -> bool {
    name.len() == NAME_LEN && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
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
    let lock = workspace_lock(root, &name);
    let dir = root.join(&name);
    loop {
        let (file, created) = open_lock(&lock)?;
        file.lock_shared()?;
        if !is_current(&file, &lock)? {
            continue;
        }
        let prev_modified = if created {
            None
        } else {
            file.metadata().ok().and_then(|meta| meta.modified().ok())
        };
        file.set_modified(SystemTime::now())?;
        create_private_dir(&dir)?;
        return Ok(WorkspaceLease {
            file,
            dir,
            prev_modified,
            stamped: false,
        });
    }
}

pub(crate) fn remove(root: &Path, instance: &InstanceId) -> io::Result<bool> {
    let name = workspace_name(instance);
    let lock = workspace_lock(root, &name);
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
    let lock = workspace_lock(root, name);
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
    if created {
        file.set_modified(now)?;
        return Ok(Swept::Kept);
    }
    let last_used = file.metadata()?.modified()?;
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

    #[test]
    fn usage_cache_cas_prevents_stale_reader_from_overwriting_newer_write() {
        let cache = UsageCache::default();
        let dir = PathBuf::from("/tmp/ws-cas");
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(100);
        let t1 = SystemTime::UNIX_EPOCH + Duration::from_secs(101);
        let t2 = SystemTime::UNIX_EPOCH + Duration::from_secs(102);

        cache.record_measured(dir.clone(), 4096, Some(t0));
        assert_eq!(cache.get(&dir, Some(t0)), Some(4096));

        cache.record_measured(dir.clone(), 16384, Some(t1));

        cache.refresh_mtime(&dir, Some(t0), Some(t2));
        cache.record_estimated(dir.clone(), Some(t0), 4096, Some(t2));
        assert_eq!(cache.get(&dir, Some(t1)), Some(16384));
        assert_eq!(cache.get(&dir, Some(t2)), None);

        cache.refresh_mtime(&dir, Some(t1), Some(t2));
        assert_eq!(cache.get(&dir, Some(t2)), Some(16384));
    }
}
