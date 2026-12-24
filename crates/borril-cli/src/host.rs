use crate::identity::{Who, login_name, resolve};
use crate::link::{
    Backend, OpenFailure, Opened, Remote, check_attached, held_by_another, open_or_attach_opt,
    terminal_label,
};
use crate::shell_keys::ShellKeys;
use crate::ui::{HostLink, Ready};
use borril_runtime::BorrilRuntime;
use borrild::launch::DaemonOptions;
use serde_json::Value;
use std::fs::File;
use std::os::fd::OwnedFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

/// Version of the first line a host sends before speaking the wire protocol.
pub const HANDSHAKE_VERSION: u64 = 1;

const MAX_HANDSHAKE_BYTES: u64 = 256 * 1024;

const HOST_EXITED: &str = "the agent's host exited before it was ready";

/// What a host announces before it registers its agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Handshake {
    /// Template of the agent to chat with.
    pub template_id: String,
    /// The user to open the agent for, when the host names one.
    pub session: Option<String>,
    /// `borrild` flags for the in-process daemon, such as `--db` and sandbox limits.
    pub daemon_args: Vec<String>,
}

/// Parses the handshake line.
///
/// # Errors
///
/// Returns the host's own error, or a description of a malformed line.
pub fn parse_handshake(line: &str) -> Result<Handshake, String> {
    let value: Value =
        serde_json::from_str(line.trim()).map_err(|e| format!("bad handshake from host: {e}"))?;
    if let Some(error) = value.get("error").and_then(Value::as_str) {
        return Err(error.to_string());
    }
    if value.get("borril_cli").and_then(Value::as_u64) != Some(HANDSHAKE_VERSION) {
        return Err(format!(
            "the agent's SDK speaks a different handshake than borril {}; upgrade the SDK, or \
                 this borril with `borril upgrade`; in a Python project, `uv run borril` runs \
                 the one that came with its SDK",
            env!("CARGO_PKG_VERSION")
        ));
    }
    let template_id = value
        .get("template_id")
        .and_then(Value::as_str)
        .ok_or("the host named no template")?
        .to_string();
    let session = value
        .get("session")
        .and_then(Value::as_str)
        .map(str::to_string);
    let daemon_args = value
        .get("daemon_args")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    Ok(Handshake {
        template_id,
        session,
        daemon_args,
    })
}

fn daemon_options(args: Vec<String>) -> Result<DaemonOptions, String> {
    let mut opts = DaemonOptions::parse(args)?.ok_or("the host asked for --help")?;
    if opts.socket_path.is_some() {
        return Err("the host asked for a socket; the terminal runs the daemon itself".into());
    }
    opts.stdio = false;
    opts.parent_pid = None;
    Ok(opts)
}

async fn wait_registered(
    runtime: &BorrilRuntime,
    template_id: &str,
    gone: &CancellationToken,
) -> bool {
    tokio::select! {
        () = gone.cancelled() => false,
        _ = runtime.wait_template_registered(template_id) => true,
    }
}

/// How [`serve_host`] opens the host's agent.
#[derive(Clone, Debug, Default)]
pub struct Opening {
    /// Whose agent to open, instead of the user's the handshake names, else the login name's.
    pub who: Option<Who>,
    /// Fails at once when another process holds the database, instead of attaching to it.
    pub alone: bool,
    /// The provider keys of the shell, for provider-soup alone.
    pub keys: ShellKeys,
}

