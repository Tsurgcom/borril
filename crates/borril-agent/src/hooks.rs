//! Hooks: shell commands the agent runs before and after tool calls and when a turn ends.

use async_trait::async_trait;
use borril_kernel::glob_match;
use borril_plugins::fsutil::{
    AtomicPermissions, create_private_dir, lock_path, open_lock, write_atomic,
};
use borril_plugins::process::kill_group;
use borril_runtime::{
    AfterToolInput, AfterTurnInput, BeforeToolDecision, BeforeToolInput, HookHandler,
    ToolExecutionOutcome,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// How long a hook may run when its `timeout` is not set.
pub const DEFAULT_HOOK_TIMEOUT: Duration = Duration::from_secs(60);

/// The longest `timeout` a hook may set, in seconds: one day.
pub const MAX_HOOK_TIMEOUT_SECS: u64 = 86_400;

const MAX_OUTPUT_BYTES: usize = 64 * 1024;
const BLOCK_EXIT: i32 = 2;
const READ_GRACE: Duration = Duration::from_millis(500);

/// When a hook runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum HookEvent {
    /// Before a tool call runs, after the call is stored. Exit 2 refuses the call.
    BeforeTool,
    /// After a tool call ran, before the model sees the result. Output is added to the result.
    AfterTool,
    /// After a turn ends, whatever its outcome. The hook only observes.
    AfterTurn,
}

impl HookEvent {
    /// Returns the name the event is written as: `before_tool`, `after_tool` or `after_turn`.
    pub fn name(self) -> &'static str {
        match self {
            Self::BeforeTool => "before_tool",
            Self::AfterTool => "after_tool",
            Self::AfterTurn => "after_turn",
        }
    }
}

/// One hook from a config file's `[[agent.hooks]]` list.
///
/// ```toml
/// [[agent.hooks]]
/// event = "before_tool"
/// matcher = "bash|write"
/// command = "./scripts/check-call.sh"
/// timeout = 30
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HookDef {
    /// When the hook runs.
    pub event: HookEvent,
    /// The tools it runs for, as names where `*` matches any characters and `|` separates
    /// alternatives; every tool when unset. Only tool events take one.
    pub matcher: Option<String>,
    /// The shell command, run with `sh -c` in the project root.
    pub command: String,
    /// How long it may run before it is stopped.
    pub timeout: Duration,
}

impl HookDef {
    fn matches(&self, tool: &str) -> bool {
        self.matcher
            .as_deref()
            .is_none_or(|m| m.split('|').any(|alt| glob_match(alt.trim(), tool, false)))
    }
}

/// Parses the `hooks` list of an `[agent]` table.
///
/// # Errors
///
/// Returns what is wrong, naming the key: an unknown event or key, a missing command, a
/// matcher on `after_turn`, or a timeout that is not a positive number of seconds.
pub fn parse_hooks(value: &Value) -> Result<Vec<HookDef>, String> {
    let items = value
        .as_array()
        .ok_or("agent.hooks must be a list of tables such as [[agent.hooks]]")?;
    let mut hooks = Vec::new();
    for (index, item) in items.iter().enumerate() {
        let at = format!("agent.hooks[{index}]");
        let table = item
            .as_object()
            .ok_or_else(|| format!("{at} must be a table"))?;
        let mut event = None;
        let mut matcher = None;
        let mut command = None;
        let mut timeout = DEFAULT_HOOK_TIMEOUT;
        for (key, value) in table {
            let text = || {
                value
                    .as_str()
                    .map(str::to_string)
                    .ok_or_else(|| format!("{at}.{key} must be a string"))
            };
            match key.as_str() {
                "event" => {
                    event = Some(match text()?.as_str() {
                        "before_tool" => HookEvent::BeforeTool,
                        "after_tool" => HookEvent::AfterTool,
                        "after_turn" => HookEvent::AfterTurn,
                        other => {
                            return Err(format!(
                                "{at}.event {other:?} is unknown; expected before_tool, \
                                 after_tool or after_turn"
                            ));
                        }
                    });
                }
                "matcher" => matcher = Some(text()?),
                "command" => command = Some(text()?),
                "timeout" => {
                    let secs = value
                        .as_u64()
                        .filter(|s| (1..=MAX_HOOK_TIMEOUT_SECS).contains(s))
                        .ok_or_else(|| {
                            format!(
                                "{at}.timeout must be a whole number of seconds from 1 to \
                                 {MAX_HOOK_TIMEOUT_SECS}"
                            )
                        })?;
                    timeout = Duration::from_secs(secs);
                }
                other => {
                    return Err(format!(
                        "unknown key '{at}.{other}'; expected event, matcher, command or timeout"
                    ));
                }
            }
        }
        let event = event.ok_or_else(|| format!("{at} needs an event"))?;
        let command = command
            .filter(|c| !c.trim().is_empty())
            .ok_or_else(|| format!("{at} needs a command"))?;
        if event == HookEvent::AfterTurn && matcher.is_some() {
            return Err(format!("{at}.matcher applies only to tool events"));
        }
        hooks.push(HookDef {
            event,
            matcher,
            command,
            timeout,
        });
    }
    Ok(hooks)
}

