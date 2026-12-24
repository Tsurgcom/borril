use crate::bwrap::{self, ProbeError};
use crate::output::{
    self, KnownSecrets, MAX_PARTIAL_LINE, StreamMasker, after_newline, clean_start,
    collapse_repeats, progress_chunk, tail,
};
use crate::process::kill_group;
use crate::seatbelt;
use borril_kernel::{OnSteerPolicy, PendingInteraction};
use borril_runtime::{NoticeSink, ProgressSink, ToolCx, ToolDetail, ToolError, ToolOutput};
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::io::{self, Read};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{OnceCell, watch};

const JOB_BUFFER_BYTES: usize = 1 << 20;
const MAX_JOBS: usize = 16;
const KEPT_FINISHED_JOBS: usize = 16;
const REMEMBERED_EVICTIONS: usize = 256;
const PROGRESS_EVERY: Duration = Duration::from_millis(250);
const DRAIN_GRACE: Duration = Duration::from_secs(2);

/// The optional OS sandbox for `bash`: the project writable and everything else read-only.
///
/// On Linux it runs commands under bubblewrap. On macOS, an experimental port, it runs them
/// under `sandbox-exec` with a Seatbelt profile ([`crate::seatbelt`]) that refuses the same
/// writes, reads of secret files and network access, but cannot give a command its own
/// process, IPC or host name space, and makes hidden files unreadable rather than empty.
#[derive(Clone, Debug)]
pub struct OsSandbox {
    pub(crate) network: bool,
    pub(crate) bwrap: PathBuf,
    pub(crate) writable: Vec<PathBuf>,
}

impl OsSandbox {
    /// Creates a sandbox without network access, using `bwrap` from `PATH`.
    pub fn new() -> Self {
        Self {
            network: false,
            bwrap: PathBuf::from("bwrap"),
            writable: Vec::new(),
        }
    }

    /// Lets commands use the network. Off by default.
    pub fn network(mut self, enabled: bool) -> Self {
        self.network = enabled;
        self
    }

    /// Sets the `bwrap` executable, by path or by name to look up on `PATH`.
    ///
    /// macOS always uses `/usr/bin/sandbox-exec` and ignores it.
    pub fn bwrap_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.bwrap = path.into();
        self
    }

    /// Mounts another host path writable, such as a build cache under the home directory.
    ///
    /// A path that isn't absolute or doesn't exist when a command starts is left out of
    /// that command's sandbox.
    pub fn writable_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.writable.push(path.into());
        self
    }

    /// Returns the configured writable paths that are absolute but don't exist, which
    /// commands can't write until they do.
    pub fn missing_writable_paths(&self) -> Vec<PathBuf> {
        self.writable
            .iter()
            .filter(|path| path.is_absolute() && !path.exists())
            .cloned()
            .collect()
    }

    fn mounted_writable(&self) -> Vec<PathBuf> {
        self.writable
            .iter()
            .filter(|path| path.is_absolute() && path.exists())
            .cloned()
            .collect()
    }

    /// Checks that the sandbox can run here, and returns the program that runs it: `bwrap`
    /// on Linux, `sandbox-exec` on macOS.
    ///
    /// `bash` runs this check before its first command; a host calls it to tell the user
    /// up front whether commands will be sandboxed.
    ///
    /// # Errors
    ///
    /// Returns why commands would run without the sandbox: the program is missing, can't
    /// start, or can't create the namespaces or apply the profile it needs.
    pub async fn check(&self) -> Result<PathBuf, String> {
        let program = self.found()?;
        let args = probe_args();
        let result = bwrap::run_probe(&program, &args, false).await;
        probe_outcome(program, result)
    }

    fn found(&self) -> Result<PathBuf, String> {
        if cfg!(target_os = "macos") {
            let program = PathBuf::from(seatbelt::SANDBOX_EXEC);
            return if program.is_file() {
                Ok(program)
            } else {
                Err(format!("{} was not found", seatbelt::SANDBOX_EXEC))
            };
        }
        if !cfg!(target_os = "linux") {
            return Err("this system has neither bubblewrap nor Seatbelt".into());
        }
        bwrap::find(&self.bwrap).ok_or_else(|| {
            format!(
                "bubblewrap was not found at '{}'; install it (apt install bubblewrap, \
                 dnf install bubblewrap or pacman -S bubblewrap)",
                self.bwrap.display()
            )
        })
    }

    pub(crate) fn check_blocking(&self) -> Result<PathBuf, String> {
        let program = self.found()?;
        let args = probe_args();
        let result = bwrap::run_probe_blocking(&program, &args);
        probe_outcome(program, result)
    }
}

fn probe_args() -> Vec<OsString> {
    if !cfg!(target_os = "macos") {
        return bwrap::PROBE_ARGS.iter().map(OsString::from).collect();
    }
    let tmp = std::env::temp_dir();
    let policy = seatbelt::Policy {
        writable: vec![tmp.clone()],
        read_only: vec![tmp.join("borril-probe-read-only")],
        hidden: vec![tmp.join("borril-probe-hidden")],
        network: true,
        local_sockets: false,
    };
    ["-p".into(), policy.profile().into(), "/usr/bin/true".into()].to_vec()
}

fn probe_outcome(
    program: PathBuf,
    result: Result<bwrap::ProbeOutput, ProbeError>,
) -> Result<PathBuf, String> {
    let name = if cfg!(target_os = "macos") {
        "sandbox-exec"
    } else {
        "bubblewrap"
    };
    match result {
        Ok(out) if out.status.success() => Ok(program),
        Ok(out) if cfg!(target_os = "macos") => Err(format!(
            "sandbox-exec could not apply the Seatbelt profile ({})",
            String::from_utf8_lossy(&out.stderr).trim()
        )),
        Ok(out) => Err(format!(
            "bubblewrap could not create a sandbox ({}); it needs unprivileged user namespaces",
            String::from_utf8_lossy(&out.stderr).trim()
        )),
        Err(ProbeError::Spawn(e)) => Err(format!("{name} could not start: {e}")),
        Err(ProbeError::TimedOut) => Err(format!("{name} did not start in time")),
    }
}

const SKIPPED_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    ".venv",
    "venv",
    "__pycache__",
];
const MASK_WALK_DEPTH: usize = 8;
const MASK_WALK_ENTRIES: usize = 50_000;
fn scrubbed(name: &OsStr, value: &OsStr) -> bool {
    name == "SSH_AUTH_SOCK"
        || borril_kernel::is_secret(Some(&name.to_string_lossy()), &value.to_string_lossy())
}

fn hides_bus(approved_by_person: bool) -> bool {
    !approved_by_person || super::sealed::HIDE_SESSION_BUS_FROM_APPROVED
}

fn runtime_dirs(env: &[(OsString, OsString)], root: &Path) -> Vec<PathBuf> {
    let configured = env
        .iter()
        .find(|(name, _)| name == "XDG_RUNTIME_DIR")
        .map(|(_, value)| PathBuf::from(value))
        .filter(|path| path.is_absolute());
    let mut out: Vec<PathBuf> = Vec::new();
    for path in std::iter::once(PathBuf::from("/run/user")).chain(configured) {
        if path.is_dir()
            && !root.starts_with(&path)
            && !out.iter().any(|hidden| path.starts_with(hidden))
        {
            out.push(path);
        }
    }
    out
}

struct EmptyFile {
    dir: PathBuf,
}

impl EmptyFile {
    fn new() -> Self {
        Self {
            dir: std::env::temp_dir().join(format!("borril-empty-{}", uuid::Uuid::new_v4())),
        }
    }

    fn path(&self) -> PathBuf {
        use std::os::unix::fs::DirBuilderExt;
        let file = self.dir.join("empty");
        let empty = |path: &Path| {
            std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file() && meta.len() == 0)
        };
        if empty(&file) {
            return file;
        }
        let made = std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&self.dir)
            .is_ok()
            && std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&file)
                .is_ok();
        if made || empty(&file) {
            file
        } else {
            PathBuf::from("/dev/null")
        }
    }
}

impl Drop for EmptyFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.dir.join("empty"));
        let _ = std::fs::remove_dir(&self.dir);
    }
}

struct Scratch {
    dir: PathBuf,
}

impl Scratch {
    fn new() -> Self {
        Self {
            dir: std::env::temp_dir().join(format!("borril-sandbox-{}", uuid::Uuid::new_v4())),
        }
    }