/// Serves one host over a byte stream: reads its handshake, starts the daemon in this
/// process, then speaks the wire protocol with it until either side ends.
///
/// `ready` resolves once the host's template is registered. `closed` is cancelled when
/// the host disconnects; cancelling `shutdown` disconnects it. What the start has to say goes
/// to `output`, because the interface may be drawing on the terminal already.
pub async fn serve_host<R, W>(
    reader: R,
    writer: W,
    Opening { who, alone, keys }: Opening,
    output: mpsc::UnboundedSender<String>,
    shutdown: CancellationToken,
    ready: oneshot::Sender<Result<Ready, String>>,
    closed: CancellationToken,
) where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let mut reader = BufReader::new(reader);
    let mut line = String::new();
    let read = (&mut reader)
        .take(MAX_HANDSHAKE_BYTES)
        .read_line(&mut line)
        .await;
    let handshake = match read {
        Ok(0) | Err(_) => Err(HOST_EXITED.to_string()),
        Ok(_) => parse_handshake(&line),
    };
    let handshake = match handshake {
        Ok(h) => h,
        Err(e) => {
            let _ = ready.send(Err(e));
            closed.cancel();
            return;
        }
    };
    let who = match who {
        Some(who) => Ok(who),
        None => match handshake.session.clone() {
            Some(user) => Ok(Who {
                user,
                source: "agent.repl(session=...)".into(),
                writable: true,
                foreign: false,
            }),
            None => resolve(None, false, false, login_name(|n| std::env::var(n).ok())),
        },
    };
    let who = match who {
        Ok(w) => w,
        Err(e) => {
            let _ = ready.send(Err(e));
            closed.cancel();
            return;
        }
    };
    let label = terminal_label(&who.user);
    let initial = match daemon_options(handshake.daemon_args.clone()) {
        Ok(o) => o,
        Err(e) => {
            let _ = ready.send(Err(e));
            closed.cancel();
            return;
        }
    };
    let db = initial.db.clone();
    drop(initial);
    let daemon_args = handshake.daemon_args.clone();
    let open = || {
        let args = daemon_args.clone();
        let read_only = !who.writable;
        let output = output.clone();
        let keys = keys.clone();
        async move {
            let opts = daemon_options(args).map_err(Box::<dyn std::error::Error>::from)?;
            if read_only {
                crate::connect::launch_read_only(opts).await
            } else {
                let report = |line| drop(output.send(line));
                crate::connect::launch_with_store(opts, &keys, report).await
            }
        }
    };
    let opened = if alone {
        let opened = open().await.map_err(|e| {
            let held = e.downcast_ref::<borrild::DatabaseHeld>().is_some();
            (held, e.to_string())
        });
        match opened {
            Ok(launched) => Ok(Opened::Owner(launched)),
            Err((true, _)) => {
                let db = db.as_deref().unwrap_or_default();
                Err(OpenFailure::Held(held_by_another(db).await))
            }
            Err((false, e)) => Err(OpenFailure::Failed(e)),
        }
    } else {
        open_or_attach_opt(db.as_deref(), !who.writable, &label, open).await
    };
    let launched = match opened {
        Ok(Opened::Attached(remote)) => {
            drop((reader, writer));
            return attached(remote, handshake.template_id, db, who, ready, closed).await;
        }
        Ok(Opened::Owner(launched)) => launched,
        Err(OpenFailure::Held(e)) => {
            let _ = ready.send(Err(e));
            closed.cancel();
            return;
        }
        Err(OpenFailure::Failed(e)) => {
            let _ = ready.send(Err(format!("could not start the runtime: {e}")));
            closed.cancel();
            return;
        }
    };
    let runtime = launched.runtime.clone();
    let db = crate::input_history::display_db(&launched.db.to_string());
    let serving = tokio::spawn(borrild::run_stdio_streams(
        launched.runtime.clone(),
        reader,
        writer,
        launched.config.clone(),
        shutdown.clone(),
    ));
    let gone = CancellationToken::new();
    let watcher = {
        let gone = gone.clone();
        let closed = closed.clone();
        tokio::spawn(async move {
            let result = serving.await;
            closed.cancel();
            gone.cancel();
            result
        })
    };
    if wait_registered(&runtime, &handshake.template_id, &gone).await {
        let _ = ready.send(Ok(Ready {
            backend: Backend::Local(runtime),
            clients: launched.config.attached_clients.clone(),
            template_id: handshake.template_id,
            who,
            db,
        }));
    } else {
        let _ = ready.send(Err(
            "the agent's host disconnected before it registered the agent".to_string(),
        ));
    }
    let _ = watcher.await;
    if launched.temporary_sandbox {
        let _ = std::fs::remove_dir_all(&launched.sandbox_root);
    }
    if let Some(dir) = &launched.temporary_checkpoints {
        let _ = std::fs::remove_dir_all(dir);
    }
    drop(launched.store);
}

