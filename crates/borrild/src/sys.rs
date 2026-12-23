use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use tokio::net::{UnixListener, UnixStream};

static UMASK_LOCK: Mutex<()> = Mutex::new(());

unsafe extern "C" {
    fn geteuid() -> u32;
    fn getppid() -> u32;
    fn umask(mask: u32) -> u32;
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    #[cfg(not(target_os = "linux"))]
    fn getpid() -> i32;
    fn kill(pid: i32, sig: i32) -> i32;
    fn setsid() -> i32;
    fn dup2(from: i32, to: i32) -> i32;
    #[cfg(target_os = "linux")]
    fn prctl(option: i32, arg2: u64, arg3: u64, arg4: u64, arg5: u64) -> i32;
    #[cfg(target_os = "linux")]
    fn setrlimit(resource: i32, limit: *const ResourceLimit) -> i32;
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    fn malloc_trim(pad: usize) -> i32;
}

#[cfg(target_os = "linux")]
#[repr(C)]
struct ResourceLimit {
    current: u64,
    maximum: u64,
}

/// Lets this process allocate at most `bytes` more data memory than it holds now.
///
/// Sets `RLIMIT_DATA`, soft and hard, to the process's current data size from
/// `/proc/self/status` plus `bytes`, so a later allocation past it fails. Other systems have
/// no such limit and this does nothing there.
///
/// # Errors
///
/// Returns an error when the current size can't be read or the limit can't be set.
#[cfg(target_os = "linux")]
pub fn limit_data_memory(bytes: u64) -> io::Result<()> {
    const RLIMIT_DATA: i32 = 2;
    let status = std::fs::read_to_string("/proc/self/status")?;
    let current_kib = status
        .lines()
        .find_map(|line| line.strip_prefix("VmData:"))
        .and_then(|rest| {
            rest.trim()
                .trim_end_matches("kB")
                .trim()
                .parse::<u64>()
                .ok()
        })
        .ok_or_else(|| io::Error::other("no VmData line in /proc/self/status"))?;
    let total = current_kib.saturating_mul(1024).saturating_add(bytes);
    let limit = ResourceLimit {
        current: total,
        maximum: total,
    };
    if unsafe { setrlimit(RLIMIT_DATA, &limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Lets this process allocate at most `bytes` more data memory than it holds now.
///
/// Other systems than Linux have no such limit and this does nothing there.
///
/// # Errors
///
/// Never fails on this system.
#[cfg(not(target_os = "linux"))]
pub fn limit_data_memory(_bytes: u64) -> io::Result<()> {
    Ok(())
}

/// Gives memory the process has freed back to the operating system.
///
/// glibc keeps freed memory for later allocations. Other allocators manage this themselves,
/// and this does nothing there.
pub fn release_free_memory() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        malloc_trim(0);
    }
}

pub fn current_euid() -> u32 {
    unsafe { geteuid() }
}

pub fn current_ppid() -> u32 {
    unsafe { getppid() }
}

/// A signal one of this user's `borril` processes sends another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProcessSignal {
    /// Stop now, after putting running turns where the next start picks them up.
    Stop,
    /// Stop if nothing is running and no terminal is attached.
    StopIfIdle,
    /// Stop as on an interrupt from the keyboard.
    Interrupt,
    /// Stop as on a quit from the keyboard.
    Quit,
    /// Stop because the terminal is gone.
    HangUp,
}

