use crate::identity::{Who, login_name, resolve};
use crate::link::{
    Backend, OpenFailure, Opened, Remote, check_attached, open_or_attach_opt, terminal_label,
};
use crate::ui::{HostLink, Ready};
use borril_runtime::BorrilRuntime;
use borrild::launch::DaemonOptions;
use serde_json::Value;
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

/// What a Python host announces before it registers its agent.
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
            "the Python SDK speaks a different handshake than borril {}; run the borril \
                 that came with the project's SDK with `uv run borril`, or upgrade this one \
                 with `borril upgrade`",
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

/// Serves one host over a byte stream: reads its handshake, starts the daemon in this
/// process, then speaks the wire protocol with it until either side ends.
///
/// `ready` resolves once the host's template is registered. `closed` is cancelled when
/// the host disconnects; cancelling `shutdown` disconnects it. The agent opens for `who`,
/// else for the user the handshake names, else for the login name. What the start has to say
/// goes to `output`, because the interface may be drawing on the terminal already.
pub async fn serve_host<R, W>(
    reader: R,
    writer: W,
    who: Option<Who>,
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
        Ok(0) | Err(_) => Err("the agent's host exited before it was ready".to_string()),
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
    let opened = open_or_attach_opt(db.as_deref(), !who.writable, &label, || {
        let args = daemon_args.clone();
        let read_only = !who.writable;
        let output = output.clone();
        async move {
            let opts = daemon_options(args).map_err(Box::<dyn std::error::Error>::from)?;
            if read_only {
                crate::connect::launch_read_only(opts).await
            } else {
                let report = |line| drop(output.send(line));
                crate::connect::launch_with_store(opts, report).await
            }
        }
    })
    .await;
    let launched = match opened {
        Ok(Opened::Attached(remote)) => {
            drop((reader, writer));
            return attached(remote, handshake.template_id, db, who, ready, closed).await;
        }
        Ok(Opened::Owner(launched)) => launched,
        Err(OpenFailure::Held(e)) => {
            let _ = ready.send(Err(format!(
                "{e}, and that process does not answer on its attach socket"
            )));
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
        template_id,
        who,
        db: shown,
    }));
    remote.gone().cancelled().await;
    closed.cancel();
}

/// A Python process that loads the user's agent file and serves its tools.
pub struct PythonHost {
    child: Child,
    shutdown: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

/// What `borril repl FILE` passes to the Python host.
#[derive(Clone, Debug, Default)]
pub struct PythonTarget {
    /// The Python interpreter.
    pub python: PathBuf,
    /// `file.py` or `file.py:agent`.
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
/// virtual environment, then `python3` on `PATH`.
pub fn find_python(flag: Option<&Path>) -> PathBuf {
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
    PathBuf::from("python3")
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

fn apply_target_args(command: &mut Command, target: &PythonTarget) {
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
    point_at_sibling_daemon(command);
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
            "{} cannot import the borril Python SDK; install it for that interpreter, or pick \
             one with --python or BORRIL_PYTHON (`borril doctor` checks the setup)",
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

/// Runs the Python SDK's line-by-line REPL with this process's terminal, for input
/// that is not a terminal, and returns its exit code.
///
/// # Errors
///
/// Returns an error if the interpreter cannot be started.
pub async fn python_line_repl(target: &PythonTarget, extra: &[&str]) -> std::io::Result<i32> {
    let mut command = Command::new(&target.python);
    command
        .arg("-m")
        .arg("borril._clihost")
        .arg("--line-repl")
        .arg(&target.target)
        .env("BORRIL_REPL", "python");
    apply_target_args(&mut command, target);
    command.args(extra);
    let status = command.status().await?;
    Ok(status.code().unwrap_or(1))
}

/// Asks Python which template and database the agent in `target` uses.
///
/// Returns the template and the database, `None` when the agent connects to a running
/// daemon.
///
/// # Errors
///
/// Returns the reason the file cannot be loaded or Python cannot run.
pub async fn describe(
    python: &Path,
    target: &str,
    db: Option<&str>,
    default_db: &str,
) -> Result<(String, Option<String>), String> {
    check_python_sdk(python).await?;
    let mut command = Command::new(python);
    command
        .args(["-m", "borril._clihost", "--describe", target])
        .args(["--default-db", default_db])
        .stdin(Stdio::null())
        .stderr(Stdio::inherit());
    if let Some(db) = db {
        command.args(["--db", db]);
    }
    point_at_sibling_daemon(&mut command);
    let out = command
        .output()
        .await
        .map_err(|e| format!("cannot start {}: {e}", python.display()))?;
    let text = String::from_utf8_lossy(&out.stdout);
    let value: Value = serde_json::from_str(text.trim())
        .map_err(|_| format!("{} could not describe {target}", python.display()))?;
    if let Some(error) = value.get("error").and_then(Value::as_str) {
        return Err(error.to_string());
    }
    let template = value
        .get("template_id")
        .and_then(Value::as_str)
        .ok_or("the Python SDK named no template")?
        .to_string();
    let db = value.get("db").and_then(Value::as_str).map(str::to_string);
    Ok((template, db))
}

impl PythonHost {
    /// Starts the Python host and returns it with the link the interface listens to.
    ///
    /// # Errors
    ///
    /// Returns an error if the interpreter cannot be started.
    pub fn spawn(target: &PythonTarget) -> std::io::Result<(Self, HostLink)> {
        let mut command = Command::new(&target.python);
        command
            .arg("-m")
            .arg("borril._clihost")
            .arg(&target.target)
            .env("PYTHONUNBUFFERED", "1")
            .env("BORRIL_REPL", "python")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        apply_target_args(&mut command, target);
        if target.who.as_ref().is_some_and(|who| !who.writable) {
            command.arg("--read-only");
        }
        let mut child = command.spawn()?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");
        let (out_tx, output) = mpsc::unbounded_channel();
        let reports = out_tx.clone();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                if out_tx.send(line).is_err() {
                    break;
                }
            }
        });
        let (ready_tx, ready) = oneshot::channel();
        let closed = CancellationToken::new();
        let shutdown = CancellationToken::new();
        let task = tokio::spawn(serve_host(
            stdout,
            stdin,
            target.who.clone(),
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

/// Serves a Python host that started this process and passed it two pipes.
///
/// # Errors
///
/// Returns an error if either descriptor cannot be adopted.
pub fn attach(read_fd: i32, write_fd: i32) -> std::io::Result<(HostLink, CancellationToken)> {
    if read_fd == write_fd {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "--wire-in and --wire-out must be different descriptors",
        ));
    }
    let reader = tokio::net::unix::pipe::Receiver::from_owned_fd(
        borrild::sys::adopt_inherited_fd(read_fd)?,
    )?;
    let writer =
        tokio::net::unix::pipe::Sender::from_owned_fd(borrild::sys::adopt_inherited_fd(write_fd)?)?;
    let (ready_tx, ready) = oneshot::channel();
    let closed = CancellationToken::new();
    let shutdown = CancellationToken::new();
    let (reports, output) = mpsc::unbounded_channel();
    tokio::spawn(serve_host(
        reader,
        writer,
        None,
        reports,
        shutdown.clone(),
        ready_tx,
        closed.clone(),
    ));
    Ok((
        HostLink {
            ready,
            output,
            closed,
        },
        shutdown,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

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