    fn path(&self) -> PathBuf {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = std::fs::DirBuilder::new();
        builder.mode(0o700);
        let _ = builder.create(&self.dir);
        for &(_, inside) in SANDBOX_TMP_DIRS {
            if let Ok(rest) = Path::new(inside).strip_prefix(SANDBOX_TMP_BASE) {
                let _ = builder.create(self.dir.join(rest));
            }
        }
        self.dir.clone()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn relocate_scratch(env: Vec<(OsString, OsString)>, scratch: &Path) -> Vec<(OsString, OsString)> {
    env.into_iter()
        .map(|(name, value)| {
            let moved = Path::new(&value)
                .strip_prefix(SANDBOX_TMP_BASE)
                .ok()
                .map(|rest| scratch.join(rest).into_os_string());
            (name, moved.unwrap_or(value))
        })
        .collect()
}

fn git_dirs(root: &Path) -> Vec<PathBuf> {
    let Some(dot_git) = root
        .ancestors()
        .map(|dir| dir.join(".git"))
        .find(|path| std::fs::symlink_metadata(path).is_ok())
    else {
        return Vec::new();
    };
    let mut out = vec![dot_git.clone()];
    let Ok(text) = std::fs::read_to_string(&dot_git) else {
        return out;
    };
    let Some(target) = text.lines().next().and_then(|l| l.strip_prefix("gitdir:")) else {
        return out;
    };
    let gitdir = dot_git.parent().unwrap_or(root).join(target.trim());
    if !gitdir.is_dir() {
        return out;
    }
    if let Ok(common) = std::fs::read_to_string(gitdir.join("commondir")) {
        let common = gitdir.join(common.trim());
        if common.is_dir() {
            out.push(common);
        }
    }
    out.push(gitdir);
    out
}

const SANDBOX_TMP_BASE: &str = "/tmp/borril-sandbox";
const SANDBOX_TMP_DIRS: &[(&str, &str)] = &[
    ("TMPDIR", "/tmp/borril-sandbox/tmp"),
    ("XDG_CACHE_HOME", "/tmp/borril-sandbox/cache"),
    ("XDG_CONFIG_HOME", "/tmp/borril-sandbox/config"),
    ("XDG_STATE_HOME", "/tmp/borril-sandbox/state"),
    ("XDG_RUNTIME_DIR", "/tmp/borril-sandbox/runtime"),
    ("npm_config_cache", "/tmp/borril-sandbox/npm"),
];

fn path_is_writable(path: &Path, root: &Path, writable: &[PathBuf], plan_mode: bool) -> bool {
    if plan_mode {
        return false;
    }
    std::iter::once(root)
        .chain(writable.iter().map(PathBuf::as_path))
        .any(|allowed| path.starts_with(allowed))
}

fn apply_sandbox_tmp_env(
    env: Vec<(OsString, OsString)>,
    root: &Path,
    writable: &[PathBuf],
    plan_mode: bool,
    keep_runtime_dir: bool,
) -> Vec<(OsString, OsString)> {
    let mut out = env;
    for &(var, fallback) in SANDBOX_TMP_DIRS {
        let matches = |k: &OsString| {
            k == var || (var == "npm_config_cache" && k.to_string_lossy().eq_ignore_ascii_case(var))
        };
        let keep_existing = out.iter().find(|(k, _)| matches(k)).is_some_and(|(_, v)| {
            if var == "XDG_RUNTIME_DIR" && keep_runtime_dir && !v.is_empty() {
                return true;
            }
            let p = Path::new(v);
            p.is_absolute() && path_is_writable(p, root, writable, plan_mode)
        });
        if keep_existing {
            continue;
        }
        out.retain(|(k, _)| !matches(k));
        out.push((OsString::from(var), OsString::from(fallback)));
    }
    out
}

fn child_env(
    env: Vec<(OsString, OsString)>,
    approved_by_person: bool,
) -> Vec<(OsString, OsString)> {
    env.into_iter()
        .filter(|(name, value)| approved_by_person || !scrubbed(name, value))
        .filter_map(without_other_cd_targets)
        .collect()
}

fn without_other_cd_targets((name, value): (OsString, OsString)) -> Option<(OsString, OsString)> {
    if name == "CDPATH" {
        return None;
    }
    if name != "BASHOPTS" {
        return Some((name, value));
    }
    let options: Vec<&str> = value
        .to_str()?
        .split(':')
        .filter(|option| *option != "cdable_vars")
        .collect();
    (!options.is_empty()).then(|| (name, options.join(":").into()))
}

pub(crate) struct SecretFiles {
    pub(crate) patterns: Vec<String>,
    pub(crate) rules: Arc<Vec<borril_kernel::ScopedRule>>,
    pub(crate) subject: borril_kernel::RuleSubject,
}

impl SecretFiles {
    fn masks(&self, root: &Path) -> Vec<(PathBuf, bool)> {
        let mut out = Vec::new();
        if self.patterns.is_empty() {
            return out;
        }
        for pattern in &self.patterns {
            let expanded = match (pattern.strip_prefix("~/"), super::paths::home()) {
                (Some(rest), Some(home)) => home.join(rest),
                (Some(_), None) => continue,
                _ if pattern.starts_with('/') => PathBuf::from(pattern),
                _ => continue,
            };
            let text = expanded.to_string_lossy();
            let base = text.strip_suffix("/**").unwrap_or(&text);
            if base.contains(['*', '?', '[']) {
                continue;
            }
            if let Some(found) = secret_target(Path::new(base), root) {
                out.push(found);
            }
        }
        let walker = ignore::WalkBuilder::new(root)
            .standard_filters(false)
            .hidden(false)
            .follow_links(false)
            .max_depth(Some(MASK_WALK_DEPTH))
            .filter_entry(|entry| {
                !(entry.file_type().is_some_and(|t| t.is_dir())
                    && entry
                        .file_name()
                        .to_str()
                        .is_some_and(|name| SKIPPED_DIRS.contains(&name)))
            })
            .build();
        let tracked = tracked_files(root);
        for entry in walker.take(MASK_WALK_ENTRIES).flatten() {
            if entry.depth() == 0 {
                continue;
            }
            let Some(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_symlink() {
                if let Some((target, dir)) = secret_target(entry.path(), root)
                    && [entry.path(), &target]
                        .iter()
                        .any(|path| super::is_secret(&self.rules, &self.subject, path))
                    && !out.iter().any(|(p, _)| target.starts_with(p))
                    && !tracked.iter().any(|t| t.starts_with(&target))
                {
                    out.push((target, dir));
                }
                continue;
            }
            if !(kind.is_dir() || kind.is_file()) {
                continue;
            }
            if super::is_secret(&self.rules, &self.subject, entry.path())
                && !out.iter().any(|(p, _)| entry.path().starts_with(p))
                && !tracked.iter().any(|t| t.starts_with(entry.path()))
            {
                out.push((entry.path().to_path_buf(), kind.is_dir()));
            }
        }
        out
    }
}

fn secret_target(path: &Path, root: &Path) -> Option<(PathBuf, bool)> {
    let real = std::fs::canonicalize(path).ok()?;
    let meta = real.metadata().ok()?;
    let holds_root = std::fs::canonicalize(root).is_ok_and(|root| root.starts_with(&real));
    ((meta.is_dir() || meta.is_file()) && !holds_root).then(|| (real, meta.is_dir()))
}

fn shows(reads: &[String], path: &Path) -> bool {
    reads.iter().any(|read| {
        Path::new(read) == path || std::fs::canonicalize(read).is_ok_and(|real| real == path)
    })
}

fn tracked_files(root: &Path) -> Vec<PathBuf> {
    let Ok(output) = std::process::Command::new("git")
        .args(["-c", "core.fsmonitor=false", "ls-files", "-z"])
        .current_dir(root)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    output
        .stdout
        .split(|b| *b == 0)
        .filter(|name| !name.is_empty())
        .map(|name| root.join(String::from_utf8_lossy(name).as_ref()))
        .collect()
}

impl Default for OsSandbox {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum JobState {
    Running,
    Exited(Option<i32>, Option<i32>),
    Stopped,
}

struct Output {
    text: VecDeque<u8>,
    dropped: usize,
    read_to: usize,
}

struct Job {
    id: String,
    command: String,
    pgid: i32,
    output: Mutex<Output>,
    state: watch::Sender<JobState>,
    reported: Mutex<bool>,
    waiters: AtomicUsize,
    started: Instant,
}

impl Job {
    fn state(&self) -> JobState {
        *self.state.borrow()
    }

    fn append(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        let mut out = self.output.lock().unwrap_or_else(|e| e.into_inner());
        out.text.extend(bytes);
        if out.text.len() > JOB_BUFFER_BYTES {
            let excess = out.text.len() - JOB_BUFFER_BYTES;
            out.text.drain(..excess);
            out.dropped += excess;
        }
    }

    fn take_new_output(&self) -> (String, usize) {
        let running = self.state() == JobState::Running;
        let mut out = self.output.lock().unwrap_or_else(|e| e.into_inner());
        let skipped = out.read_to.saturating_sub(out.dropped);
        let mut missed = out.dropped.saturating_sub(out.read_to);
        let mut bytes: Vec<u8> = out.text.iter().skip(skipped).copied().collect();
        if missed > 0 {
            let partial = clean_start(&bytes);
            bytes.drain(..partial);
            missed += partial;
        }
        if running && let Some(last) = bytes.iter().rposition(|b| *b == b'\n') {
            let held = bytes.len() - last - 1;
            bytes.truncate(last + 1);
            out.read_to = out.dropped + out.text.len() - held;
        } else if running {
            out.read_to = out.dropped + out.text.len() - bytes.len();
            bytes.clear();
        } else {
            out.read_to = out.dropped + out.text.len();
        }
        (String::from_utf8_lossy(&bytes).into_owned(), missed)
    }

    fn summary(&self) -> Value {
        let mut value = json!({ "id": self.id, "command": self.command });
        match self.state() {
            JobState::Running => value["status"] = json!("running"),
            JobState::Exited(code, signal) => {
                value["status"] = json!("exited");
                value["exit_code"] = json!(code);
                if let Some(signal) = signal {
                    value["signal"] = json!(signal);
                }
            }
            JobState::Stopped => value["status"] = json!("stopped"),
        }
        value
    }
}

#[derive(Clone, Copy)]
struct SandboxCall {
    plan_mode: bool,
    approved: bool,
    approved_by_person: bool,
}

pub(crate) struct Shell {
    pub(crate) secrets: SecretFiles,
    pub(crate) policy: borril_kernel::ShellPolicy,
    pub(crate) root: PathBuf,
    pub(crate) protected: Vec<PathBuf>,
    pub(crate) guarded: Vec<PathBuf>,
    pub(crate) sealed: Arc<super::sealed::Sealed>,
    pub(crate) default_timeout: Duration,
    pub(crate) max_timeout: Duration,
    pub(crate) max_output: usize,
    pub(crate) sandbox: Option<OsSandbox>,
    running: Arc<Running>,
    probed: OnceCell<Result<PathBuf, String>>,
}

pub(crate) struct Running {
    jobs: Mutex<HashMap<String, Vec<Arc<Job>>>>,
    evicted: Mutex<HashMap<String, VecDeque<String>>>,
    counter: AtomicU64,
    empty: EmptyFile,
    scratch: Scratch,
}

impl Default for Running {
    fn default() -> Self {
        Self {
            jobs: Mutex::new(HashMap::new()),
            evicted: Mutex::new(HashMap::new()),
            counter: AtomicU64::new(0),
            empty: EmptyFile::new(),
            scratch: Scratch::new(),
        }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let jobs = self.jobs.get_mut().unwrap_or_else(|e| e.into_inner());
        for job in jobs.values().flatten() {
            if job.state() == JobState::Running {
                kill_group(job.pgid);
            }
        }
    }
}

enum Ending {
    Exited(std::process::ExitStatus),
    TimedOut,
    Cancelled,
}

impl Shell {
    pub(crate) fn new(
        project: &super::paths::Project,
        default_timeout: Duration,
        max_timeout: Duration,
        max_output: usize,
        sandbox: Option<OsSandbox>,
        secrets: SecretFiles,
        running: Arc<Running>,
    ) -> Self {
        let root = project.root.clone();
        let protected = project.protected.clone();
        let guarded = project.guarded.clone();
        let probed = sandbox.as_ref().map(OsSandbox::check_blocking);
        let policy = borril_kernel::ShellPolicy {
            root: root.display().to_string(),
            read_tool: Some("read".into()),
            sandboxed: matches!(probed, Some(Ok(_))) && !secrets.patterns.is_empty(),
            guarded: guarded.iter().map(|p| p.display().to_string()).collect(),
        };
        Self {
            secrets,
            policy,
            root,
            protected,
            guarded,
            sealed: project.sealed.clone(),
            default_timeout,
            max_timeout,
            max_output,
            sandbox,
            running,
            probed: OnceCell::new_with(probed),
        }
    }

    pub(crate) fn reads(&self, command: &str) -> Vec<String> {
        self.all_reads(command).0
    }

    pub(crate) fn all_reads(&self, command: &str) -> (Vec<String>, bool) {
        let home = super::paths::home().map(|h| h.display().to_string());
        borril_kernel::shell_reads(command, &self.policy, home.as_deref())
    }

    async fn probe(&self, sandbox: &OsSandbox) -> Result<PathBuf, String> {
        self.probed.get_or_init(|| sandbox.check()).await.clone()
    }

    fn sandbox_args(
        &self,
        sandbox: &OsSandbox,
        command: &str,
        cx: &SandboxCall,
        env: &[(OsString, OsString)],
    ) -> Vec<OsString> {
        let mut args: Vec<OsString> = [
            "--ro-bind",
            "/",
            "/",
            "--dev",
            "/dev",
            "--proc",
            "/proc",
            "--tmpfs",
            "/tmp",
            "--dir",
            "/tmp/borril-sandbox",
            "--dir",
            "/tmp/borril-sandbox/tmp",
            "--dir",
            "/tmp/borril-sandbox/cache",
            "--dir",
            "/tmp/borril-sandbox/config",
            "--dir",
            "/tmp/borril-sandbox/state",
            "--dir",
            "/tmp/borril-sandbox/runtime",
            "--dir",
            "/tmp/borril-sandbox/npm",
            "--new-session",
            "--die-with-parent",
            "--unshare-pid",
            "--unshare-ipc",
            "--unshare-uts",
        ]
        .map(OsString::from)
        .to_vec();
        if !sandbox.network || cx.plan_mode {
            args.push("--unshare-net".into());
        }
        let emptied = if hides_bus(cx.approved_by_person) {
            runtime_dirs(env, &self.root)
        } else {
            Vec::new()
        };
        for dir in &emptied {
            args.extend(["--tmpfs".into(), dir.into()]);
        }
        let inside_emptied = |path: &Path| emptied.iter().any(|dir| path.starts_with(dir));
        let writable = sandbox.mounted_writable();
        if cx.plan_mode {
            args.extend(["--ro-bind".into(), (&self.root).into(), (&self.root).into()]);
        } else {
            for path in std::iter::once(&self.root).chain(&writable) {
                args.extend(["--bind".into(), path.into(), path.into()]);
            }
        }
        for path in self.protected.iter().filter(|p| p.exists()) {
            args.extend(["--ro-bind".into(), path.into(), path.into()]);
        }
        let bus = if hides_bus(cx.approved_by_person) {
            super::sealed::session_bus_paths(env)
        } else {
            Vec::new()
        };
        let hidden = self
            .sealed
            .masks()
            .into_iter()
            .chain(bus.into_iter().map(|path| {
                let dir = path.is_dir();
                (path, dir)
            }));
        for (path, dir) in hidden {
            if inside_emptied(&path) {
                continue;
            }
            if dir {
                args.extend(["--tmpfs".into(), path.into()]);
            } else {
                args.extend([
                    "--ro-bind".into(),
                    self.running.empty.path().into(),
                    path.into(),
                ]);
            }
        }
        if cx.approved_by_person {
            return args;
        }
        for path in git_dirs(&self.root) {
            args.extend(["--ro-bind".into(), (&path).into(), path.into()]);
        }
        for path in &self.guarded {
            if path.exists() {
                args.extend(["--ro-bind".into(), path.into(), path.into()]);
            } else if std::fs::symlink_metadata(path).is_err()
                && path_is_writable(path, &self.root, &writable, cx.plan_mode)
            {
                args.extend(["--tmpfs".into(), path.into()]);
            }
        }
        let shown: Vec<String> = if cx.approved {
            self.reads(command)
        } else {
            Vec::new()
        };
        for (path, dir) in self.secrets.masks(&self.root) {
            if inside_emptied(&path) || shows(&shown, &path) {
                continue;
            }
            if dir {
                args.extend(["--tmpfs".into(), path.into()]);
            } else {
                args.extend([
                    "--ro-bind".into(),
                    self.running.empty.path().into(),
                    path.into(),
                ]);
            }
        }
        args
    }

    fn seatbelt_policy(
        &self,
        sandbox: &OsSandbox,
        command: &str,
        cx: &SandboxCall,
        env: &[(OsString, OsString)],
    ) -> seatbelt::Policy {
        let writable = sandbox.mounted_writable();
        let mut policy = seatbelt::Policy {
            writable: vec![self.running.scratch.path(), PathBuf::from("/tmp")],
            read_only: self
                .protected
                .iter()
                .filter(|p| p.exists())
                .cloned()
                .collect(),
            hidden: Vec::new(),
            network: sandbox.network && !cx.plan_mode,
            local_sockets: !hides_bus(cx.approved_by_person),
        };
        if !cx.plan_mode {
            policy.writable.push(self.root.clone());
            policy.writable.extend(writable.iter().cloned());
        }
        if hides_bus(cx.approved_by_person) {
            policy.hidden.extend(runtime_dirs(env, &self.root));
            policy.hidden.extend(super::sealed::session_bus_paths(env));
        }
        policy.hidden.extend(self.sealed.paths.iter().cloned());
        if cx.approved_by_person {
            return policy;
        }
        policy.read_only.extend(git_dirs(&self.root));
        policy.read_only.extend(self.guarded.iter().cloned());
        let shown: Vec<String> = if cx.approved {
            self.reads(command)
        } else {
            Vec::new()
        };
        policy.hidden.extend(
            self.secrets
                .masks(&self.root)
                .into_iter()
                .map(|(path, _)| path)
                .filter(|path| !shows(&shown, path)),
        );
        policy
    }

    async fn command(
        &self,
        command: &str,
        cx: &ToolCx,
    ) -> Result<(tokio::process::Command, Option<String>), ToolError> {
        let mut notice = None;
        let sandbox = match &self.sandbox {
            Some(sandbox) => match self.probe(sandbox).await {
                Ok(bwrap) => Some((sandbox, bwrap)),
                Err(why) => {
                    notice = Some(format!(
                        "the OS sandbox is unavailable, so this command ran without it: {why}"
                    ));
                    None
                }
            },
            None => None,
        };
        let child_var = |name: &str| std::env::var(name).ok();
        if let Some(why) =
            self.sealed
                .command_refusal(command, &self.reads(command), &self.root, &child_var)
        {
            return Err(ToolError::model(why));
        }
        if cx.plan_mode && sandbox.is_none() && !cx.approved {
            return Err(plan_mode_ask(command, cx));
        }
        let call = SandboxCall {
            plan_mode: cx.plan_mode,
            approved: cx.approved,
            approved_by_person: cx.approved_by_person,
        };
        if cx.plan_mode && sandbox.is_none() {
            notice = Some(
                "plan mode is on and no OS sandbox kept this command read-only; a person \
                 approved running it"
                    .into(),
            );
        }
        let cmd = self.spawnable(command, &call, sandbox, std::env::vars_os().collect());
        Ok((cmd, notice))
    }

    fn spawnable(
        &self,
        command: &str,
        call: &SandboxCall,
        sandbox: Option<(&OsSandbox, PathBuf)>,
        env: Vec<(OsString, OsString)>,
    ) -> tokio::process::Command {
        let sandboxed = sandbox.is_some();
        let writable: Vec<PathBuf> = sandbox
            .as_ref()
            .map(|(s, _)| s.mounted_writable())
            .unwrap_or_default();
        let mut cmd = match sandbox {
            Some((sandbox, program)) if cfg!(target_os = "macos") => {
                let policy = self.seatbelt_policy(sandbox, command, call, &env);
                let mut cmd = tokio::process::Command::new(program);
                cmd.arg("-p")
                    .arg(policy.profile())
                    .args(["bash", "-c", command]);
                cmd
            }
            Some((sandbox, bwrap)) => {
                let mut cmd = tokio::process::Command::new(bwrap);
                let mut args = self.sandbox_args(sandbox, command, call, &env);
                args.extend(["--chdir".into(), self.root.clone().into(), "--".into()]);
                cmd.args(args).args(["bash", "-c", command]);
                cmd
            }
            None => {
                let mut cmd = tokio::process::Command::new("bash");
                cmd.args(["-c", command]);
                cmd
            }
        };
        let env_pairs: Vec<(OsString, OsString)> = child_env(env, call.approved_by_person)
            .into_iter()
            .filter(|(name, _)| {
                !(sandboxed
                    && hides_bus(call.approved_by_person)
                    && name == "DBUS_SESSION_BUS_ADDRESS")
            })
            .collect();
        let env_pairs = if sandboxed {
            apply_sandbox_tmp_env(
                env_pairs,
                &self.root,
                &writable,
                call.plan_mode,
                !hides_bus(call.approved_by_person),
            )
        } else {
            env_pairs
        };
        let env_pairs = if sandboxed && cfg!(target_os = "macos") {
            relocate_scratch(env_pairs, &self.running.scratch.path())
        } else {
            env_pairs
        };
        cmd.env_clear()
            .envs(env_pairs)
            .current_dir(&self.root)
            .stdin(Stdio::null())
            .process_group(0)
            .kill_on_drop(true);
        cmd
    }

    fn spawn_piped(
        cmd: &mut tokio::process::Command,
    ) -> Result<(tokio::process::Child, io::PipeReader), ToolError> {
        let (reader, writer) = io::pipe()
            .map_err(|e| ToolError::fatal(format!("cannot create an output pipe: {e}")))?;
        let writer_clone = writer
            .try_clone()
            .map_err(|e| ToolError::fatal(format!("cannot create an output pipe: {e}")))?;
        cmd.stdout(writer_clone).stderr(writer);
        let child = cmd
            .spawn()
            .map_err(|e| ToolError::model(format!("cannot start bash: {e}")))?;
        Ok((child, reader))
    }

    pub(crate) async fn run(
        &self,
        command: &str,
        timeout_secs: Option<u64>,
        cx: &ToolCx,
    ) -> Result<ToolOutput, ToolError> {
        let started = Instant::now();
        let timeout = timeout_secs
            .map(|secs| Duration::from_secs(secs.max(1)))
            .unwrap_or(self.default_timeout)
            .min(self.max_timeout);
        let (mut cmd, notice) = self.command(command, cx).await?;
        let (mut child, reader) = Self::spawn_piped(&mut cmd)?;
        drop(cmd);
        let pgid = child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .unwrap_or(0);
        let max = self.max_output;
        let pending = Arc::new(Mutex::new(Vec::new()));
        let shared = pending.clone();
        let known = cx.known_secret_values().to_vec();
        let collector =
            tokio::task::spawn_blocking(move || collect_output(reader, max, &known, &shared));
        let relay = tokio::spawn(relay_progress(pending, cx.progress.clone()));
        let ending = tokio::select! {
            status = child.wait() => match status {
                Ok(status) => Ending::Exited(status),
                Err(e) => return Err(ToolError::fatal(format!("waiting for bash failed: {e}"))),
            },
            () = tokio::time::sleep(timeout) => Ending::TimedOut,
            () = cx.cancel.cancelled() => Ending::Cancelled,
        };
        kill_group(pgid);
        relay.abort();
        if !matches!(ending, Ending::Exited(_)) {
            let _ = child.wait().await;
        }
        let (mut output, total) = match tokio::time::timeout(DRAIN_GRACE, collector).await {
            Ok(Ok(collected)) => collected,
            _ => (
                "[output unavailable: a process outside the command's group kept it open]"
                    .to_string(),
                0,
            ),
        };
        let mut result = match ending {
            Ending::Exited(status) => {
                let mut result = json!({ "exit_code": status.code() });
                if let Some(signal) = status.signal() {
                    result["signal"] = json!(signal);
                }
                result
            }
            Ending::TimedOut => {
                output.push_str(&format!(
                    "\n[command stopped after {} seconds; run long commands with \
                     run_in_background]",
                    timeout.as_secs()
                ));
                json!({ "exit_code": null, "timed_out": true })
            }
            Ending::Cancelled => {
                output.push_str("\n[command stopped because the call was cancelled]");
                json!({ "exit_code": null, "cancelled": true })
            }
        };
        if let Some(notice) = notice {
            output.push_str(&format!("\n[{notice}]"));
            result["sandboxed"] = json!(false);
        } else if self.sandbox.is_some() {
            result["sandboxed"] = json!(true);
        }
        let exit_code = result["exit_code"].as_i64();
        result["output"] = json!(output);
        let mut out = ToolOutput::json(result).with_detail(ToolDetail::Command {
            command: Some(command.to_string()),
            exit_code,
            duration_ms: Some(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)),
        });
        if total > self.max_output {
            out = out.with_detail(ToolDetail::Truncated {
                original_bytes: total as u64,
                artifact_id: None,
            });
        }
        Ok(out)
    }

    pub(crate) async fn start(&self, command: &str, cx: &ToolCx) -> Result<Value, ToolError> {
        let owner = cx.instance_id.canonical();
        let running = self
            .running
            .jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&owner)
            .map_or(0, |jobs| {
                jobs.iter()
                    .filter(|j| j.state() == JobState::Running)
                    .count()
            });
        if cx.plan_mode {
            return Err(ToolError::model(
                "plan mode is on, so bash runs in the foreground only; run the command without \
                 run_in_background",
            ));
        }
        if running >= MAX_JOBS {
            return Err(ToolError::model(format!(
                "{running} background commands are already running; stop one with bash_stop \
                 first"
            )));
        }
        let (mut cmd, notice) = self.command(command, cx).await?;
        let (mut child, mut reader) = Self::spawn_piped(&mut cmd)?;
        drop(cmd);
        let pgid = child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .unwrap_or(0);
        let id = format!(
            "bg_{}",
            self.running.counter.fetch_add(1, Ordering::SeqCst) + 1
        );
        let (state, _) = watch::channel(JobState::Running);
        let job = Arc::new(Job {
            id: id.clone(),
            command: command.to_string(),
            pgid,
            output: Mutex::new(Output {
                text: VecDeque::new(),
                dropped: 0,
                read_to: 0,
            }),
            state,
            reported: Mutex::new(false),
            waiters: AtomicUsize::new(0),
            started: Instant::now(),
        });
        let evicted = {
            let mut jobs = self.running.jobs.lock().unwrap_or_else(|e| e.into_inner());
            let owned = jobs.entry(owner.clone()).or_default();
            owned.push(job.clone());
            evict_finished(owned)
        };
        if !evicted.is_empty() {
            let mut gone = self
                .running
                .evicted
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let ids = gone.entry(owner).or_default();
            ids.extend(evicted);
            while ids.len() > REMEMBERED_EVICTIONS {
                ids.pop_front();
            }
        }
        let reading = job.clone();
        let mut masker = StreamMasker::new(cx.known_secret_values());
        let reader_task = tokio::task::spawn_blocking(move || {
            let mut buf = [0u8; 8192];
            loop {
                let n = match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                };
                reading.append(&masker.push(&buf[..n]));
            }
            reading.append(&masker.finish());
        });
        let waiting = job.clone();
        let notices = cx.notices.clone();
        tokio::spawn(async move {
            let status = child.wait().await;
            kill_group(waiting.pgid);
            let _ = tokio::time::timeout(DRAIN_GRACE, reader_task).await;
            let next = match status {
                Ok(status) => JobState::Exited(status.code(), status.signal()),
                Err(_) => JobState::Exited(None, None),
            };
            let finished = waiting.state.send_if_modified(|state| {
                if *state == JobState::Running {
                    *state = next;
                    true
                } else {
                    false
                }
            });
            if finished {
                announce(&waiting, &notices);
            }
        });
        let mut result = json!({
            "background_id": id,
            "status": "running",
            "note": "Read its output with bash_output and stop it with bash_stop. You are told when it finishes.",
        });
        if let Some(notice) = notice {
            result["note"] = json!(format!(
                "{} [{notice}]",
                result["note"].as_str().unwrap_or("")
            ));
            result["sandboxed"] = json!(false);
        }
        Ok(result)
    }

    fn job(&self, owner: &str, id: &str) -> Result<Arc<Job>, ToolError> {
        let found = self
            .running
            .jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(owner)
            .and_then(|jobs| jobs.iter().find(|j| j.id == id).cloned());
        if let Some(job) = found {
            return Ok(job);
        }
        let evicted = self
            .running
            .evicted
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(owner)
            .is_some_and(|ids| ids.iter().any(|gone| gone == id));
        if evicted {
            return Err(ToolError::model(format!(
                "background command '{id}' finished and was reported, and its output is no \
                 longer kept: only the last {KEPT_FINISHED_JOBS} finished commands are"
            )));
        }
        Err(ToolError::model(format!(
            "no background command '{id}'; bash returns the id when it starts one"
        )))
    }

    pub(crate) async fn output(
        &self,
        id: &str,
        wait_secs: Option<u64>,
        cx: &ToolCx,
    ) -> Result<ToolOutput, ToolError> {
        let job = self.job(&cx.instance_id.canonical(), id)?;
        if let Some(secs) = wait_secs.filter(|s| *s > 0) {
            job.waiters.fetch_add(1, Ordering::SeqCst);
            let _waiting = Waiting(&job);
            let mut rx = job.state.subscribe();
            let wait = rx.wait_for(|state| *state != JobState::Running);
            tokio::select! {
                _ = wait => {}
                () = tokio::time::sleep(Duration::from_secs(secs.min(self.max_timeout.as_secs()))) => {}
                () = cx.cancel.cancelled() => {}
            }
        }
        let (text, missed) = job.take_new_output();
        let text = KnownSecrets::new(cx.known_secret_values()).mask(collapse_repeats(&text));
        let mut result = job.summary();
        if job.state() != JobState::Running {
            *job.reported.lock().unwrap_or_else(|e| e.into_inner()) = true;
        }
        let mut output = String::new();
        if missed > 0 {
            output.push_str(&format!("[{missed} earlier bytes were dropped]\n"));
        }
        output.push_str(&tail(&text, self.max_output));
        result["output"] = json!(output);
        result["running_secs"] = json!(job.started.elapsed().as_secs());
        let unseen = missed + text.len();
        let out = ToolOutput::json(result);
        if unseen > self.max_output {
            return Ok(out.with_detail(ToolDetail::Truncated {
                original_bytes: unseen as u64,
                artifact_id: None,
            }));
        }
        Ok(out)
    }

    pub(crate) fn stop(&self, id: &str, cx: &ToolCx) -> Result<Value, ToolError> {
        let job = self.job(&cx.instance_id.canonical(), id)?;
        if job.state() == JobState::Running {
            kill_group(job.pgid);
            job.state.send_replace(JobState::Stopped);
        }
        *job.reported.lock().unwrap_or_else(|e| e.into_inner()) = true;
        Ok(job.summary())
    }

    pub(crate) fn stop_all(&self, owner: &str) {
        self.running
            .evicted
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(owner);
        let removed = self
            .running
            .jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(owner);
        for job in removed.into_iter().flatten() {
            if job.state() == JobState::Running {
                kill_group(job.pgid);
                job.state.send_replace(JobState::Stopped);
            }
        }
    }
}

struct Waiting<'a>(&'a Job);

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        self.0.waiters.fetch_sub(1, Ordering::SeqCst);
    }
}