/// Returns a digest of hook definitions and of the project files they run, which changes
/// when any event, matcher, command or timeout changes, or when a file inside `root` that a
/// command names is created, changed or removed.
pub fn hooks_digest(hooks: &[HookDef], root: &Path) -> String {
    let canonical: Vec<Value> = hooks
        .iter()
        .map(|h| {
            json!([
                h.event.name(),
                h.matcher,
                h.command,
                h.timeout.as_secs(),
                named_files(&h.command, root)
            ])
        })
        .collect();
    let digest = Sha256::digest(Value::Array(canonical).to_string().as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn named_files(command: &str, root: &Path) -> Vec<Value> {
    let Ok(root) = std::fs::canonicalize(root) else {
        return Vec::new();
    };
    let mut files = Vec::new();
    let mut inputs = Vec::new();
    let mut output_next = false;
    for word in command.split_whitespace() {
        if std::mem::take(&mut output_next) {
            continue;
        }
        let (read, writes) = match word.split_once('>') {
            Some((read, target)) => (read, Some(target)),
            None => (word, None),
        };
        inputs.push(read);
        if writes.is_some_and(|t| t.trim_start_matches(['>', '&', '|']).is_empty()) {
            output_next = true;
        }
    }
    let tokens = inputs
        .into_iter()
        .flat_map(|w| w.split(|c: char| ";&|()<'\"`=".contains(c)))
        .filter(|t| !t.is_empty());
    for token in tokens {
        let token = token.strip_prefix("./").unwrap_or(token);
        let path = root.join(token);
        let Ok(resolved) = std::fs::canonicalize(&path) else {
            files.push(json!([token, Value::Null]));
            continue;
        };
        if !resolved.starts_with(&root) || !resolved.is_file() {
            continue;
        }
        let digest = std::fs::read(&resolved)
            .map(|bytes| {
                Sha256::digest(&bytes)
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>()
            })
            .unwrap_or_default();
        files.push(json!([token, digest]));
    }
    files
}

const INTERPRETERS: &[(&str, &str)] = &[
    ("sh", "euxvn"),
    ("bash", "euxvn"),
    ("zsh", "euxvn"),
    ("dash", "euxvn"),
    ("ksh", "euxvn"),
    ("fish", "n"),
    ("python", "BEIsuq"),
    ("python3", "BEIsuq"),
    ("perl", "wWT"),
    ("ruby", "wW"),
];

const INERT: &[&str] = &["true", "false", "exit", "echo", "printf", ":"];

/// Returns whether every file `command` runs or names lies in the project's
/// [`.borril`](crate::extensions::PROJECT_DIR) folder under `root`, which the agent's tools
/// never change, so trusting the hook cannot later run a file the agent wrote.
///
/// `sh .borril/hooks/lint.sh` and `python3 .borril/check.py` are contained; `make lint`,
/// `cargo clippy`, `npm test` and `sh scripts/a.sh` are not, since they run files such as
/// a `Makefile`, build scripts or `package.json` scripts that the agent can edit. Only shells,
/// Python, Perl and Ruby count as interpreters, with a few options each that load nothing:
/// `node`, `bun`, `deno`, `tsx`, `lua` and `php` read modules or configuration from the
/// project root, and options such as `-I` or `-M` add project code. A command that the check
/// cannot follow, such as one using `$VAR`, globs, `-c` or an unknown option, is not contained.
pub fn hook_is_contained(command: &str, root: &Path) -> bool {
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| lexical(root));
    let folder = root.join(crate::extensions::PROJECT_DIR);
    let inside = |token: &str| {
        let token = token.strip_prefix("./").unwrap_or(token);
        if token.is_empty() || token.contains(['$', '*', '?', '[', '~', '`', '{']) {
            return false;
        }
        let path = lexical(&root.join(token));
        let real = std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        path.starts_with(&folder) && real.starts_with(&folder)
    };
    let names_outside = |token: &str| {
        let token = token.strip_prefix("./").unwrap_or(token);
        if token.contains(['$', '*', '?', '[', '~', '`', '{']) {
            return true;
        }
        let path = lexical(&root.join(token));
        path.starts_with(&root) && path.exists() && path != root && !inside(token)
    };
    let mut any = false;
    let command = command.replace(">&", ">");
    for part in command.split(|c: char| ";&|()\n".contains(c)) {
        let mut words: Vec<&str> = Vec::new();
        let mut skip_next = false;
        for word in part.split_whitespace() {
            if std::mem::take(&mut skip_next) {
                continue;
            }
            match word.split_once('>') {
                Some((read, target)) => {
                    if !read.is_empty() && !read.chars().all(|c| c.is_ascii_digit()) {
                        words.push(read);
                    }
                    if target.trim_start_matches(['>', '&']).is_empty() {
                        skip_next = true;
                    }
                }
                None => words.push(word.trim_start_matches('<')),
            }
        }
        let words: Vec<&str> = words
            .into_iter()
            .map(|w| w.trim_matches(['\'', '"']))
            .filter(|w| !w.is_empty())
            .collect();
        let Some(&program) = words.first() else {
            continue;
        };
        any = true;
        let args = &words[1..];
        let contained = if program.contains('/') {
            inside(program)
        } else if INERT.contains(&program) {
            true
        } else if let Some(&(_, harmless)) = INTERPRETERS.iter().find(|(p, _)| *p == program) {
            match args.iter().find(|a| !a.starts_with('-')) {
                Some(script) => {
                    args.iter().take_while(|a| a.starts_with('-')).all(|a| {
                        let letters = &a[1..];
                        !letters.is_empty() && letters.chars().all(|c| harmless.contains(c))
                    }) && inside(script)
                }
                None => false,
            }
        } else {
            false
        };
        if !contained || args.iter().any(|a| names_outside(a)) {
            return false;
        }
    }
    any
}

/// Returns the trust dialog's text for a project's `hooks`: what they run, how trust works,
/// and for each hook not [contained](hook_is_contained) in `.borril`, a warning that it can
/// run files the agent can edit.
pub fn trust_dialog_body(hooks: &[HookDef], root: &Path) -> String {
    let mut body = String::from(
        "This project's `.borril/borril.toml` runs these commands as you, outside the \
         sandbox, in the project root. A hook can refuse a call or add to its result, but \
         never approve one.\n\nTrust covers the commands and the project files they name. \
         The agent can't change `.borril/`, so a hook that only runs files there stays as you \
         saw it.\n\n",
    );
    let mut uncontained = false;
    for hook in hooks {
        let matcher = hook
            .matcher
            .as_deref()
            .map(|m| format!(" on {m:?}"))
            .unwrap_or_default();
        let warning = if hook_is_contained(&hook.command, root) {
            ""
        } else {
            uncontained = true;
            " ⚠ runs files outside .borril/"
        };
        body.push_str(&format!(
            "- {}{matcher}: {:?}{warning}\n",
            hook.event.name(),
            hook.command
        ));
    }
    if uncontained {
        body.push_str(
            "\n⚠ Hooks marked above run files outside `.borril/` that the agent can edit, \
             such as a Makefile, build scripts or package.json scripts. Trust does not cover \
             those files: after an edit the hook runs the agent's code as you without asking \
             again. Prefer moving the script under `.borril/`, such as \
             `sh .borril/hooks/lint.sh`.\n",
        );
    }
    body
}

fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            std::path::Component::ParentDir => {
                out.pop();
            }
            std::path::Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// Returns the path of the user's hook trust file under the data directory.
pub fn trust_path(var: impl Fn(&str) -> Option<String>) -> Option<PathBuf> {
    borril_runtime::paths::trusted_hooks_path(var)
}

/// The user's answers about projects' hooks, kept in one file outside every project.
///
/// Each project is keyed by its canonical root and remembers the digest of the hooks the
/// user saw and whether they trusted them, so a change to the hooks asks again.
#[derive(Clone, Debug)]
pub struct HookTrust {
    path: PathBuf,
}

impl HookTrust {
    /// Uses the trust store at `path`, which need not exist yet.
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// The file the store is kept in.
    pub fn path(&self) -> &Path {
        &self.path
    }

    fn read(&self) -> std::io::Result<Option<BTreeMap<String, Value>>> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        serde_json::from_str(&text).map(Some).map_err(|e| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("{} is not a valid trust store: {e}", self.path.display()),
            )
        })
    }

    fn ensure_parent(&self) -> std::io::Result<()> {
        if let Some(dir) = self.path.parent().filter(|d| !d.as_os_str().is_empty()) {
            create_private_dir(dir)?;
        }
        Ok(())
    }

    fn write_atomic(&self, all: &BTreeMap<String, Value>) -> std::io::Result<()> {
        let text = serde_json::to_vec_pretty(all)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        write_atomic(&self.path, &text, AtomicPermissions::Private)
    }

    /// Returns what the user answered about exactly these hooks for the project at `root`:
    /// `Some(true)` when they trusted them, `Some(false)` when they declined, `None` when
    /// they have not been asked or the hooks changed since.
    pub fn answer(&self, root: &Path, digest: &str) -> Option<bool> {
        let all = self.read().ok().flatten()?;
        let entry = all.get(&root.to_string_lossy().into_owned())?;
        (entry["digest"] == digest)
            .then(|| entry["trusted"].as_bool())
            .flatten()
    }

    /// Returns whether the user trusted exactly these hooks for the project at `root`.
    pub fn is_trusted(&self, root: &Path, digest: &str) -> bool {
        self.answer(root, digest) == Some(true)
    }

    /// Records the user's answer about the hooks with `digest` for the project at `root`,
    /// replacing any earlier answer for it.
    ///
    /// Concurrent writers in this or another process are serialized with a lock file, and
    /// the store is replaced atomically.
    ///
    /// # Errors
    ///
    /// Returns the error when the store exists but is unreadable or not valid JSON, so its
    /// existing answers are never discarded, or when the store can't be written.
    pub fn record(&self, root: &Path, digest: &str, trusted: bool) -> std::io::Result<()> {
        self.ensure_parent()?;
        let (lock, _) = open_lock(&lock_path(&self.path))?;
        lock.lock()?;
        let mut all = self.read()?.unwrap_or_default();
        all.insert(
            root.to_string_lossy().into_owned(),
            json!({ "digest": digest, "trusted": trusted }),
        );
        self.write_atomic(&all)
    }
}