/// Sends `signal` to the process `pid`.
///
/// # Errors
///
/// Returns an error when `pid` is not a single other process, no longer runs, or belongs to
/// another user.
pub fn signal_process(pid: i32, signal: ProcessSignal) -> io::Result<()> {
    const SIGHUP: i32 = 1;
    const SIGINT: i32 = 2;
    const SIGQUIT: i32 = 3;
    const SIGTERM: i32 = 15;
    const SIGUSR1: i32 = if cfg!(target_os = "linux") { 10 } else { 30 };
    if pid <= 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{pid} does not name one process"),
        ));
    }
    let number = match signal {
        ProcessSignal::Stop => SIGTERM,
        ProcessSignal::StopIfIdle => SIGUSR1,
        ProcessSignal::Interrupt => SIGINT,
        ProcessSignal::Quit => SIGQUIT,
        ProcessSignal::HangUp => SIGHUP,
    };
    if unsafe { kill(pid, number) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Leaves the terminal: starts a session of its own and points the standard streams at
/// `/dev/null`, so closing the terminal no longer ends this process.
///
/// # Errors
///
/// Returns an error when this process leads a process group, as one a shell started does, or
/// `/dev/null` can't be opened.
pub fn leave_terminal() -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let null = OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/null")?;
    if unsafe { setsid() } < 0 {
        return Err(io::Error::last_os_error());
    }
    for stream in 0..3 {
        if unsafe { dup2(null.as_raw_fd(), stream) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Lets children this process starts from now on inherit `fd`.
///
/// # Errors
///
/// Returns an error when the descriptor's flags can't be changed.
pub fn pass_to_children(fd: std::os::fd::BorrowedFd<'_>) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    const F_SETFD: i32 = 2;
    if unsafe { fcntl(fd.as_raw_fd(), F_SETFD, 0) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Takes ownership of a file descriptor the parent process passed down, such as a pipe.
///
/// The descriptor is marked close-on-exec so it does not leak into further children.
///
/// # Errors
///
/// Returns an error if `fd` is a standard stream or is not open.
pub fn adopt_inherited_fd(fd: i32) -> io::Result<std::os::fd::OwnedFd> {
    use std::os::fd::FromRawFd;
    const F_GETFD: i32 = 1;
    const F_SETFD: i32 = 2;
    const FD_CLOEXEC: i32 = 1;
    if fd < 3 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "standard streams cannot be adopted",
        ));
    }
    let flags = unsafe { fcntl(fd, F_GETFD) };
    if flags < 0 {
        return Err(io::Error::last_os_error());
    }
    if unsafe { fcntl(fd, F_SETFD, flags | FD_CLOEXEC) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
}

#[cfg(target_os = "linux")]
pub fn install_parent_death_signal(expected_parent_pid: Option<u32>) -> io::Result<bool> {
    const PR_SET_PDEATHSIG: i32 = 1;
    const SIGTERM: u64 = 15;
    let rc = unsafe { prctl(PR_SET_PDEATHSIG, SIGTERM, 0, 0, 0) };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    if let Some(expected) = expected_parent_pid
        && current_ppid() != expected
    {
        return Ok(false);
    }
    Ok(true)
}

#[cfg(not(target_os = "linux"))]
pub fn install_parent_death_signal(expected_parent_pid: Option<u32>) -> io::Result<bool> {
    const SIGTERM: i32 = 15;
    const POLL: std::time::Duration = std::time::Duration::from_millis(250);
    let parent = current_ppid();
    if let Some(expected) = expected_parent_pid
        && parent != expected
    {
        return Ok(false);
    }
    if parent <= 1 {
        return Ok(true);
    }
    std::thread::Builder::new()
        .name("borril-parent-watch".into())
        .spawn(move || {
            while current_ppid() == parent {
                std::thread::sleep(POLL);
            }
            unsafe {
                kill(getpid(), SIGTERM);
            }
        })?;
    Ok(true)
}

pub fn default_socket_path() -> io::Result<PathBuf> {
    if let Ok(sock) = std::env::var("BORRIL_SOCKET")
        && !sock.trim().is_empty()
    {
        return Ok(PathBuf::from(sock));
    }
    if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR")
        && !xdg.trim().is_empty()
    {
        return Ok(PathBuf::from(xdg).join("borril.sock"));
    }
    let euid = current_euid();
    let run_user = PathBuf::from(format!("/run/user/{euid}"));
    if let Ok(meta) = std::fs::metadata(&run_user)
        && meta.is_dir()
        && meta.uid() == euid
    {
        return Ok(run_user.join("borril.sock"));
    }
    if cfg!(target_os = "macos") {
        return Ok(PathBuf::from("/tmp")
            .join(format!("borril-{euid}"))
            .join("borril.sock"));
    }
    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "XDG_RUNTIME_DIR is not set and BORRIL_SOCKET is unset; pass --socket PATH, set XDG_RUNTIME_DIR, or run with --stdio",
    ))
}

pub fn ensure_private_parent_dir(socket_path: &Path) -> io::Result<()> {
    let Some(parent) = socket_path.parent() else {
        return Ok(());
    };
    if parent.as_os_str().is_empty() {
        return Ok(());
    }

    let euid = current_euid();
    if !parent.exists() {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;
    }

    let meta = std::fs::metadata(parent)?;
    if !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("socket parent '{}' is not a directory", parent.display()),
        ));
    }
    let mode = meta.mode();
    let is_sticky_root = meta.uid() == 0 && (mode & 0o1000) != 0;
    if meta.uid() != euid && !is_sticky_root {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "refusing to bind socket in directory '{}' owned by uid {} (expected {})",
                parent.display(),
                meta.uid(),
                euid
            ),
        ));
    }
    Ok(())
}