fn plan_mode_ask(command: &str, cx: &ToolCx) -> ToolError {
    let reason = "Plan mode is on and no OS sandbox can keep this command from changing files.";
    ToolError::suspend(PendingInteraction {
        interaction_id: format!("bash_plan_{}", cx.call_id),
        kind: "tool_approval".into(),
        prompt: format!("{reason} Run it anyway?"),
        payload: json!({
            "tool_name": "bash",
            "call_id": cx.call_id,
            "args": {"command": command},
            "reason": reason,
        }),
        on_steer: OnSteerPolicy::Keep,
    })
}

fn evict_finished(jobs: &mut Vec<Arc<Job>>) -> Vec<String> {
    let finished = jobs
        .iter()
        .filter(|job| job.state() != JobState::Running)
        .count();
    let mut excess = finished.saturating_sub(KEPT_FINISHED_JOBS);
    let mut evicted = Vec::new();
    jobs.retain(|job| {
        let evictable = job.state() != JobState::Running
            && *job.reported.lock().unwrap_or_else(|e| e.into_inner())
            && job.waiters.load(Ordering::SeqCst) == 0;
        if excess == 0 || !evictable {
            return true;
        }
        excess -= 1;
        evicted.push(job.id.clone());
        false
    });
    evicted
}

fn announce(job: &Job, notices: &NoticeSink) {
    let mut reported = job.reported.lock().unwrap_or_else(|e| e.into_inner());
    if *reported || job.waiters.load(Ordering::SeqCst) > 0 {
        return;
    }
    *reported = true;
    drop(reported);
    notices.send(finish_notice(job));
}