/// Where a hook's warnings go: the terminal's notice line, or standard error.
pub type HookNotices = Arc<dyn Fn(String) + Send + Sync>;

/// Runs the user's hooks, and the project's once the user trusts them, as shell commands.
///
/// A hook gets a JSON description of the event on standard input and runs in the project
/// root as the user, with the user's environment. Exit 0 goes on, and after a tool call its
/// output is added to the result. Exit 2 refuses a call before it runs, with standard error
/// as the reason the model sees, and after a call adds standard error to the result. Any
/// other exit, a timeout or a hook that can't start is a warning to the user and the call
/// goes on.
///
/// A hook can refuse a call or add to its result, but never approve one: it answers only
/// "go on" or "refuse", so the permission rules, the bash floor, the secret checks and plan
/// mode still decide every call it lets through.
pub struct ShellHooks {
    root: PathBuf,
    user: Vec<HookDef>,
    project: Vec<HookDef>,
    project_trusted: Arc<AtomicBool>,
    trusted_digest: String,
    notices: HookNotices,
}

struct Ran {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

impl ShellHooks {
    /// Runs `user` hooks, then `project` hooks while `project_trusted` is set, in `root`.
    ///
    /// `trusted_digest` is the [`hooks_digest`] the user trusted or was shown. Before each
    /// event the project's hooks are checked against it again, so once a file they run
    /// changes, such as a script the agent edited, they stop running until the user trusts
    /// them again.
    pub fn new(
        root: impl Into<PathBuf>,
        user: Vec<HookDef>,
        project: Vec<HookDef>,
        project_trusted: Arc<AtomicBool>,
        trusted_digest: String,
        notices: HookNotices,
    ) -> Self {
        Self {
            root: root.into(),
            user,
            project,
            project_trusted,
            trusted_digest,
            notices,
        }
    }

