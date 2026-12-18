//! Bubblewrap discovery and probing shared by the sandbox and coding plugins.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::{Duration, Instant};

/// How long a bubblewrap probe may take.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// The arguments used to check that bubblewrap can create a sandbox.
pub const PROBE_ARGS: [&str; 7] = [
    "--ro-bind",
    "/",
    "/",
    "--dev",
    "/dev",
    "--unshare-pid",
    "true",
];

/// Why bubblewrap could not be started or did not finish a probe.
#[derive(Debug)]
pub enum ProbeError {
    /// The process could not be started.
    Spawn(io::Error),
    /// The process did not finish within [`PROBE_TIMEOUT`].
    TimedOut,
}

/// The captured result of a bubblewrap probe.
#[derive(Debug)]
pub struct ProbeOutput {
    /// The exit status of bubblewrap.
    pub status: ExitStatus,
    /// The bytes written to standard output.
    pub stdout: Vec<u8>,
    /// The bytes written to standard error.
    pub stderr: Vec<u8>,
}

/// Finds bubblewrap, either at the configured path or on `PATH` by name.
pub fn find(configured: &Path) -> Option<PathBuf> {
    if configured.components().count() > 1 || configured.is_absolute() {
        return configured.is_file().then(|| configured.to_path_buf());
    }
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join(configured))
            .find(|candidate| candidate.is_file())
    })
}

/// Runs `bwrap` with `args` asynchronously under [`PROBE_TIMEOUT`].
///
/// # Errors
///
/// Returns [`ProbeError::Spawn`] when the process cannot start and [`ProbeError::TimedOut`]
/// when it does not finish in time.
pub async fn run_probe(
    bwrap: &Path,
    args: &[OsString],
    env_clear: bool,
) -> Result<ProbeOutput, ProbeError> {
    let mut cmd = tokio::process::Command::new(bwrap);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if env_clear {
        cmd.env_clear();
    }
    match tokio::time::timeout(PROBE_TIMEOUT, cmd.output()).await {
        Ok(Ok(output)) => Ok(ProbeOutput {
            status: output.status,
            stdout: output.stdout,
            stderr: output.stderr,
        }),
        Ok(Err(e)) => Err(ProbeError::Spawn(e)),
        Err(_) => Err(ProbeError::TimedOut),
    }
}

/// Runs `bwrap` with `args` synchronously under [`PROBE_TIMEOUT`].
///
/// # Errors
///
/// Returns [`ProbeError::Spawn`] when the process cannot start and [`ProbeError::TimedOut`]
/// when it does not finish in time.
pub fn run_probe_blocking(bwrap: &Path, args: &[OsString]) -> Result<ProbeOutput, ProbeError> {
    use std::io::Read;
    let mut child = std::process::Command::new(bwrap)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(ProbeError::Spawn)?;
    let deadline = Instant::now() + PROBE_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let mut stderr = Vec::new();
                if let Some(mut pipe) = child.stderr.take() {
                    let _ = pipe.read_to_end(&mut stderr);
                }
                return Ok(ProbeOutput {
                    status,
                    stdout: Vec::new(),
                    stderr,
                });
            }
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(ProbeError::TimedOut);
            }
            Err(e) => return Err(ProbeError::Spawn(e)),
        }
    }
}

/// Returns whether `bwrap` supports `--size`, used to size the sandbox's tmpfs mounts.
pub async fn supports_size(bwrap: &Path) -> bool {
    let help = tokio::process::Command::new(bwrap)
        .arg("--help")
        .env_clear()
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(PROBE_TIMEOUT, help).await {
        Ok(Ok(output)) => String::from_utf8_lossy(&output.stdout).contains("--size"),
        _ => false,
    }
}