async fn attached(
    remote: Arc<Remote>,
    template_id: String,
    db: Option<String>,
    who: Who,
    ready: oneshot::Sender<Result<Ready, String>>,
    closed: CancellationToken,
) {
    let db = db.unwrap_or_default();
    let shown = crate::input_history::display_db(&db);
    if let Err(e) = check_attached(&remote, &template_id, &shown).await {
        let _ = ready.send(Err(e));
        closed.cancel();
        return;
    }
    let _ = ready.send(Ok(Ready {
        backend: Backend::Remote(remote.clone()),
        clients: Default::default(),
        template_id,
        who,
        db: shown,
    }));
    remote.gone().cancelled().await;
    closed.cancel();
}

/// The language of an agent file, which decides the program that hosts it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Language {
    /// `.py`, hosted by the Python SDK.
    Python,
    /// `.ts`, `.mts`, `.js`, `.mjs` and `.cjs`, hosted by Node.js and the TypeScript SDK.
    JavaScript,
}

impl Language {
    fn of(path: &str) -> Option<Self> {
        match Path::new(path).extension()?.to_str()? {
            "py" => Some(Self::Python),
            "ts" | "mts" | "js" | "mjs" | "cjs" => Some(Self::JavaScript),
            _ => None,
        }
    }
}

/// Splits `FILE` or `FILE:NAME` into the file and its language; `None` when it names no
/// Python, TypeScript or JavaScript file.
pub fn agent_source(raw: &str) -> Option<(PathBuf, Language)> {
    if let Some((path, name)) = raw.rsplit_once(':')
        && !name.contains('/')
        && let Some(language) = Language::of(path)
    {
        return Some((PathBuf::from(path), language));
    }
    Language::of(raw).map(|language| (PathBuf::from(raw), language))
}

/// The program that loads agent files of one language.
#[derive(Clone, Debug)]
pub struct Interpreter {
    /// The language it runs.
    pub language: Language,
    /// The program, as a path or a name to look up on `PATH`.
    pub program: PathBuf,
}

impl Interpreter {
    /// Finds the program that runs `file`, preferring the `--python` or `--node` flag.
    pub fn find(
        language: Language,
        file: &Path,
        python: Option<&Path>,
        node: Option<&Path>,
    ) -> Self {
        let program = match language {
            Language::Python => find_python(python, file),
            Language::JavaScript => find_node(node),
        };
        Self { language, program }
    }
}