    fn project_runs(&self) -> bool {
        if self.project.is_empty() || !self.project_trusted.load(Ordering::SeqCst) {
            return false;
        }
        if hooks_digest(&self.project, &self.root) == self.trusted_digest {
            return true;
        }
        if self.project_trusted.swap(false, Ordering::SeqCst) {
            (self.notices)(
                "⚠ the project's hooks or a file they run changed since you trusted them, so \
                 they are skipped; restart borril agent to review them"
                    .into(),
            );
        }
        false
    }

    /// Returns how long the runtime must let one event's hooks run: the sum of the longest
    /// event's timeouts, plus a margin.
    pub fn time_budget(&self) -> Duration {
        let mut sums: BTreeMap<HookEvent, Duration> = BTreeMap::new();
        for hook in self.user.iter().chain(&self.project) {
            let sum = sums.entry(hook.event).or_default();
            *sum = sum.saturating_add(hook.timeout);
        }
        sums.into_values()
            .max()
            .unwrap_or_default()
            .saturating_add(Duration::from_secs(5))
    }

    fn active(&self, event: HookEvent, tool: Option<&str>) -> Vec<&HookDef> {
        let project = self.project_runs();
        self.user
            .iter()
            .chain(self.project.iter().filter(|_| project))
            .filter(|h| h.event == event && tool.is_none_or(|t| h.matches(t)))
            .collect()
    }

