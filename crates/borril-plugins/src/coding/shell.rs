use borril_kernel::{OnSteerPolicy, PendingInteraction};
use borril_runtime::{NoticeSink, ProgressSink, ToolCx, ToolDetail, ToolError, ToolOutput};
use rustix::process::{Pid, Signal, kill_process_group};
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

const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const JOB_BUFFER_BYTES: usize = 1 << 20;
const MAX_JOBS: usize = 16;
const PROGRESS_EVERY: Duration = Duration::from_millis(250);
const DRAIN_GRACE: Duration = Duration::from_secs(2);

/// The optional OS sandbox for `bash`: bubblewrap with the project writable and everything
/// else read-only.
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
    pub fn bwrap_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.bwrap = path.into();
        self
    }

    /// Mounts another host path writable, such as a build cache under the home directory.
    pub fn writable_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.writable.push(path.into());
        self
    }

    /// Checks that bubblewrap is installed and can create a sandbox here, and returns the
    /// `bwrap` it found.
    ///
    /// `bash` runs this check before its first command; a host calls it to tell the user
    /// up front whether commands will be sandboxed.
    ///
    /// # Errors
    ///
    /// Returns why commands would run without the sandbox: `bwrap` is missing, can't start,
    /// or can't create the namespaces it needs.
    pub async fn check(&self) -> Result<PathBuf, String> {
        let bwrap = self.found()?;
        let probe = tokio::process::Command::new(&bwrap)
            .args(PROBE_ARGS)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .output();
        match tokio::time::timeout(PROBE_TIMEOUT, probe).await {
            Ok(Ok(out)) if out.status.success() => Ok(bwrap),
            Ok(Ok(out)) => Err(format!(
                "bubblewrap could not create a sandbox ({}); it needs unprivileged user \
                 namespaces",
                String::from_utf8_lossy(&out.stderr).trim()
            )),
            Ok(Err(e)) => Err(format!("bubblewrap could not start: {e}")),
            Err(_) => Err("bubblewrap did not start in time".into()),
        }
    }

    fn found(&self) -> Result<PathBuf, String> {
        find_on_path(&self.bwrap).ok_or_else(|| {
            format!(
                "bubblewrap was not found at '{}'; install it (apt install bubblewrap, \
                 dnf install bubblewrap or pacman -S bubblewrap)",
                self.bwrap.display()
            )
        })
    }

    pub(crate) fn check_blocking(&self) -> Result<PathBuf, String> {
        let bwrap = self.found()?;
        let mut child = std::process::Command::new(&bwrap)
            .args(PROBE_ARGS)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("bubblewrap could not start: {e}"))?;
        let deadline = Instant::now() + PROBE_TIMEOUT;
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => return Ok(bwrap),
                Ok(Some(_)) => {
                    let mut stderr = String::new();
                    if let Some(mut pipe) = child.stderr.take() {
                        let _ = pipe.read_to_string(&mut stderr);
                    }
                    return Err(format!(
                        "bubblewrap could not create a sandbox ({}); it needs unprivileged user \
                         namespaces",
                        stderr.trim()
                    ));
                }
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Ok(None) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("bubblewrap did not start in time".into());
                }
                Err(e) => return Err(format!("bubblewrap could not start: {e}")),
            }
        }
    }
}

const PROBE_ARGS: [&str; 7] = [
    "--ro-bind",
    "/",
    "/",
    "--dev",
    "/dev",
    "--unshare-pid",
    "true",
];

const SKIPPED_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    ".venv",
    "venv",
    "__pycache__",
];
const MAX_PARTIAL_LINE: usize = 4096;
const MASK_WALK_DEPTH: usize = 8;
const MASK_WALK_ENTRIES: usize = 50_000;
fn scrubbed(name: &OsStr, value: &OsStr) -> bool {
    name == "SSH_AUTH_SOCK"
        || borril_kernel::is_secret(Some(&name.to_string_lossy()), &value.to_string_lossy())
}