/// A process that loads the user's agent file and serves its tools.
pub struct AgentHost {
    child: Child,
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

/// What `borril repl FILE` passes to the process that hosts the agent.
#[derive(Clone, Debug)]
pub struct HostTarget {
    /// What runs the file.
    pub interpreter: Interpreter,
    /// The agent file, or `FILE:NAME`.
    pub target: String,
    /// Name of the Agent variable in the file.
    pub agent: Option<String>,
    /// Model override as `provider/model`.
    pub model: Option<String>,
    /// Database override.
    pub db: Option<String>,
    /// Database to use when neither the agent nor `db` names one.
    pub default_db: Option<String>,
    /// The user whose agent to open.
    pub who: Option<Who>,
}

/// Finds the Python interpreter: `--python`, then `BORRIL_PYTHON`, then the active
/// virtual environment, then the `.venv` of the project that holds `start`, then `python3`
/// on `PATH`.
pub fn find_python(flag: Option<&Path>, start: &Path) -> PathBuf {
    if let Some(p) = flag {
        return p.to_path_buf();
    }
    if let Some(p) = std::env::var_os("BORRIL_PYTHON").filter(|p| !p.is_empty()) {
        return PathBuf::from(p);
    }
    if let Some(venv) = std::env::var_os("VIRTUAL_ENV").filter(|p| !p.is_empty()) {
        let candidate = PathBuf::from(venv).join("bin").join("python");
        if candidate.is_file() {
            return candidate;
        }
    }
    project_python(start).unwrap_or_else(|| PathBuf::from("python3"))
}

fn project_python(start: &Path) -> Option<PathBuf> {
    let start = std::path::absolute(start).ok()?;
    let owner = start.metadata().ok()?.uid();
    for dir in start.ancestors() {
        let venv = dir.join(".venv");
        let python = venv.join("bin").join("python");
        if python.is_file() && venv.metadata().is_ok_and(|m| m.uid() == owner) {
            return Some(python);
        }
        if dir.join("pyproject.toml").is_file() {
            return None;
        }
    }
    None
}

/// Finds Node.js: `--node`, then `BORRIL_NODE`, then `node` on `PATH`.
pub fn find_node(flag: Option<&Path>) -> PathBuf {
    flag.map(Path::to_path_buf)
        .or_else(|| {
            std::env::var_os("BORRIL_NODE")
                .filter(|p| !p.is_empty())
                .map(PathBuf::from)
        })
        .unwrap_or_else(|| PathBuf::from("node"))
}

fn point_at_sibling_daemon(command: &mut Command) {
    if std::env::var_os("BORRILD_BIN").is_some() {
        return;
    }
    let Ok(me) = std::env::current_exe() else {
        return;
    };
    let daemon = me.with_file_name("borrild");
    if daemon.is_file() {
        command
            .env("BORRILD_BIN", &daemon)
            .env("BORRIL_CLI_BORRILD", &daemon);
    }
}

fn apply_target_args(command: &mut Command, target: &HostTarget) {
    for (flag, value) in [
        ("--agent", &target.agent),
        ("--model", &target.model),
        ("--db", &target.db),
        ("--default-db", &target.default_db),
        ("--session", &target.who.as_ref().map(|w| w.user.clone())),
    ] {
        if let Some(v) = value {
            command.arg(flag).arg(v);
        }
    }
}

const MIN_NODE: (u32, u32) = (22, 18);

const NODE_PROBE: &str = r#"
const { realpathSync, statSync } = require("fs");
const out = { version: process.versions.node };
try {
  const from = realpathSync(process.argv[1]);
  const base = statSync(from).isDirectory() ? from + "/" : from;
  out.host = require("module").createRequire(base).resolve("borril/clihost");
} catch (error) {
  out.code = error.code;
}
console.log(JSON.stringify(out));
"#;

const NODE_PROTOCOL: &str = r#"
import(require("url").pathToFileURL(process.argv[2]).href).then((host) =>
  console.log(host.PROTOCOL_VERSION));
"#;

/// What Node.js found for an agent file or a project directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeSdk {
    /// The version of Node.js.
    pub version: String,
    /// The TypeScript SDK's host script, or why there is none.
    pub host: Result<PathBuf, String>,
}

impl NodeSdk {
    fn parse(node: &Path, from: &Path, text: &str) -> Result<Self, String> {
        let value: Value = serde_json::from_str(text.trim())
            .map_err(|_| format!("{} is not a working Node.js", node.display()))?;
        let version = value
            .get("version")
            .and_then(Value::as_str)
            .ok_or_else(|| format!("{} is not a working Node.js", node.display()))?;
        let host = match value.get("host").and_then(Value::as_str) {
            Some(host) => Ok(PathBuf::from(host)),
            None if value.get("code").and_then(Value::as_str)
                == Some("ERR_PACKAGE_PATH_NOT_EXPORTED") =>
            {
                Err(format!(
                    "the borril npm package installed for {} cannot host agents for this \
                     command; upgrade it with `npm install borril@latest`",
                    from.display()
                ))
            }
            None => Err(format!(
                "the borril npm package is not installed for {}; run `npm install borril` in \
                 that project (`borril doctor` checks the setup)",
                from.display()
            )),
        };
        Ok(Self {
            version: version.to_string(),
            host,
        })
    }

    /// Checks that this Node.js is new enough to run agent files.
    ///
    /// # Errors
    ///
    /// Returns a message naming `node` and both versions.
    pub fn check_version(&self, node: &Path) -> Result<(), String> {
        let mut parts = self.version.split('.').map(str::parse::<u32>);
        if let (Some(Ok(major)), Some(Ok(minor))) = (parts.next(), parts.next())
            && (major, minor) >= MIN_NODE
        {
            return Ok(());
        }
        Err(format!(
            "{} is Node.js {}, and agents in .ts and .js files need {}.{} or later; upgrade it, \
             or pick another with --node or BORRIL_NODE",
            node.display(),
            self.version,
            MIN_NODE.0,
            MIN_NODE.1
        ))
    }
}