    async fn run(&self, hook: &HookDef, input: &Value) -> Option<Ran> {
        let child = match tokio::process::Command::new("sh")
            .arg("-c")
            .arg(&hook.command)
            .current_dir(&self.root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()
        {
            Ok(child) => child,
            Err(e) => {
                (self.notices)(format!("⚠ hook {:?} could not start: {e}", hook.command));
                return None;
            }
        };
        let pgid = child
            .id()
            .and_then(|id| i32::try_from(id).ok())
            .unwrap_or(0);
        let mut guard = ChildGuard {
            pgid,
            child: Some(child),
        };
        let child = guard.child.as_mut()?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take()?;
        let stderr = child.stderr.take()?;
        let payload = input.to_string();
        let mut write_task = Task::spawn(async move {
            if let Some(mut stdin) = stdin {
                let _ = stdin.write_all(payload.as_bytes()).await;
            }
        });
        let mut out_task = Task::spawn(capped(stdout));
        let mut err_task = Task::spawn(capped(stderr));
        let wait = guard.child.as_mut().expect("child is present").wait();
        let (status, timed_out) = match tokio::time::timeout(hook.timeout, wait).await {
            Ok(status) => (status.ok(), false),
            Err(_) => {
                kill_group(pgid);
                let status = match guard.child.as_mut() {
                    Some(child) => child.wait().await.ok(),
                    None => None,
                };
                (status, true)
            }
        };
        kill_group(pgid);
        guard.disarm();
        let (stdout, stderr) = drain(&mut write_task, &mut out_task, &mut err_task).await;
        if timed_out {
            (self.notices)(format!(
                "⚠ hook {:?} timed out after {}s and was stopped",
                hook.command,
                hook.timeout.as_secs()
            ));
            None
        } else {
            Some(Ran {
                code: status.and_then(|s| s.code()),
                stdout,
                stderr,
            })
        }
    }

    fn warn(&self, hook: &HookDef, ran: &Ran) {
        let code = ran
            .code
            .map_or_else(|| "a signal".to_string(), |c| c.to_string());
        let detail = borril_kernel::mask_text(ran.stderr.trim());
        (self.notices)(if detail.is_empty() {
            format!("⚠ hook {:?} exited with {code}", hook.command)
        } else {
            format!("⚠ hook {:?} exited with {code}: {detail}", hook.command)
        });
    }
}

struct ChildGuard {
    pgid: i32,
    child: Option<tokio::process::Child>,
}

impl ChildGuard {
    fn disarm(&mut self) {
        self.child = None;
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        kill_group(self.pgid);
        if let Some(mut child) = self.child.take()
            && let Ok(handle) = tokio::runtime::Handle::try_current()
        {
            handle.spawn(async move {
                let _ = child.wait().await;
            });
        }
    }
}

struct Task<T> {
    handle: Option<tokio::task::JoinHandle<T>>,
}

impl<T> Task<T> {
    fn spawn(future: impl std::future::Future<Output = T> + Send + 'static) -> Self
    where
        T: Send + 'static,
    {
        Self {
            handle: Some(tokio::spawn(future)),
        }
    }

    async fn finish(&mut self) -> Option<T> {
        let handle = self.handle.as_mut()?;
        handle.await.ok()
    }

    fn abort(&self) {
        if let Some(handle) = &self.handle {
            handle.abort();
        }
    }
}

impl<T> Drop for Task<T> {
    fn drop(&mut self) {
        self.abort();
    }
}

async fn drain(
    write: &mut Task<()>,
    out: &mut Task<String>,
    err: &mut Task<String>,
) -> (String, String) {
    let collect = async {
        let (_, stdout, stderr) = tokio::join!(write.finish(), out.finish(), err.finish());
        (stdout.unwrap_or_default(), stderr.unwrap_or_default())
    };
    match tokio::time::timeout(READ_GRACE, collect).await {
        Ok(output) => output,
        Err(_) => {
            write.abort();
            out.abort();
            err.abort();
            (String::new(), String::new())
        }
    }
}

async fn capped(mut reader: impl tokio::io::AsyncRead + Unpin) -> String {
    let mut kept = Vec::new();
    let mut buffer = [0u8; 8192];
    while let Ok(n) = reader.read(&mut buffer).await {
        if n == 0 {
            break;
        }
        let room = MAX_OUTPUT_BYTES.saturating_sub(kept.len());
        kept.extend_from_slice(&buffer[..n.min(room)]);
    }
    String::from_utf8_lossy(&kept).into_owned()
}

fn add_note(outcome: ToolExecutionOutcome, note: &str) -> ToolExecutionOutcome {
    match outcome {
        ToolExecutionOutcome::Ok {
            content,
            raw_byte_len,
            profile_patch,
            trust,
            details,
            attachments,
        } => {
            let content = match content {
                Value::String(text) => Value::String(format!("{text}\n\n{note}")),
                other => json!({ "result": other, "hook": note }),
            };
            ToolExecutionOutcome::Ok {
                content,
                raw_byte_len: raw_byte_len + note.len(),
                profile_patch,
                trust,
                details,
                attachments,
            }
        }
        ToolExecutionOutcome::Error { message } => ToolExecutionOutcome::Error {
            message: format!("{message}\n\n{note}"),
        },
        suspend @ ToolExecutionOutcome::Suspend { .. } => suspend,
    }
}

#[async_trait]
impl HookHandler for ShellHooks {
    async fn before_tool(&self, input: BeforeToolInput) -> BeforeToolDecision {
        let payload = json!({
            "event": HookEvent::BeforeTool.name(),
            "project": self.root,
            "instance_id": input.instance_id,
            "turn_id": input.turn_id,
            "call_id": input.call_id,
            "tool": input.tool_name,
            "args": input.args,
        });
        for hook in self.active(HookEvent::BeforeTool, Some(&input.tool_name)) {
            let Some(ran) = self.run(hook, &payload).await else {
                continue;
            };
            match ran.code {
                Some(0) => {}
                Some(BLOCK_EXIT) => {
                    let reason = ran.stderr.trim();
                    return BeforeToolDecision::Deny {
                        reason: if reason.is_empty() {
                            format!("a hook refused this call: {}", hook.command)
                        } else {
                            format!("a hook refused this call: {reason}")
                        },
                    };
                }
                _ => self.warn(hook, &ran),
            }
        }
        BeforeToolDecision::Allow
    }