fn child_env(
    env: Vec<(OsString, OsString)>,
    approved_by_person: bool,
) -> Vec<(OsString, OsString)> {
    if approved_by_person {
        return env;
    }
    env.into_iter()
        .filter(|(name, value)| !scrubbed(name, value))
        .collect()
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
            let path = PathBuf::from(base);
            if let Ok(meta) = std::fs::symlink_metadata(&path)
                && (meta.is_dir() || meta.is_file())
            {
                out.push((path, meta.is_dir()));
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

    fn take_new_output(&self) -> (String, usize) {
        let running = self.state() == JobState::Running;
        let mut out = self.output.lock().unwrap_or_else(|e| e.into_inner());
        let skipped = out.read_to.saturating_sub(out.dropped);
        let missed = out.dropped.saturating_sub(out.read_to);
        let mut bytes: Vec<u8> = out.text.iter().skip(skipped).copied().collect();
        if missed > 0 {
            bytes.drain(..after_newline(&bytes, 0));
        }
        if running && let Some(last) = bytes.iter().rposition(|b| *b == b'\n') {
            let held = bytes.len() - last - 1;
            bytes.truncate(last + 1);
            out.read_to = out.dropped + out.text.len() - held;
        } else if running && bytes.len() < MAX_PARTIAL_LINE {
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
    pub(crate) default_timeout: Duration,
    pub(crate) max_timeout: Duration,
    pub(crate) max_output: usize,
    pub(crate) sandbox: Option<OsSandbox>,
    jobs: Mutex<HashMap<String, Vec<Arc<Job>>>>,
    counter: AtomicU64,
    probed: OnceCell<Result<PathBuf, String>>,
}

impl Drop for Shell {
    fn drop(&mut self) {
        let jobs = self.jobs.get_mut().unwrap_or_else(|e| e.into_inner());
        for job in jobs.values().flatten() {
            if job.state() == JobState::Running {
                kill_group(job.pgid);
            }
        }
    }
}

fn kill_group(pgid: i32) {
    if let Some(pid) = Pid::from_raw(pgid) {
        let _ = kill_process_group(pid, Signal::KILL);
    }
}

fn find_on_path(configured: &Path) -> Option<PathBuf> {
    if configured.components().count() > 1 || configured.is_absolute() {
        return configured.is_file().then(|| configured.to_path_buf());
    }
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join(configured))
            .find(|candidate| candidate.is_file())
    })
}

enum Ending {
    Exited(std::process::ExitStatus),
    TimedOut,
    Cancelled,
}

impl Shell {
    pub(crate) fn new(
        root: PathBuf,
        protected: Vec<PathBuf>,
        default_timeout: Duration,
        max_timeout: Duration,
        max_output: usize,
        sandbox: Option<OsSandbox>,
        secrets: SecretFiles,
    ) -> Self {
        let probed = sandbox.as_ref().map(OsSandbox::check_blocking);
        let policy = borril_kernel::ShellPolicy {
            root: root.display().to_string(),
            read_tool: Some("read".into()),
            sandboxed: matches!(probed, Some(Ok(_))) && !secrets.patterns.is_empty(),
        };
        Self {
            secrets,
            policy,
            root,
            protected,
            default_timeout,
            max_timeout,
            max_output,
            sandbox,
            jobs: Mutex::new(HashMap::new()),
            counter: AtomicU64::new(0),
            probed: OnceCell::new_with(probed),
        }
    }

    pub(crate) fn reads(&self, command: &str) -> Vec<String> {
        let home = super::paths::home().map(|h| h.display().to_string());
        borril_kernel::classify_shell(command, &self.policy, home.as_deref()).reads
    }

    async fn probe(&self, sandbox: &OsSandbox) -> Result<PathBuf, String> {
        self.probed.get_or_init(|| sandbox.check()).await.clone()
    }