/// Asks Node.js for its version and for the TypeScript SDK that `from`, an agent file or a
/// directory, would import.
///
/// # Errors
///
/// Returns a message naming `node` when it cannot be started.
pub async fn probe_node(node: &Path, from: &Path) -> Result<NodeSdk, String> {
    let out = Command::new(node)
        .args(["-e", NODE_PROBE, "--"])
        .arg(from)
        .stdin(Stdio::null())
        .output()
        .await
        .map_err(|e| {
            format!(
                "cannot start {}: {e}; agents in .ts and .js files need Node.js {}.{} or later, \
                 on PATH or named with --node or BORRIL_NODE",
                node.display(),
                MIN_NODE.0,
                MIN_NODE.1
            )
        })?;
    NodeSdk::parse(node, from, &String::from_utf8_lossy(&out.stdout))
}

/// Asks the TypeScript SDK whose host script is `host` which protocol version it speaks;
/// `None` when it cannot be loaded.
pub async fn node_sdk_protocol(node: &Path, host: &Path) -> Option<String> {
    let out = Command::new(node)
        .args(["-e", NODE_PROTOCOL, "--", "borril"])
        .arg(host)
        .stdin(Stdio::null())
        .output()
        .await
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !text.is_empty()).then_some(text)
}

async fn host_command(
    interpreter: &Interpreter,
    target: &str,
    check: bool,
) -> Result<Command, String> {
    let program = &interpreter.program;
    let mut command = Command::new(program);
    match interpreter.language {
        Language::Python => {
            if check {
                check_python_sdk(program).await?;
            }
            command
                .args(["-m", "borril._clihost"])
                .env("PYTHONUNBUFFERED", "1")
                .env("BORRIL_REPL", "python");
        }
        Language::JavaScript => {
            let file = agent_source(target).map_or_else(|| PathBuf::from(target), |(file, _)| file);
            let sdk = probe_node(program, &file).await?;
            sdk.check_version(program)?;
            command
                .arg("--disable-warning=ExperimentalWarning")
                .arg(sdk.host?)
                .env("BORRIL_REPL", "line");
        }
    }
    point_at_sibling_daemon(&mut command);
    Ok(command)
}