fn finish_notice(job: &Job) -> String {
    let ending = match job.state() {
        JobState::Exited(Some(code), _) => format!("exited with code {code}"),
        JobState::Exited(None, Some(signal)) => format!("was killed by signal {signal}"),
        JobState::Exited(None, None) => "ended".to_string(),
        JobState::Stopped => "was stopped".to_string(),
        JobState::Running => "is running".to_string(),
    };
    format!(
        "Background command {id} {ending} after {secs} s. Read its output with \
         bash_output(background_id=\"{id}\").",
        id = job.id,
        secs = job.started.elapsed().as_secs(),
    )
}

async fn relay_progress(pending: Arc<Mutex<Vec<u8>>>, progress: ProgressSink) {
    let mut tick = tokio::time::interval(PROGRESS_EVERY);
    loop {
        tick.tick().await;
        let chunk = {
            let mut pending = pending.lock().unwrap_or_else(|e| e.into_inner());
            match pending.iter().rposition(|b| *b == b'\n') {
                Some(last) => {
                    let rest = pending.split_off(last + 1);
                    std::mem::replace(&mut *pending, rest)
                }
                None if pending.len() >= MAX_PARTIAL_LINE => std::mem::take(&mut *pending),
                None => Vec::new(),
            }
        };
        if !chunk.is_empty() {
            progress.send_text(progress_chunk(&chunk));
        }
    }
}