    fn sandbox_args(&self, sandbox: &OsSandbox, command: &str, cx: &SandboxCall) -> Vec<OsString> {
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
        if cx.plan_mode {
            args.extend(["--ro-bind".into(), (&self.root).into(), (&self.root).into()]);
        } else {
            for path in std::iter::once(&self.root).chain(&sandbox.writable) {
                args.extend(["--bind".into(), path.into(), path.into()]);
            }
        }
        for path in self.protected.iter().filter(|p| p.exists()) {
            args.extend(["--ro-bind".into(), path.into(), path.into()]);
        }
        if cx.approved_by_person {
            return args;
        }
        let shown: Vec<String> = if cx.approved {
            self.reads(command)
        } else {
            Vec::new()
        };
        for (path, dir) in self.secrets.masks(&self.root) {
            if shown.iter().any(|read| Path::new(read) == path) {
                continue;
            }
            if dir {
                args.extend(["--tmpfs".into(), path.into()]);
            } else {
                args.extend(["--ro-bind".into(), "/dev/null".into(), path.into()]);
            }
        }
        args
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
        let mut cmd = match sandbox {
            Some((sandbox, bwrap)) => {
                let mut cmd = tokio::process::Command::new(bwrap);
                let mut args = self.sandbox_args(sandbox, command, call);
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
        cmd.env_clear()
            .envs(child_env(env, call.approved_by_person))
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
        let collector = tokio::task::spawn_blocking(move || collect_output(reader, max, &shared));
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
        let id = format!("bg_{}", self.counter.fetch_add(1, Ordering::SeqCst) + 1);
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
        self.jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(owner)
            .or_default()
            .push(job.clone());
        let reading = job.clone();
        let reader_task = tokio::task::spawn_blocking(move || {
            let mut buf = [0u8; 8192];
            loop {
                let n = match reader.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                };
                let mut out = reading.output.lock().unwrap_or_else(|e| e.into_inner());
                out.text.extend(&buf[..n]);
                if out.text.len() > JOB_BUFFER_BYTES {
                    let excess = out.text.len() - JOB_BUFFER_BYTES;
                    out.text.drain(..excess);
                    out.dropped += excess;
                }
            }
        });
        let waiting = job.clone();
        let notices = cx.notices.clone();
        tokio::spawn(async move {
            let status = child.wait().await;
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
        self.jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(owner)
            .and_then(|jobs| jobs.iter().find(|j| j.id == id).cloned())
            .ok_or_else(|| {
                ToolError::model(format!(
                    "no background command '{id}'; bash returns the id when it starts one"
                ))
            })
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
        let removed = self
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

fn after_newline(bytes: &[u8], from: usize) -> usize {
    bytes[from.min(bytes.len())..]
        .iter()
        .position(|b| *b == b'\n')
        .map_or(from, |at| from + at + 1)
}

fn tail(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_string();
    }
    let mut start = after_newline(text.as_bytes(), text.len() - max);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    format!("[{} earlier bytes not shown]\n{}", start, &text[start..])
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

fn progress_chunk(chunk: &[u8]) -> String {
    let keep = match chunk.len().checked_sub(4096) {
        Some(cut) if cut > 0 => after_newline(chunk, cut),
        _ => 0,
    };
    String::from_utf8_lossy(&chunk[keep..]).into_owned()
}

struct ProgressMasker {
    masker: borril_kernel::LineMasker,
    partial: Vec<u8>,
    long_line: bool,
}

impl ProgressMasker {
    fn new() -> Self {
        Self {
            masker: borril_kernel::LineMasker::text(),
            partial: Vec::new(),
            long_line: false,
        }
    }

    fn push(&mut self, bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut start = 0;
        if self.long_line {
            if let Some(at) = bytes.iter().position(|b| *b == b'\n') {
                self.long_line = false;
                out.push(b'\n');
                start = at + 1;
            } else {
                return out;
            }
        }
        self.partial.extend_from_slice(&bytes[start..]);
        while let Some(at) = self.partial.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.partial.drain(..=at).collect();
            let text = String::from_utf8_lossy(&line);
            out.extend_from_slice(self.masker.mask_line(&text).as_bytes());
        }
        if self.partial.len() >= MAX_PARTIAL_LINE {
            let line = std::mem::take(&mut self.partial);
            let text = String::from_utf8_lossy(&line);
            let masked = self.masker.mask_line(&text);
            out.extend_from_slice(masked.as_bytes());
            self.long_line = true;
        }
        out
    }
}

fn collect_output(mut reader: impl Read, max: usize, pending: &Mutex<Vec<u8>>) -> (String, usize) {
    let head_cap = max / 2;
    let tail_cap = max - head_cap;
    let mut head: Vec<u8> = Vec::new();
    let mut tail: VecDeque<u8> = VecDeque::new();
    let mut total = 0usize;
    let mut buf = [0u8; 8192];
    let mut progress = ProgressMasker::new();
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        total += n;
        let masked = progress.push(&buf[..n]);
        if !masked.is_empty() {
            let mut pending = pending.lock().unwrap_or_else(|e| e.into_inner());
            pending.extend_from_slice(&masked);
            if pending.len() > 2 * 4096 {
                let excess = after_newline(&pending, pending.len() - 4096);
                pending.drain(..excess);
            }
        }
        let mut chunk = &buf[..n];
        if head.len() < head_cap {
            let take = (head_cap - head.len()).min(chunk.len());
            head.extend_from_slice(&chunk[..take]);
            chunk = &chunk[take..];
        }
        tail.extend(chunk);
        if tail.len() > tail_cap {
            let excess = tail.len() - tail_cap;
            tail.drain(..excess);
        }
    }
    let tail: Vec<u8> = tail.into();
    if total <= max {
        head.extend_from_slice(&tail);
        return (String::from_utf8_lossy(&head).into_owned(), total);
    }
    let partial = |len: usize| if len > MAX_PARTIAL_LINE { 0 } else { len };
    let head_end = head
        .iter()
        .rposition(|b| *b == b'\n')
        .map_or(head.len() - partial(head.len()), |at| at + 1);
    let tail_start = tail
        .iter()
        .position(|b| *b == b'\n')
        .map_or(partial(tail.len()), |at| at + 1);
    let (head, tail) = (&head[..head_end], &tail[tail_start..]);
    let text = format!(
        "{}\n[output truncated: {} of {total} bytes omitted]\n{}",
        String::from_utf8_lossy(head),
        total - head.len() - tail.len(),
        String::from_utf8_lossy(tail)
    );
    (text, total)
}

#[cfg(test)]
mod tests {
    use super::{OsSandbox, SandboxCall, SecretFiles, Shell, child_env};
    use std::ffi::OsString;
    use std::sync::Arc;
    use std::time::Duration;

    fn shell_with_secret() -> (Shell, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("borril-shell-{}", uuid::Uuid::new_v4()));
        let root = dir.join("project");
        std::fs::create_dir_all(&root).unwrap();
        let key = dir.join("id_test");
        std::fs::write(&key, "key").unwrap();
        let shell = Shell::new(
            root.clone(),
            Vec::new(),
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

    fn vars(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
        pairs
            .iter()
            .map(|(name, value)| (OsString::from(name), OsString::from(value)))
            .collect()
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
                "GITHUB_TOKEN"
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
        big.push_str(&"line\n".repeat(50));
        big.push_str("TOKEN=");
        big.push_str(&"y".repeat(40));
        let (out, total) =
            super::collect_output(big.as_bytes(), 100, &std::sync::Mutex::new(Vec::new()));
        assert_eq!(total, big.len());
        assert!(!out.contains("xxxx"), "{out}");
        assert!(
            out.lines().all(|l| l.is_empty()
                || l == "line"
                || l.starts_with('[')
                || l.starts_with("TOKEN=")),
            "{out}"
        );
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
        let mut masker = super::ProgressMasker::new();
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
        let mut masker = super::ProgressMasker::new();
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
        let mut masker = super::ProgressMasker::new();
        let first = masker.push(b"first\nsec");
        let second = masker.push(b"ond\nthird\n");
        assert_eq!(String::from_utf8(first).unwrap(), "first\n");
        assert_eq!(String::from_utf8(second).unwrap(), "second\nthird\n");
        assert_eq!(super::progress_chunk(b"first\nsecond\n"), "first\nsecond\n");
    }

    #[test]
    fn progress_masks_a_long_partial_private_key_line() {
        let mut masker = super::ProgressMasker::new();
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
        let (output, total) = super::collect_output(input.as_bytes(), 1024, &pending);
        assert_eq!(output, input);
        assert_eq!(total, input.len());
        let seen = String::from_utf8(pending.into_inner().unwrap()).unwrap();
        assert_eq!(seen, "first\nDB_PASSWORD=***\nlast\n");
    }
}