/// Checks that `python` can import the Python SDK that hosts `.py` agents.
///
/// # Errors
///
/// Returns a message naming the interpreter when it cannot be started or cannot import
/// `borril`.
pub async fn check_python_sdk(python: &Path) -> Result<(), String> {
    let out = Command::new(python)
        .args(["-c", "import borril._clihost"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .await
        .map_err(|e| format!("cannot start {}: {e}", python.display()))?;
    if out.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&out.stderr);
    if stderr.contains("No module named 'borril") || stderr.contains("No module named \"borril") {
        return Err(format!(
            "{} cannot import the borril Python SDK; run `uv add borril` in the agent's \
             project, or pick another interpreter with --python or BORRIL_PYTHON",
            python.display()
        ));
    }
    let detail = stderr
        .lines()
        .rev()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("the SDK import failed");
    Err(format!(
        "{} cannot import the borril Python SDK: {detail}",
        python.display()
    ))
}

/// Names the missing SDK as the reason a Python host exited before it said anything.
async fn explain_exit<T>(
    interpreter: &Interpreter,
    result: Result<T, String>,
) -> Result<T, String> {
    match result {
        Err(e) if e == HOST_EXITED && interpreter.language == Language::Python => {
            check_python_sdk(&interpreter.program).await?;
            Err(e)
        }
        result => result,
    }
}

fn cannot_start(interpreter: &Interpreter, error: &std::io::Error) -> String {
    format!("cannot start {}: {error}", interpreter.program.display())
}

/// Runs the SDK's line-by-line REPL with this process's terminal, for input that is not a
/// terminal, and returns its exit code.
///
/// # Errors
///
/// Returns a message if the interpreter cannot be started or has no SDK.
pub async fn line_repl(target: &HostTarget, extra: &[&str]) -> Result<i32, String> {
    let mut command = host_command(&target.interpreter, &target.target, true).await?;
    command.arg("--line-repl").arg(&target.target);
    apply_target_args(&mut command, target);
    command.args(extra);
    let status = command
        .status()
        .await
        .map_err(|e| cannot_start(&target.interpreter, &e))?;
    Ok(status.code().unwrap_or(1))
}

/// Asks the SDK which template and database the agent in `target` uses.
///
/// Returns the template and the database, `None` when the agent connects to a running
/// daemon.
///
/// # Errors
///
/// Returns the reason the file cannot be loaded or the interpreter cannot run.
pub async fn describe(
    interpreter: &Interpreter,
    target: &str,
    db: Option<&str>,
    default_db: &str,
) -> Result<(String, Option<String>), String> {
    let mut command = host_command(interpreter, target, true).await?;
    command
        .args(["--describe", target])
        .args(["--default-db", default_db])
        .stdin(Stdio::null())
        .stderr(Stdio::inherit());
    if let Some(db) = db {
        command.args(["--db", db]);
    }
    let out = command
        .output()
        .await
        .map_err(|e| cannot_start(interpreter, &e))?;
    let text = String::from_utf8_lossy(&out.stdout);
    let value: Value = serde_json::from_str(text.trim()).map_err(|_| {
        format!(
            "{} could not describe {target}",
            interpreter.program.display()
        )
    })?;
    if let Some(error) = value.get("error").and_then(Value::as_str) {
        return Err(error.to_string());
    }
    let template = value
        .get("template_id")
        .and_then(Value::as_str)
        .ok_or("the agent's SDK named no template")?
        .to_string();
    let db = value.get("db").and_then(Value::as_str).map(str::to_string);
    Ok((template, db))
}

impl AgentHost {
    /// Starts the agent's host and returns it with the link the interface listens to.
    ///
    /// With `alone`, for a single turn, a Python without the SDK and a database another process
    /// holds are errors at once. Without it, starting is quicker, a missing SDK is reported
    /// through the link, and the link leads to the process that holds the database.
    ///
    /// # Errors
    ///
    /// Returns a message if the interpreter cannot be started, or if Node.js is too old or
    /// finds no SDK for the file.
    pub async fn spawn(
        target: &HostTarget,
        alone: bool,
        keys: &ShellKeys,
    ) -> Result<(Self, HostLink), String> {
        let mut command = host_command(&target.interpreter, &target.target, alone).await?;
        command
            .arg(&target.target)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if !alone {
            command.process_group(0);
        }
        apply_target_args(&mut command, target);
        if target.who.as_ref().is_some_and(|who| !who.writable) {
            command.arg("--read-only");
        }
        let mut child = command
            .spawn()
            .map_err(|e| cannot_start(&target.interpreter, &e))?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let (out_tx, output) = mpsc::unbounded_channel();
        let reports = out_tx.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let _ = out_tx.send(line);
            }
        });
        let (ready_tx, served) = oneshot::channel();
        let (explained, ready) = oneshot::channel();
        let interpreter = target.interpreter.clone();
        tokio::spawn(async move {
            if let Ok(result) = served.await {
                let _ = explained.send(explain_exit(&interpreter, result).await);
            }
        });
        let closed = CancellationToken::new();
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(serve_host(
            stdout,
            stdin,
            Opening {
                who: target.who.clone(),
                alone,
                keys: keys.clone(),
            },
            reports,
            shutdown.clone(),
            ready_tx,
            closed.clone(),
        ));
        Ok((
            Self {
                child,
                shutdown,
                task,
            },
            HostLink {
                ready,
                output,
                updates: tokio::sync::mpsc::unbounded_channel().1,
                closed,
            },
        ))
    }

    /// Disconnects the host, waits briefly for it to exit, then kills it.
    pub async fn stop(mut self) {
        self.shutdown.cancel();
        let _ = tokio::time::timeout(Duration::from_secs(5), &mut self.task).await;
        if tokio::time::timeout(Duration::from_secs(2), self.child.wait())
            .await
            .is_err()
        {
            let _ = self.child.kill().await;
        }
    }
}

type WireReader = Box<dyn AsyncRead + Unpin + Send>;
type WireWriter = Box<dyn AsyncWrite + Unpin + Send>;

fn adopt_socket(fd: i32) -> std::io::Result<Result<tokio::net::UnixStream, OwnedFd>> {
    let file = File::from(borrild::sys::adopt_inherited_fd(fd)?);
    if !file.metadata()?.file_type().is_socket() {
        return Ok(Err(file.into()));
    }
    let stream = std::os::unix::net::UnixStream::from(OwnedFd::from(file));
    stream.set_nonblocking(true)?;
    tokio::net::UnixStream::from_std(stream).map(Ok)
}