    async fn after_tool(
        &self,
        input: AfterToolInput,
        mut outcome: ToolExecutionOutcome,
    ) -> ToolExecutionOutcome {
        if matches!(outcome, ToolExecutionOutcome::Suspend { .. }) {
            return outcome;
        }
        let hooks = self.active(HookEvent::AfterTool, Some(&input.tool_name));
        if hooks.is_empty() {
            return outcome;
        }
        let result = match &outcome {
            ToolExecutionOutcome::Ok { content, .. } => json!({ "ok": true, "content": content }),
            ToolExecutionOutcome::Error { message } => json!({ "ok": false, "error": message }),
            ToolExecutionOutcome::Suspend { .. } => Value::Null,
        };
        let payload = json!({
            "event": HookEvent::AfterTool.name(),
            "project": self.root,
            "instance_id": input.instance_id,
            "turn_id": input.turn_id,
            "call_id": input.call_id,
            "tool": input.tool_name,
            "args": input.args,
            "result": result,
        });
        for hook in hooks {
            let Some(ran) = self.run(hook, &payload).await else {
                continue;
            };
            match ran.code {
                Some(0) if !ran.stdout.trim().is_empty() => {
                    outcome = add_note(outcome, &format!("[hook] {}", ran.stdout.trim()));
                }
                Some(0) => {}
                Some(BLOCK_EXIT) => {
                    let reason = ran.stderr.trim();
                    let reason = if reason.is_empty() {
                        hook.command.as_str()
                    } else {
                        reason
                    };
                    outcome = add_note(outcome, &format!("[hook objected] {reason}"));
                }
                _ => self.warn(hook, &ran),
            }
        }
        outcome
    }

