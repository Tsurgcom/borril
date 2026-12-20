//! Lock-file and atomic-write helpers shared by Borril's plugins and agent.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// The suffix appended to a lock file's path.
pub const LOCK_SUFFIX: &str = ".lock";

/// How an atomic write sets the permissions of the file it replaces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AtomicPermissions {
    /// Keep the permissions of an existing target; new files get the process default.
    Preserve,
    /// Give the file owner read and write permission only (0600).
    Private,
}

/// Creates `path` and its parents with owner-only permissions (0700).
///
/// Parent directories that already exist keep their permissions.
///
/// # Errors
///
/// Returns the error from creating any directory.
pub fn create_private_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

/// Returns the lock file path for `path`: `path` with [`LOCK_SUFFIX`] appended.
pub fn lock_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(LOCK_SUFFIX);
    PathBuf::from(name)
}

/// Opens or creates the lock file at `path` with owner-only permissions (0600).
///
/// Returns the open file and whether this call created it. The file is opened without
/// truncation and is not locked; use [`File::lock_shared`] or [`File::lock`] on it.
///
/// # Errors
///
/// Returns the error from opening or creating the lock file.
pub fn open_lock(path: &Path) -> io::Result<(File, bool)> {
    use std::os::unix::fs::OpenOptionsExt;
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

fn temp_file_name(path: &Path, attempt: u32) -> String {
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    format!(".{file_name}.tmp.{}.{attempt}", std::process::id())
}

/// Replaces `path` with `bytes` atomically by writing a temporary file in the same directory,
/// syncing it, and renaming it over `path`.
///
/// The temporary file is created exclusively with a mode of 0600 when `permissions` is
/// [`AtomicPermissions::Private`] or `path` already exists, and keeps it until the target's
/// permissions are copied over. A new file under [`AtomicPermissions::Preserve`] gets the
/// process default. The temporary file is removed when the write fails.
///
/// # Errors
///
/// Returns the error from creating, writing, syncing or renaming the temporary file.
pub fn write_atomic(path: &Path, bytes: &[u8], permissions: AtomicPermissions) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = path
        .parent()
        .filter(|dir| !dir.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let existing = std::fs::metadata(path).ok();
    for attempt in 0..1000 {
        let temp = dir.join(temp_file_name(path, attempt));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        if permissions == AtomicPermissions::Private || existing.is_some() {
            options.mode(0o600);
        }
        let mut file = match options.open(&temp) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        let result = (|| {
            file.write_all(bytes)?;
            file.sync_all()?;
            if permissions == AtomicPermissions::Preserve
                && let Some(meta) = &existing
            {
                std::fs::set_permissions(&temp, meta.permissions())?;
            }
            drop(file);
            std::fs::rename(&temp, path)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        return result;
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!(
            "could not create a temporary file next to {}",
            path.display()
        ),
    ))
}

/// Replaces `path` inside a capability-confined `cap_std::fs::Dir` atomically by writing a
/// temporary file in the target's directory, syncing it, and renaming it over the target.
///
/// Exists alongside [`write_atomic`] because sandbox workspaces operate through a
/// `cap_std::fs::Dir` handle rather than host paths so symlinks cannot escape the workspace.
/// When `path` is a symbolic link inside `dir`, it resolves the link inside `dir` first and
/// replaces the target rather than unlinking the link; escaping or dangling links fail. A
/// read-only target fails with `PermissionDenied` rather than replacing it by rename.
pub(crate) fn write_atomic_in_dir(
    dir: &cap_std::fs::Dir,
    path: &Path,
    bytes: &[u8],
) -> io::Result<()> {
    let target = match dir.symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => dir.canonicalize(path)?,
        Ok(_) => path.to_path_buf(),
        Err(e) if e.kind() == io::ErrorKind::NotFound => path.to_path_buf(),
        Err(e) => return Err(e),
    };
    let existing = dir.metadata(&target).ok();
    if let Some(meta) = &existing
        && meta.permissions().readonly()
    {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} is read-only", path.display()),
        ));
    }
    let parent = target
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty());
    for attempt in 0..1000 {
        let temp_name = temp_file_name(&target, attempt);
        let temp = match parent {
            Some(parent) => parent.join(temp_name),
            None => PathBuf::from(temp_name),
        };
        let mut options = cap_std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        let mut file = match dir.open_with(&temp, &options) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        let result = (|| {
            file.write_all(bytes)?;
            file.sync_all()?;
            if let Some(meta) = &existing {
                dir.set_permissions(&temp, meta.permissions())?;
            }
            drop(file);
            dir.rename(&temp, dir, &target)
        })();
        if result.is_err() {
            let _ = dir.remove_file(&temp);
        }
        return result;
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        format!(
            "could not create a temporary file next to {}",
            path.display()
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[test]
    fn replacing_an_owner_only_file_never_exposes_a_readable_temporary_file() {
        let dir = std::env::temp_dir().join(format!("borril-atomic-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("secret.env");
        std::fs::write(&target, "old").unwrap();
        std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o600)).unwrap();
        let done = Arc::new(AtomicBool::new(false));
        let watcher = {
            let dir = dir.clone();
            let done = done.clone();
            std::thread::spawn(move || {
                let mut modes = Vec::new();
                while !done.load(Ordering::Relaxed) {
                    for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                        if entry.file_name().to_string_lossy().contains(".tmp.")
                            && let Ok(meta) = entry.metadata()
                        {
                            modes.push(meta.permissions().mode() & 0o777);
                        }
                    }
                }
                modes
            })
        };
        let bytes = vec![b'x'; 32 << 20];
        for _ in 0..4 {
            write_atomic(&target, &bytes, AtomicPermissions::Preserve).unwrap();
        }
        done.store(true, Ordering::Relaxed);
        let modes = watcher.join().unwrap();
        assert!(modes.iter().all(|mode| *mode == 0o600), "{modes:?}");
        let mode = std::fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_atomic_in_dir_follows_internal_symlinks_and_refuses_readonly_and_escapes() {
        let base = std::env::temp_dir().join(format!("borril-dir-atomic-{}", uuid::Uuid::new_v4()));
        let ws = base.join("ws");
        let outside = base.join("outside");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(ws.join("real.txt"), "before").unwrap();
        std::os::unix::fs::symlink("real.txt", ws.join("link.txt")).unwrap();
        std::fs::write(outside.join("secret.txt"), "untouched").unwrap();
        std::os::unix::fs::symlink(outside.join("secret.txt"), ws.join("escape.txt")).unwrap();
        std::fs::write(ws.join("ro.txt"), "locked").unwrap();
        std::fs::set_permissions(ws.join("ro.txt"), std::fs::Permissions::from_mode(0o444))
            .unwrap();

        let dir = cap_std::fs::Dir::open_ambient_dir(&ws, cap_std::ambient_authority()).unwrap();

        write_atomic_in_dir(&dir, Path::new("link.txt"), b"after").unwrap();
        assert!(
            std::fs::symlink_metadata(ws.join("link.txt"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            std::fs::read_to_string(ws.join("real.txt")).unwrap(),
            "after"
        );

        let escape_err = write_atomic_in_dir(&dir, Path::new("escape.txt"), b"bad").unwrap_err();
        assert_ne!(escape_err.kind(), io::ErrorKind::NotFound);
        assert_eq!(
            std::fs::read_to_string(outside.join("secret.txt")).unwrap(),
            "untouched"
        );

        let ro_err = write_atomic_in_dir(&dir, Path::new("ro.txt"), b"hacked").unwrap_err();
        assert_eq!(ro_err.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(
            std::fs::read_to_string(ws.join("ro.txt")).unwrap(),
            "locked"
        );

        let _ = std::fs::set_permissions(ws.join("ro.txt"), std::fs::Permissions::from_mode(0o644));
        let _ = std::fs::remove_dir_all(&base);
    }
}