pub fn bind_private_unix_listener(socket_path: &Path) -> io::Result<UnixListener> {
    let listener = {
        let _guard = UMASK_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = unsafe { umask(0o077) };
        let res = UnixListener::bind(socket_path);
        unsafe {
            umask(prev);
        }
        res?
    };

    if let Err(err) = std::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(0o600))
    {
        drop(listener);
        let _ = std::fs::remove_file(socket_path);
        return Err(err);
    }

    Ok(listener)
}

pub fn verify_peer_uid(stream: &UnixStream, allowed_uids: &[u32]) -> io::Result<u32> {
    let cred = stream.peer_cred()?;
    let peer_uid = cred.uid();
    if peer_uid != current_euid() && !allowed_uids.contains(&peer_uid) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("peer uid {peer_uid} is not authorized to connect to this borrild instance"),
        ));
    }
    Ok(peer_uid)
}

#[derive(Debug)]
pub struct ExclusiveFileLock {
    _file: File,
    lock_path: PathBuf,
    remove_on_drop: bool,
}

impl ExclusiveFileLock {
    pub fn acquire(lock_path: PathBuf, remove_on_drop: bool) -> io::Result<Self> {
        if let Some(parent) = lock_path.parent()
            && !parent.as_os_str().is_empty()
            && !parent.exists()
        {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)?;
        }

        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&lock_path)?;

        match file.try_lock() {
            Ok(()) => Ok(Self {
                _file: file,
                lock_path,
                remove_on_drop,
            }),
            Err(std::fs::TryLockError::WouldBlock) => Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!(
                    "resource lock '{}' is already held by another borrild process",
                    lock_path.display()
                ),
            )),
            Err(std::fs::TryLockError::Error(e)) => Err(e),
        }
    }

    pub fn path(&self) -> &Path {
        &self.lock_path
    }
}

impl Drop for ExclusiveFileLock {
    fn drop(&mut self) {
        if self.remove_on_drop {
            let _ = std::fs::remove_file(&self.lock_path);
        }
    }
}

pub fn lock_path_for(target: &Path) -> PathBuf {
    let mut os = target.as_os_str().to_os_string();
    os.push(".lock");
    PathBuf::from(os)
}

pub fn acquire_db_lock(db_path: &Path) -> io::Result<ExclusiveFileLock> {
    ExclusiveFileLock::acquire(lock_path_for(db_path), false)
}

pub fn acquire_socket_lock(socket_path: &Path) -> io::Result<ExclusiveFileLock> {
    ExclusiveFileLock::acquire(lock_path_for(socket_path), false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use uuid::Uuid;

    #[test]
    fn db_lock_rejects_second_holder_until_dropped() {
        let dir =
            std::env::temp_dir().join(format!("borrild_lock_test_{}", Uuid::new_v4().simple()));
        let db_path = dir.join("state.db");
        let lock1 = acquire_db_lock(&db_path).expect("first lock should succeed");
        let err = acquire_db_lock(&db_path).expect_err("second lock must fail");
        assert_eq!(err.kind(), io::ErrorKind::AddrInUse);

        drop(lock1);
        let lock2 = acquire_db_lock(&db_path).expect("lock should succeed after first drops");
        drop(lock2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ensure_private_parent_dir_creates_0700() {
        let base =
            std::env::temp_dir().join(format!("borrild_dir_test_{}", Uuid::new_v4().simple()));
        let sock = base.join("nested").join("borril.sock");
        ensure_private_parent_dir(&sock).expect("should create private parent");
        let meta = std::fs::metadata(sock.parent().unwrap()).unwrap();
        assert_eq!(meta.mode() & 0o777, 0o700);
        assert_eq!(meta.uid(), current_euid());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn bind_private_unix_listener_sets_0600() {
        let base =
            std::env::temp_dir().join(format!("borrild_bind_test_{}", Uuid::new_v4().simple()));
        let sock = base.join("borril.sock");
        ensure_private_parent_dir(&sock).unwrap();
        let listener = bind_private_unix_listener(&sock).unwrap();
        let meta = std::fs::metadata(&sock).unwrap();
        assert_eq!(meta.mode() & 0o777, 0o600);
        drop(listener);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn allowed_uids_add_to_the_daemons_own_uid() {
        let (ours, _peer) = UnixStream::pair().unwrap();
        let own = current_euid();
        let other = own.wrapping_add(1);
        assert_eq!(verify_peer_uid(&ours, &[]).unwrap(), own);
        assert_eq!(verify_peer_uid(&ours, &[other]).unwrap(), own);
    }
}