fn wire_reader(fd: i32) -> std::io::Result<WireReader> {
    Ok(match adopt_socket(fd)? {
        Ok(stream) => Box::new(stream),
        Err(pipe) => Box::new(tokio::net::unix::pipe::Receiver::from_owned_fd(pipe)?),
    })
}

fn wire_writer(fd: i32) -> std::io::Result<WireWriter> {
    Ok(match adopt_socket(fd)? {
        Ok(stream) => Box::new(stream),
        Err(pipe) => Box::new(tokio::net::unix::pipe::Sender::from_owned_fd(pipe)?),
    })
}

/// Serves a host that started this process and passed it two descriptors, each a pipe or,
/// as Node.js makes them, a Unix socket.
///
/// # Errors
///
/// Returns an error if either descriptor cannot be adopted.
pub fn attach(
    read_fd: i32,
    write_fd: i32,
    keys: &ShellKeys,
) -> std::io::Result<(HostLink, CancellationToken)> {
    if read_fd == write_fd {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "--wire-in and --wire-out must be different descriptors",
        ));
    }
    let reader = wire_reader(read_fd)?;
    let writer = wire_writer(write_fd)?;
    let (ready_tx, ready) = oneshot::channel();
    let closed = CancellationToken::new();
    let shutdown = CancellationToken::new();
    let (reports, output) = mpsc::unbounded_channel();
    tokio::spawn(serve_host(
        reader,
        writer,
        Opening {
            keys: keys.clone(),
            ..Opening::default()
        },
        reports,
        shutdown.clone(),
        ready_tx,
        closed.clone(),
    ));
    Ok((
        HostLink {
            ready,
            output,
            updates: tokio::sync::mpsc::unbounded_channel().1,
            closed,
        },
        shutdown,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_project_environment_is_found_from_a_file_inside_it() {
        let dir = std::env::temp_dir().join(format!("borril-venv-{}", uuid::Uuid::new_v4()));
        let project = dir.join("shop");
        let file = project.join("agents").join("support.py");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "").unwrap();
        let outer = dir.join(".venv/bin/python");
        std::fs::create_dir_all(outer.parent().unwrap()).unwrap();
        std::fs::write(&outer, "").unwrap();
        assert_eq!(project_python(&file), Some(outer));

        std::fs::write(project.join("pyproject.toml"), "").unwrap();
        assert_eq!(project_python(&file), None);

        let own = project.join(".venv/bin/python");
        std::fs::create_dir_all(own.parent().unwrap()).unwrap();
        std::fs::write(&own, "").unwrap();
        assert_eq!(project_python(&file), Some(own.clone()));
        assert_eq!(project_python(&project), Some(own));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn agent_files_name_their_language_and_may_name_a_variable() {
        use Language::{JavaScript, Python};
        for (raw, file, language) in [
            ("agent.py", "agent.py", Python),
            ("dir/agent.py:bot", "dir/agent.py", Python),
            ("agent.ts", "agent.ts", JavaScript),
            ("agent.mts:default", "agent.mts", JavaScript),
            ("agent.js:bot", "agent.js", JavaScript),
            ("agent.mjs", "agent.mjs", JavaScript),
            ("agent.cjs:bot", "agent.cjs", JavaScript),
            (
                "runs/2026-12-20T10:00/a.ts",
                "runs/2026-12-20T10:00/a.ts",
                JavaScript,
            ),
            ("runs/x.py:1/a.ts:bot", "runs/x.py:1/a.ts", JavaScript),
        ] {
            let found = agent_source(raw);
            assert_eq!(found, Some((PathBuf::from(file), language)), "{raw}");
        }
        for raw in ["agent.json", "chat", "agent.tsx", "notes:bot", ".py"] {
            assert_eq!(agent_source(raw), None, "{raw}");
        }
    }

    #[test]
    fn node_problems_name_what_to_install() {
        let node = Path::new("/opt/node");
        let file = Path::new("/w/agent.ts");
        let parse = |text: &str| NodeSdk::parse(node, file, text);

        let sdk = parse(r#"{"version":"22.18.0","host":"/w/node_modules/borril/dist/clihost.js"}"#)
            .unwrap();
        assert_eq!(
            sdk.host.as_deref(),
            Ok(Path::new("/w/node_modules/borril/dist/clihost.js"))
        );
        sdk.check_version(node).unwrap();

        let missing = parse(r#"{"version":"24.1.0","code":"MODULE_NOT_FOUND"}"#).unwrap();
        missing.check_version(node).unwrap();
        let error = missing.host.unwrap_err();
        assert!(error.contains("npm install borril"), "{error}");
        assert!(error.contains("/w/agent.ts"), "{error}");
        let old = parse(r#"{"version":"24.1.0","code":"ERR_PACKAGE_PATH_NOT_EXPORTED"}"#).unwrap();
        assert!(old.host.unwrap_err().contains("borril@latest"));

        for version in ["22.17.1", "18.20.4", "odd"] {
            let sdk = parse(&format!(r#"{{"version":"{version}"}}"#)).unwrap();
            let error = sdk.check_version(node).unwrap_err();
            for part in ["/opt/node", version, "22.18", "--node"] {
                assert!(error.contains(part), "{error}");
            }
        }
        assert!(parse("").unwrap_err().contains("/opt/node"));
    }

    #[tokio::test]
    async fn a_python_host_that_exits_at_once_is_explained_by_its_missing_sdk() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("borril-no-sdk-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("script");
        std::fs::write(
            &script,
            "#!/bin/sh\necho \"ModuleNotFoundError: No module named 'borril'\" >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let program = dir.join("python");
        let copied = std::process::Command::new("cp")
            .args([&script, &program])
            .status()
            .unwrap();
        assert!(copied.success());
        let python = Interpreter {
            language: Language::Python,
            program,
        };
        let exited = || Err::<(), _>(HOST_EXITED.to_string());
        let error = explain_exit(&python, exited()).await.unwrap_err();
        assert!(error.contains("uv add borril"), "{error}");
        let other = explain_exit(&python, Err::<(), _>("no Agent in a.py".into())).await;
        assert_eq!(other.unwrap_err(), "no Agent in a.py");
        let node = Interpreter {
            language: Language::JavaScript,
            ..python
        };
        assert_eq!(explain_exit(&node, exited()).await, exited());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn a_missing_node_is_reported_with_the_version_it_needs() {
        let error = probe_node(Path::new("/nonexistent/node"), Path::new("agent.ts"))
            .await
            .unwrap_err();
        for part in ["/nonexistent/node", "22.18", "BORRIL_NODE"] {
            assert!(error.contains(part), "{error}");
        }
    }

    #[tokio::test]
    async fn the_wire_runs_over_pipes_and_over_sockets() {
        use std::os::fd::IntoRawFd;
        use tokio::io::AsyncWriteExt;
        let (read, write) = std::io::pipe().unwrap();
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        for (read, write) in [
            (
                OwnedFd::from(read).into_raw_fd(),
                OwnedFd::from(write).into_raw_fd(),
            ),
            (ours.into_raw_fd(), theirs.into_raw_fd()),
        ] {
            let mut reader = wire_reader(read).unwrap();
            let mut writer = wire_writer(write).unwrap();
            writer.write_all(b"frame").await.unwrap();
            drop(writer);
            let mut text = String::new();
            reader.read_to_string(&mut text).await.unwrap();
            assert_eq!(text, "frame");
        }
        assert!(attach(7, 7, &ShellKeys::default()).is_err());
    }

    #[test]
    fn the_handshake_names_the_template_and_daemon_flags() {
        let h = parse_handshake(
            r#"{"borril_cli": 1, "template_id": "agent", "session": "u1", "daemon_args": ["--db", ":memory:"]}"#,
        )
        .unwrap();
        assert_eq!(h.template_id, "agent");
        assert_eq!(h.session.as_deref(), Some("u1"));
        assert_eq!(h.daemon_args, ["--db", ":memory:"]);
        assert_eq!(
            parse_handshake(r#"{"error": "no Agent in agent.py"}"#).unwrap_err(),
            "no Agent in agent.py"
        );
        assert!(parse_handshake(r#"{"borril_cli": 2, "template_id": "a"}"#).is_err());
        assert!(daemon_options(vec!["--socket".into(), "/tmp/x".into()]).is_err());
        assert!(daemon_options(vec!["--bogus".into()]).is_err());
    }
}