    async fn after_turn(&self, input: AfterTurnInput) {
        let hooks = self.active(HookEvent::AfterTurn, None);
        if hooks.is_empty() {
            return;
        }
        let payload = json!({
            "event": HookEvent::AfterTurn.name(),
            "project": self.root,
            "instance_id": input.instance_id,
            "turn_id": input.turn_id,
            "outcome": input.outcome,
        });
        for hook in hooks {
            if let Some(ran) = self.run(hook, &payload).await
                && ran.code != Some(0)
            {
                self.warn(hook, &ran);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustix::process::Pid;

    #[test]
    fn hooks_parse_with_defaults_and_refuse_mistakes() {
        let hooks = parse_hooks(&json!([
            { "event": "before_tool", "matcher": "bash|mcp__*", "command": "true", "timeout": 5 },
            { "event": "after_turn", "command": "echo done" },
        ]))
        .unwrap();
        assert_eq!(hooks[0].timeout, Duration::from_secs(5));
        assert_eq!(hooks[1].timeout, DEFAULT_HOOK_TIMEOUT);
        assert!(hooks[0].matches("bash") && hooks[0].matches("mcp__github__search"));
        assert!(!hooks[0].matches("write"));
        for bad in [
            json!({ "event": "before_tool" }),
            json!([{ "event": "session_start", "command": "x" }]),
            json!([{ "event": "before_tool", "command": "x", "approve": true }]),
            json!([{ "event": "after_turn", "command": "x", "matcher": "bash" }]),
            json!([{ "event": "after_tool", "command": "x", "timeout": 0 }]),
            json!([{ "event": "after_tool", "command": "x", "timeout": 86_401 }]),
            json!([{ "event": "after_tool", "command": "x", "timeout": 7_000_000_000_000_000_000u64 }]),
            json!([{ "event": "after_tool", "command": " " }]),
        ] {
            assert!(parse_hooks(&bad).is_err(), "{bad}");
        }
        let longest = parse_hooks(&json!([
            { "event": "after_turn", "command": "x", "timeout": MAX_HOOK_TIMEOUT_SECS }
        ]))
        .unwrap();
        assert_eq!(
            longest[0].timeout,
            Duration::from_secs(MAX_HOOK_TIMEOUT_SECS)
        );
    }

    #[test]
    fn the_time_budget_saturates_instead_of_overflowing() {
        let huge = hook("true", Duration::from_secs(u64::MAX / 2));
        let hooks = ShellHooks::new(
            temp_root("budget"),
            vec![huge.clone(), huge.clone()],
            vec![huge],
            Arc::new(AtomicBool::new(false)),
            String::new(),
            Arc::new(|_| {}),
        );
        assert_eq!(hooks.time_budget(), Duration::MAX);
    }

    #[test]
    fn hooks_that_run_only_files_in_the_borril_folder_are_contained() {
        let root = temp_root("contained");
        std::fs::create_dir_all(root.join(".borril/hooks")).unwrap();
        std::fs::create_dir_all(root.join("scripts")).unwrap();
        std::fs::write(root.join(".borril/hooks/lint.sh"), "exit 0").unwrap();
        std::fs::write(root.join(".borril/check.py"), "print(1)").unwrap();
        std::fs::write(root.join("scripts/a.sh"), "exit 0").unwrap();
        std::fs::write(root.join("Makefile"), "lint:\n").unwrap();
        std::os::unix::fs::symlink(root.join("scripts/a.sh"), root.join(".borril/link.sh"))
            .unwrap();
        for command in [
            "sh .borril/hooks/lint.sh",
            "bash ./.borril/hooks/lint.sh > /dev/null 2>&1",
            "python3 .borril/check.py",
            ".borril/hooks/lint.sh",
            "sh .borril/hooks/lint.sh && python3 .borril/check.py",
            "sh .borril/hooks/missing.sh",
            "sh -eu .borril/hooks/lint.sh",
            "python3 -I .borril/check.py",
            "perl -w .borril/check.pl",
        ] {
            assert!(hook_is_contained(command, &root), "{command}");
        }
        for command in [
            "make lint",
            "cargo clippy",
            "npm test",
            "pytest",
            "sh scripts/a.sh",
            "./scripts/a.sh",
            "sh .borril/../scripts/a.sh",
            "sh .borril/link.sh",
            "bash -c 'sh .borril/hooks/lint.sh'",
            "python3 -m pytest",
            "sh .borril/hooks/lint.sh Makefile",
            "sh .borril/hooks/lint.sh; make lint",
            "sh $HOOKS/lint.sh",
            "sh .borril/hooks/*.sh",
            "",
            "bun .borril/check.ts",
            "node .borril/check.js",
            "deno run .borril/check.ts",
            "deno .borril/check.ts",
            "tsx .borril/check.ts",
            "lua .borril/check.lua",
            "php .borril/check.php",
            "perl -Ilib .borril/check.pl",
            "perl -MFoo .borril/check.pl",
            "perl -Ilib -MFoo .borril/check.pl",
            "ruby -Ilib .borril/check.rb",
            "ruby -rfoo .borril/check.rb",
            "python3 -X dev .borril/check.py",
            "sh - .borril/hooks/lint.sh",
        ] {
            assert!(!hook_is_contained(command, &root), "{command}");
        }
    }

    #[test]
    fn the_trust_dialog_warns_about_hooks_that_run_files_the_agent_can_edit() {
        let root = temp_root("dialog");
        std::fs::create_dir_all(root.join(".borril/hooks")).unwrap();
        std::fs::write(root.join(".borril/hooks/lint.sh"), "exit 0").unwrap();
        let contained = parse_hooks(&json!([
            { "event": "after_tool", "command": "sh .borril/hooks/lint.sh" }
        ]))
        .unwrap();
        let body = trust_dialog_body(&contained, &root);
        assert!(body.contains("sh .borril/hooks/lint.sh"), "{body}");
        assert!(!body.contains('⚠'), "{body}");
        let mixed = parse_hooks(&json!([
            { "event": "after_tool", "command": "sh .borril/hooks/lint.sh" },
            { "event": "after_turn", "command": "make lint" }
        ]))
        .unwrap();
        let body = trust_dialog_body(&mixed, &root);
        assert!(
            body.contains("- after_turn: \"make lint\" ⚠ runs files outside .borril/"),
            "{body}"
        );
        assert!(
            body.contains("- after_tool: \"sh .borril/hooks/lint.sh\"\n"),
            "{body}"
        );
        assert!(body.contains("Makefile"), "{body}");
        assert!(
            body.contains("moving the script under `.borril/`"),
            "{body}"
        );
    }

    #[test]
    fn the_digest_follows_every_field() {
        let root = Path::new("/nonexistent");
        let base = parse_hooks(&json!([{ "event": "before_tool", "command": "a" }])).unwrap();
        let digest = hooks_digest(&base, root);
        assert_eq!(digest, hooks_digest(&base.clone(), root));
        for changed in [
            json!([{ "event": "after_tool", "command": "a" }]),
            json!([{ "event": "before_tool", "command": "b" }]),
            json!([{ "event": "before_tool", "command": "a", "matcher": "bash" }]),
            json!([{ "event": "before_tool", "command": "a", "timeout": 1 }]),
        ] {
            assert_ne!(digest, hooks_digest(&parse_hooks(&changed).unwrap(), root));
        }
    }

    #[test]
    fn the_digest_follows_the_project_files_a_command_names() {
        let root = std::env::temp_dir().join(format!("borril_digest_{}", std::process::id()));
        std::fs::create_dir_all(root.join("scripts")).unwrap();
        std::fs::write(root.join("scripts/lint.sh"), "echo one").unwrap();
        std::fs::write(root.join("check.py"), "print(1)").unwrap();
        let hooks = parse_hooks(&json!([
            { "event": "before_tool", "command": "sh ./scripts/lint.sh && python3 check.py" },
            { "event": "after_tool", "command": "sh .borril/hooks/later.sh" },
        ]))
        .unwrap();
        let before = hooks_digest(&hooks, &root);
        assert_eq!(before, hooks_digest(&hooks, &root));
        std::fs::write(root.join("scripts/lint.sh"), "echo two").unwrap();
        let edited = hooks_digest(&hooks, &root);
        assert_ne!(before, edited);
        std::fs::write(root.join("check.py"), "print(2)").unwrap();
        let python = hooks_digest(&hooks, &root);
        assert_ne!(edited, python);
        std::fs::create_dir_all(root.join(".borril/hooks")).unwrap();
        std::fs::write(root.join(".borril/hooks/later.sh"), "true").unwrap();
        let created = hooks_digest(&hooks, &root);
        assert_ne!(python, created);
        let writes = parse_hooks(&json!([
            { "event": "after_turn", "command": "cat > out.json; echo x >> log 2>err" },
        ]))
        .unwrap();
        let quiet = hooks_digest(&writes, &root);
        for file in ["out.json", "log", "err"] {
            std::fs::write(root.join(file), "written").unwrap();
        }
        assert_eq!(quiet, hooks_digest(&writes, &root));
        std::fs::remove_dir_all(&root).unwrap();
    }

    fn temp_root(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "borril_hooks_{name}_{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&root).unwrap();
        root
    }

    fn hook(command: &str, timeout: Duration) -> HookDef {
        HookDef {
            event: HookEvent::AfterTurn,
            matcher: None,
            command: command.to_string(),
            timeout,
        }
    }

    fn shell_hooks(root: &Path, hook: HookDef, notices: HookNotices) -> ShellHooks {
        ShellHooks::new(
            root,
            vec![hook],
            Vec::new(),
            Arc::new(AtomicBool::new(false)),
            String::new(),
            notices,
        )
    }

    fn read_pid(path: &Path) -> Pid {
        let text = std::fs::read_to_string(path).unwrap();
        Pid::from_raw(text.trim().parse().unwrap()).unwrap()
    }

    async fn wait_until_dead(pid: Pid) -> bool {
        for _ in 0..100 {
            if rustix::process::test_kill_process(pid).is_err() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    #[test]
    fn the_digest_changes_when_a_file_a_command_names_is_created() {
        let root = temp_root("named_file_created");
        let hooks = parse_hooks(&json!([
            { "event": "before_tool", "command": "python3 check.py --strict" },
        ]))
        .unwrap();
        let missing = hooks_digest(&hooks, &root);
        std::fs::write(root.join("check.py"), "print(1)").unwrap();
        let created = hooks_digest(&hooks, &root);
        assert_ne!(missing, created);
        std::fs::write(root.join("check.py"), "print(2)").unwrap();
        let edited = hooks_digest(&hooks, &root);
        assert_ne!(created, edited);
        std::fs::write(root.join("unrelated.txt"), "x").unwrap();
        assert_eq!(edited, hooks_digest(&hooks, &root));
        std::fs::remove_file(root.join("check.py")).unwrap();
        assert_eq!(missing, hooks_digest(&hooks, &root));
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn a_background_child_does_not_make_a_hook_wait_or_keep_running() {
        let root = temp_root("background");
        let hook = hook(
            "sleep 30 & echo $! > bg.pid; echo done",
            Duration::from_secs(5),
        );
        let hooks = shell_hooks(&root, hook.clone(), Arc::new(|_| {}));
        let started = std::time::Instant::now();
        let ran = tokio::time::timeout(Duration::from_secs(4), hooks.run(&hook, &json!({})))
            .await
            .expect("the hook must not wait for the background child")
            .expect("the hook should exit zero");
        assert!(started.elapsed() < Duration::from_secs(3));
        assert_eq!(ran.code, Some(0));
        assert_eq!(ran.stdout.trim(), "done");
        let pid = read_pid(&root.join("bg.pid"));
        assert!(
            wait_until_dead(pid).await,
            "the background child {pid:?} should be killed when the hook exits"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn a_timed_out_hook_kills_its_whole_process_group() {
        let root = temp_root("timeout");
        let notices = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink = notices.clone();
        let notice_sink: HookNotices = Arc::new(move |line| sink.lock().unwrap().push(line));
        let hook = hook(
            "sleep 30 & echo $! > child.pid; wait",
            Duration::from_millis(600),
        );
        let hooks = shell_hooks(&root, hook.clone(), notice_sink);
        let ran = tokio::time::timeout(Duration::from_secs(5), hooks.run(&hook, &json!({})))
            .await
            .expect("the timeout path should return promptly");
        assert!(ran.is_none());
        let pid = read_pid(&root.join("child.pid"));
        assert!(
            wait_until_dead(pid).await,
            "the child {pid:?} survived the timeout"
        );
        let lines = notices.lock().unwrap().clone();
        assert!(
            lines.iter().any(|line| line.contains("timed out")),
            "{lines:?}"
        );
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_corrupt_trust_store_is_preserved_when_recording() {
        let root = temp_root("corrupt_trust");
        let path = root
            .join("state")
            .join(borril_runtime::paths::TRUSTED_HOOKS_FILE);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let bad = "{ not json";
        std::fs::write(&path, bad).unwrap();
        let store = HookTrust::new(&path);
        assert_eq!(store.answer(Path::new("/project"), "d"), None);
        assert!(store.record(Path::new("/project"), "d", true).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), bad);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn concurrent_trust_records_keep_every_projects_answer() {
        let root = temp_root("concurrent_trust");
        let path = root.join(borril_runtime::paths::TRUSTED_HOOKS_FILE);
        let store = HookTrust::new(&path);
        let threads = 4;
        let per = 20;
        let barrier = Arc::new(std::sync::Barrier::new(threads));
        let mut handles = Vec::new();
        for t in 0..threads {
            let store = store.clone();
            let barrier = barrier.clone();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                for i in 0..per {
                    let project = PathBuf::from(format!("/projects/p{t}-{i}"));
                    store.record(&project, "digest", true).unwrap();
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }
        for t in 0..threads {
            for i in 0..per {
                let project = PathBuf::from(format!("/projects/p{t}-{i}"));
                assert_eq!(store.answer(&project, "digest"), Some(true), "{project:?}");
            }
        }
        std::fs::remove_dir_all(&root).unwrap();
    }
}