fn collect_output(
    reader: impl Read,
    max: usize,
    known: &[String],
    pending: &Mutex<Vec<u8>>,
) -> (String, usize) {
    let mut progress = StreamMasker::new(known);
    output::collect_output(reader, max, known, |bytes| {
        let masked = progress.push(bytes);
        if !masked.is_empty() {
            let mut pending = pending.lock().unwrap_or_else(|e| e.into_inner());
            pending.extend_from_slice(&masked);
            if pending.len() > 2 * 4096 {
                let excess = after_newline(&pending, pending.len() - 4096);
                pending.drain(..excess);
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::{OsSandbox, SandboxCall, SecretFiles, Shell, child_env};
    use std::ffi::OsString;
    use std::sync::Arc;
    use std::time::Duration;

    fn shell_with_secret() -> (Shell, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("borril-shell-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("project")).unwrap();
        let dir = std::fs::canonicalize(dir).unwrap();
        let root = dir.join("project");
        let key = dir.join("id_test");
        std::fs::write(&key, "key").unwrap();
        let shell = Shell::new(
            &crate::coding::paths::Project {
                root: root.clone(),
                protected: Vec::new(),
                guarded: Vec::new(),
                sealed: Arc::default(),
                guard: None,
                rev_key: [0; 32],
            },
            Duration::from_secs(5),
            Duration::from_secs(5),
            1024,
            None,
            SecretFiles {
                patterns: vec![key.display().to_string()],
                rules: Arc::new(Vec::new()),
                subject: borril_kernel::RuleSubject::Path {
                    arg: "path".into(),
                    root: root.display().to_string(),
                    write: false,
                    ask_outside_root: false,
                },
            },
            Arc::default(),
        );
        (shell, key)
    }

    #[test]
    fn a_call_a_person_approved_runs_with_the_users_secrets() {
        let (shell, key) = shell_with_secret();
        let args_for = |approved, approved_by_person| {
            shell.sandbox_args(
                &OsSandbox::new(),
                "git push",
                &SandboxCall {
                    plan_mode: false,
                    approved,
                    approved_by_person,
                },
                &[],
            )
        };
        let key = key.into_os_string();
        let by_judge = args_for(true, false);
        assert!(by_judge.contains(&key), "{by_judge:?}");
        let by_person = args_for(true, true);
        assert!(!by_person.contains(&key), "{by_person:?}");
        assert!(by_person.contains(&OsString::from("--unshare-net")));
        let root = shell.root.clone().into_os_string();
        assert!(
            by_person
                .windows(3)
                .any(|w| w[0] == "--bind" && w[1] == root)
        );
        assert!(
            by_person
                .windows(3)
                .any(|w| w[0] == "--ro-bind" && w[1] == "/")
        );
        let _ = std::fs::remove_dir_all(shell.root.parent().unwrap());
    }

    #[test]
    fn the_seatbelt_policy_matches_the_bubblewrap_one() {
        let (shell, key) = shell_with_secret();
        std::fs::create_dir_all(shell.root.join(".git")).unwrap();
        let policy_for = |plan_mode, approved, approved_by_person| {
            shell.seatbelt_policy(
                &OsSandbox::new().network(true),
                "git push",
                &SandboxCall {
                    plan_mode,
                    approved,
                    approved_by_person,
                },
                &[],
            )
        };
        let unasked = policy_for(false, false, false);
        assert!(unasked.writable.contains(&shell.root));
        assert!(unasked.writable.contains(&shell.running.scratch.path()));
        assert!(unasked.hidden.contains(&key), "{unasked:?}");
        assert!(unasked.read_only.contains(&shell.root.join(".git")));
        assert!(unasked.network && !unasked.local_sockets);
        let by_person = policy_for(false, true, true);
        assert!(!by_person.hidden.contains(&key), "{by_person:?}");
        assert!(by_person.read_only.is_empty());
        assert!(by_person.local_sockets);
        let plan = policy_for(true, false, false);
        assert!(!plan.writable.contains(&shell.root));
        assert!(!plan.network);
        let profile = unasked.profile();
        assert!(
            profile.contains("(deny file-read* file-write*"),
            "{profile}"
        );
        let _ = std::fs::remove_dir_all(shell.root.parent().unwrap());
    }

    #[test]
    fn scratch_paths_move_into_the_scratch_directory() {
        let scratch = std::path::Path::new("/private/var/folders/x/borril-sandbox-1");
        let env = super::relocate_scratch(
            vec![
                ("TMPDIR".into(), "/tmp/borril-sandbox/tmp".into()),
                ("HOME".into(), "/Users/me".into()),
            ],
            scratch,
        );
        assert_eq!(env[0].1, scratch.join("tmp").into_os_string());
        assert_eq!(env[1].1, OsString::from("/Users/me"));
    }

    #[test]
    fn a_call_no_person_approved_cannot_reach_the_users_runtime_dir_or_terminal() {
        let (shell, _) = shell_with_secret();
        let runtime = shell.root.parent().unwrap().join("runtime");
        std::fs::create_dir_all(&runtime).unwrap();
        let env = [(
            OsString::from("XDG_RUNTIME_DIR"),
            runtime.clone().into_os_string(),
        )];
        let args_for = |approved_by_person| {
            shell.sandbox_args(
                &OsSandbox::new(),
                "make test",
                &SandboxCall {
                    plan_mode: false,
                    approved: true,
                    approved_by_person,
                },
                &env,
            )
        };
        let runtime = runtime.into_os_string();
        let root = shell.root.clone().into_os_string();
        let unasked = args_for(false);
        let hidden = unasked
            .windows(2)
            .position(|w| w[0] == "--tmpfs" && w[1] == runtime);
        let bound = unasked
            .windows(3)
            .position(|w| w[0] == "--bind" && w[1] == root);
        assert!(hidden.is_some() && hidden < bound, "{unasked:?}");
        let inside = std::path::Path::new(&runtime).join("bus").into_os_string();
        assert!(!unasked.contains(&inside), "{unasked:?}");
        if std::path::Path::new("/run/user").is_dir() {
            assert!(
                unasked
                    .windows(2)
                    .any(|w| w[0] == "--tmpfs" && w[1] == "/run/user"),
                "{unasked:?}"
            );
        }
        let by_person = args_for(true);
        assert!(!by_person.contains(&runtime), "{by_person:?}");
        for args in [unasked, by_person] {
            assert!(args.contains(&OsString::from("--new-session")), "{args:?}");
        }
        let _ = std::fs::remove_dir_all(shell.root.parent().unwrap());
    }

    #[test]
    fn writable_paths_that_are_missing_or_relative_are_left_out() {
        let (shell, _) = shell_with_secret();
        let present = shell.root.parent().unwrap().join("cache");
        std::fs::create_dir_all(&present).unwrap();
        let missing = shell.root.parent().unwrap().join("no-such-cache");
        let sandbox = OsSandbox::new()
            .writable_path(&missing)
            .writable_path("relcache")
            .writable_path(&present);
        let args = shell.sandbox_args(
            &sandbox,
            "echo hi",
            &SandboxCall {
                plan_mode: false,
                approved: false,
                approved_by_person: false,
            },
            &[],
        );
        let bound = |path: &std::path::Path| {
            args.windows(2)
                .any(|w| w[0] == "--bind" && w[1].as_os_str() == path.as_os_str())
        };
        assert!(bound(present.as_path()), "{args:?}");
        assert!(!bound(missing.as_path()), "{args:?}");
        assert!(!bound(std::path::Path::new("relcache")), "{args:?}");
        assert_eq!(sandbox.missing_writable_paths(), [missing]);
        let _ = std::fs::remove_dir_all(shell.root.parent().unwrap());
    }

    #[test]
    fn a_secret_file_is_covered_by_an_empty_regular_file() {
        let (shell, key) = shell_with_secret();
        let args = shell.sandbox_args(
            &OsSandbox::new(),
            "make test",
            &SandboxCall {
                plan_mode: false,
                approved: false,
                approved_by_person: false,
            },
            &[],
        );
        let cover = args
            .windows(3)
            .find(|w| w[0] == "--ro-bind" && w[2].as_os_str() == key.as_os_str())
            .map(|w| std::path::PathBuf::from(&w[1]))
            .expect("the secret file is covered");
        let meta = std::fs::metadata(&cover).unwrap();
        assert!(meta.is_file() && meta.len() == 0, "{cover:?}");
        drop(shell);
        assert!(!cover.exists(), "{cover:?} outlived the shell");
        let _ = std::fs::remove_dir_all(key.parent().unwrap());
    }

    #[test]
    fn a_call_no_person_approved_cannot_change_git_or_create_a_guarded_folder() {
        let (mut shell, _) = shell_with_secret();
        let guarded = shell.root.join(".borril");
        shell.guarded.push(guarded.clone());
        let git = shell.root.join(".git");
        std::fs::create_dir_all(git.join("hooks")).unwrap();
        let args_for = |approved_by_person| {
            shell.sandbox_args(
                &OsSandbox::new(),
                "make test",
                &SandboxCall {
                    plan_mode: false,
                    approved: true,
                    approved_by_person,
                },
                &[],
            )
        };
        let has = |args: &[OsString], flag: &str, path: &std::path::Path| {
            args.windows(2)
                .any(|w| w[0] == flag && w[1].as_os_str() == path.as_os_str())
        };
        let unasked = args_for(false);
        assert!(has(&unasked, "--ro-bind", &git), "{unasked:?}");
        assert!(has(&unasked, "--tmpfs", &guarded), "{unasked:?}");
        let by_person = args_for(true);
        assert!(!has(&by_person, "--ro-bind", &git), "{by_person:?}");
        assert!(!has(&by_person, "--tmpfs", &guarded), "{by_person:?}");

        std::fs::remove_dir_all(&git).unwrap();
        let linked = shell
            .root
            .parent()
            .unwrap()
            .join("main.git")
            .join("worktrees")
            .join("w");
        std::fs::create_dir_all(&linked).unwrap();
        std::fs::write(linked.join("commondir"), "../..\n").unwrap();
        std::fs::write(&git, format!("gitdir: {}\n", linked.display())).unwrap();
        let unasked = args_for(false);
        for path in [git.clone(), linked.join("../.."), linked.clone()] {
            assert!(has(&unasked, "--ro-bind", &path), "{path:?} in {unasked:?}");
        }
        let _ = std::fs::remove_dir_all(shell.root.parent().unwrap());
    }

    fn vars(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        pairs
            .iter()
            .map(|(name, value)| (OsString::from(name), OsString::from(value)))
            .collect()
    }

    #[test]
    fn a_directory_change_goes_where_the_command_says() {
        let base = std::env::temp_dir().join(format!("borril-shell-{}", uuid::Uuid::new_v4()));
        let (project, elsewhere) = (base.join("project"), base.join("elsewhere"));
        std::fs::create_dir_all(project.join("a")).unwrap();
        std::fs::create_dir_all(elsewhere.join("a")).unwrap();
        let path = std::env::var("PATH").unwrap_or_default();
        let elsewhere = elsewhere.to_string_lossy();
        let env = vars(&[
            ("PATH", &path),
            ("CDPATH", &elsewhere),
            ("PLACE", &elsewhere),
            ("BASHOPTS", "cdable_vars:nullglob"),
            ("SHELLOPTS", "pipefail"),
            ("BASH_ENV", "/dev/null"),
        ]);
        for approved in [false, true] {
            let run = |command: &str| {
                let out = std::process::Command::new("bash")
                    .args(["-c", command])
                    .current_dir(&project)
                    .env_clear()
                    .envs(child_env(env.clone(), approved))
                    .output()
                    .unwrap();
                String::from_utf8_lossy(&out.stdout).trim().to_string()
            };
            let inside = std::fs::canonicalize(project.join("a")).unwrap();
            assert_eq!(run("cd a >/dev/null && pwd -P"), inside.to_string_lossy());
            assert_eq!(run("cd PLACE >/dev/null 2>&1 || echo stayed"), "stayed");
            assert_eq!(
                run("false | true || echo failed; echo $BASH_ENV"),
                "failed\n/dev/null"
            );
            let reads_bashopts = run("echo ${BASH_VERSINFO[0]}") != "3";
            let unmatched = if reads_bashopts { "" } else { "no*" };
            assert_eq!(run("echo no*"), unmatched);
        }
        let _ = std::fs::remove_dir_all(base);
    }

    #[test]
    fn variables_holding_credentials_are_left_out_unless_a_person_approved() {
        let env = vars(&[
            ("OPENAI_API_KEY", "sk-proj-abc123def456ghi789jkl"),
            ("github_token", "x"),
            ("DB_PASSWORD", "hunter2hunter2"),
            ("SSH_AUTH_SOCK", "/run/user/1000/ssh"),
            ("CI_JOB", "ghp_0123456789abcdefghijABCDEFGHIJ012345"),
            ("PATH", "/usr/bin"),
            ("MAX_TOKENS", "4096"),
            ("TOKENIZERS_PARALLELISM", "false"),
            ("GITHUB_TOKEN", ""),
            ("JDBC_URL", "jdbc:mysql://h/db?user=u&password=Jd8cPw9xQ2zL"),
            (
                "SLACK_WEBHOOK_URL",
                "https://hooks.slack.com/services/T000/B000/q8ZkT3vLw9RbN2xYp4HcJ7mA",
            ),
            ("API_URL", "https://example.com/search?q=token&page=2"),
        ]);
        let names = |env: Vec<(OsString, OsString)>| -> Vec<String> {
            env.into_iter()
                .map(|(name, _)| name.to_string_lossy().into_owned())
                .collect()
        };
        assert_eq!(
            names(child_env(env.clone(), false)),
            [
                "PATH",
                "MAX_TOKENS",
                "TOKENIZERS_PARALLELISM",
                "GITHUB_TOKEN",
                "API_URL"
            ]
        );
        assert_eq!(names(child_env(env.clone(), true)).len(), env.len());
    }

    #[tokio::test]
    async fn an_unsandboxed_command_nobody_reviewed_runs_without_credentials() {
        let (shell, _) = shell_with_secret();
        let env = vars(&[
            ("PATH", &std::env::var("PATH").unwrap_or_default()),
            ("GITHUB_TOKEN", "ghp_0123456789abcdefghijABCDEFGHIJ012345"),
            ("NODE_ENV", "development"),
        ]);
        let run = |approved, approved_by_person| {
            let mut cmd = shell.spawnable(
                "printenv",
                &SandboxCall {
                    plan_mode: false,
                    approved,
                    approved_by_person,
                },
                None,
                env.clone(),
            );
            async move { String::from_utf8(cmd.output().await.unwrap().stdout).unwrap() }
        };
        for shown in [run(false, false).await, run(true, false).await] {
            assert!(shown.contains("NODE_ENV=development"), "{shown}");
            assert!(!shown.contains("GITHUB_TOKEN"), "{shown}");
        }
        let by_person = run(true, true).await;
        assert!(by_person.contains("GITHUB_TOKEN=ghp_"), "{by_person}");
        let _ = std::fs::remove_dir_all(shell.root.parent().unwrap());
    }

    #[test]
    fn cut_output_starts_and_ends_on_whole_lines() {
        let text = "API_KEY=abcdefgh1\nB=2\nC=3\n";
        let cut = super::tail(text, 10);
        assert!(
            cut.ends_with("\nB=2\nC=3\n") || cut.ends_with("\nC=3\n"),
            "{cut}"
        );
        assert!(!cut.contains("efgh1"), "{cut}");
        let mut big = String::from("DB_PASSWORD=");
        big.push_str(&"x".repeat(40));
        big.push('\n');
        for n in 0..50 {
            big.push_str(&format!("line {n}\n"));
        }
        big.push_str("TOKEN=");
        big.push_str(&"y".repeat(40));
        let (out, total) =
            super::collect_output(big.as_bytes(), 100, &[], &std::sync::Mutex::new(Vec::new()));
        assert_eq!(total, big.len());
        assert!(!out.contains("xxxx"), "{out}");
        assert!(
            out.lines().all(|l| l.is_empty()
                || l.starts_with("line ")
                || l.starts_with('[')
                || l == "DB_PASSWORD=***"
                || l == "TOKEN=***"),
            "{out}"
        );
    }

    #[test]
    fn dropped_output_and_the_partial_line_after_it_are_counted() {
        let (state, _) = tokio::sync::watch::channel(super::JobState::Running);
        let job = super::Job {
            id: "bg_1".into(),
            command: "build".into(),
            pgid: 0,
            output: std::sync::Mutex::new(super::Output {
                text: std::collections::VecDeque::new(),
                dropped: 0,
                read_to: 0,
            }),
            state,
            reported: std::sync::Mutex::new(false),
            waiters: std::sync::atomic::AtomicUsize::new(0),
            started: std::time::Instant::now(),
        };
        let line = "a line of the build log\n";
        let printed = line.repeat(super::JOB_BUFFER_BYTES / line.len() + 100);
        job.append(printed.as_bytes());
        let (text, missed) = job.take_new_output();
        assert!(text.starts_with(line), "{}", &text[..60]);
        assert_eq!(missed + text.len(), printed.len());
        assert_eq!(job.take_new_output(), (String::new(), 0));
    }

    fn rsa_key(body_bytes: usize) -> String {
        let encoded = body_bytes.div_ceil(3) * 4;
        let body = "Q".repeat(encoded);
        let lines: Vec<&str> = body
            .as_bytes()
            .chunks(64)
            .map(|chunk| std::str::from_utf8(chunk).unwrap())
            .collect();
        format!(
            "-----BEGIN RSA PRIVATE KEY-----\n{}\n-----END RSA PRIVATE KEY-----\n",
            lines.join("\n")
        )
    }

    #[test]
    fn progress_masks_a_private_key_before_a_tail_cut_can_drop_its_begin_line() {
        let key = rsa_key(3200);
        let notes = "note line\n".repeat(20);
        let input = format!("{notes}{key}");
        assert!(input.len() > 4096);
        let raw_tail = super::progress_chunk(input.as_bytes());
        assert!(!raw_tail.contains("-----BEGIN"), "{raw_tail}");
        assert!(
            raw_tail.contains("QQQQ"),
            "the raw tail cut exposes the body"
        );
        let mut masker = super::StreamMasker::new(&[]);
        let masked = masker.push(input.as_bytes());
        let masked = String::from_utf8(masked).unwrap();
        assert!(!masked.contains("QQQQQQQQ"), "{masked}");
        assert!(
            masked.contains("-----BEGIN RSA PRIVATE KEY-----"),
            "{masked}"
        );
        let shown = super::progress_chunk(masked.as_bytes());
        assert!(!shown.contains("QQQQQQQQ"), "{shown}");
        assert!(shown.contains("***"), "{shown}");
        assert!(!raw_tail.contains("***"), "{raw_tail}");
        assert!(!shown.contains("QQQQ"), "{shown}");
    }

    #[test]
    fn progress_keeps_private_key_state_across_a_tick_boundary() {
        let key = rsa_key(120);
        let input = format!("start\n{key}after\n");
        let begin = input.find("\nQ").unwrap() + 1;
        let split = begin + 12;
        let mut masker = super::StreamMasker::new(&[]);
        let first = String::from_utf8(masker.push(&input.as_bytes()[..split])).unwrap();
        let second = String::from_utf8(masker.push(&input.as_bytes()[split..])).unwrap();
        assert!(!first.contains("QQQQ"), "{first}");
        assert!(!second.contains("QQQQ"), "{second}");
        let joined = format!("{first}{second}");
        assert!(joined.contains("***"), "{joined}");
        assert!(joined.contains("-----END RSA PRIVATE KEY-----"), "{joined}");
        assert!(joined.ends_with("after\n"), "{joined}");
    }

    #[test]
    fn progress_preserves_normal_text_across_chunks() {
        let mut masker = super::StreamMasker::new(&[]);
        let first = masker.push(b"first\nsec");
        let second = masker.push(b"ond\nthird\n");
        assert_eq!(String::from_utf8(first).unwrap(), "first\n");
        assert_eq!(String::from_utf8(second).unwrap(), "second\nthird\n");
        assert_eq!(super::progress_chunk(b"first\nsecond\n"), "first\nsecond\n");
    }

    #[test]
    fn progress_masks_a_long_partial_private_key_line() {
        let mut masker = super::StreamMasker::new(&[]);
        let first = format!(
            "-----BEGIN RSA PRIVATE KEY-----\n{}",
            "Q".repeat(super::MAX_PARTIAL_LINE + 512)
        );
        let first = String::from_utf8(masker.push(first.as_bytes())).unwrap();
        assert!(!first.contains("QQQQ"), "{first}");
        let second = format!("{}\n-----END RSA PRIVATE KEY-----\n", "Q".repeat(80));
        let second = String::from_utf8(masker.push(second.as_bytes())).unwrap();
        assert!(!second.contains("QQQQ"), "{second}");
        let joined = format!("{first}{second}");
        assert!(joined.contains("***"), "{joined}");
        assert!(joined.contains("-----END RSA PRIVATE KEY-----"), "{joined}");
    }

    #[test]
    fn collected_progress_is_masked_while_final_output_is_unchanged() {
        let input = "first\nDB_PASSWORD=hunter2\nlast\n";
        let pending = std::sync::Mutex::new(Vec::new());
        let (output, total) = super::collect_output(input.as_bytes(), 1024, &[], &pending);
        assert_eq!(output, input);
        assert_eq!(total, input.len());
        let seen = String::from_utf8(pending.into_inner().unwrap()).unwrap();
        assert_eq!(seen, "first\nDB_PASSWORD=***\nlast\n");
    }

    #[test]
    fn sandbox_provides_writable_tmp_and_xdg_dirs_unless_host_path_is_writable() {
        let (shell, _) = shell_with_secret();
        let custom_cache = shell.root.parent().unwrap().join("host-cache");
        let sandbox = OsSandbox::new().writable_path(&custom_cache);
        let args = shell.sandbox_args(
            &sandbox,
            "echo hi",
            &SandboxCall {
                plan_mode: false,
                approved: false,
                approved_by_person: false,
            },
            &[],
        );
        for &(_, dir) in super::SANDBOX_TMP_DIRS {
            assert!(
                args.windows(2)
                    .any(|w| w[0] == "--dir" && w[1] == std::ffi::OsStr::new(dir)),
                "missing --dir {dir} in {args:?}"
            );
        }

        let env = vars(&[
            ("HOME", "/home/nobody"),
            ("XDG_CACHE_HOME", custom_cache.to_str().unwrap()),
            ("XDG_CONFIG_HOME", "/home/nobody/.config"),
            ("XDG_RUNTIME_DIR", "/run/user/1000"),
            ("NPM_CONFIG_CACHE", "/home/nobody/.npm"),
        ]);
        let normal =
            super::apply_sandbox_tmp_env(env.clone(), &shell.root, &sandbox.writable, false, false);
        let lookup = |pairs: &[(OsString, OsString)], key: &str| {
            pairs
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| v.to_string_lossy().into_owned())
        };
        assert_eq!(
            lookup(&normal, "XDG_CACHE_HOME").as_deref(),
            Some(custom_cache.to_str().unwrap())
        );
        assert_eq!(
            lookup(&normal, "XDG_CONFIG_HOME").as_deref(),
            Some("/tmp/borril-sandbox/config")
        );
        assert_eq!(
            lookup(&normal, "TMPDIR").as_deref(),
            Some("/tmp/borril-sandbox/tmp")
        );
        assert_eq!(
            lookup(&normal, "XDG_STATE_HOME").as_deref(),
            Some("/tmp/borril-sandbox/state")
        );
        assert_eq!(
            lookup(&normal, "XDG_RUNTIME_DIR").as_deref(),
            Some("/tmp/borril-sandbox/runtime")
        );
        assert_eq!(
            lookup(&normal, "npm_config_cache").as_deref(),
            Some("/tmp/borril-sandbox/npm")
        );
        assert_eq!(lookup(&normal, "NPM_CONFIG_CACHE"), None);

        let writable_npm = super::apply_sandbox_tmp_env(
            vars(&[("npm_config_cache", custom_cache.to_str().unwrap())]),
            &shell.root,
            &sandbox.writable,
            false,
            false,
        );
        assert_eq!(
            lookup(&writable_npm, "npm_config_cache").as_deref(),
            Some(custom_cache.to_str().unwrap())
        );

        let approved_bus =
            super::apply_sandbox_tmp_env(env.clone(), &shell.root, &sandbox.writable, false, true);
        assert_eq!(
            lookup(&approved_bus, "XDG_RUNTIME_DIR").as_deref(),
            Some("/run/user/1000")
        );

        let plan = super::apply_sandbox_tmp_env(env, &shell.root, &sandbox.writable, true, false);
        assert_eq!(
            lookup(&plan, "XDG_CACHE_HOME").as_deref(),
            Some("/tmp/borril-sandbox/cache")
        );
        let _ = std::fs::remove_dir_all(shell.root.parent().unwrap());
    }
}
