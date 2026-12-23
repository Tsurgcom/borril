//! Agents that go on running after their terminal leaves, and what finds and stops them.
//!
//! An interactive `borril` is two processes: a small one the shell waits for, and the one that
//! runs the agent and draws the interface. Detaching ends the first and takes the second off
//! the terminal, so a running turn is never interrupted. Every process that runs an agent also
//! describes itself in a file beside its attach socket, which is how the others are listed.

use crate::link::Remote;
use crate::sanitize::clean_line;
use crate::shell_keys::{Receiver, ShellKeys};
use crate::terminal::Untouched;
use borril_runtime::{BorrilRuntime, InstanceInspection};
use borrild::attach::AttachedClients;
use borrild::sys::{self, ProcessSignal};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::ffi::OsString;
use std::io::Write;
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio_util::sync::CancellationToken;

/// Names the descriptor through which the interface tells the process the shell waits for
/// that it detached.
pub const SHELL_FD_ENV: &str = "BORRIL_SHELL_FD";

const DETACHED: u8 = b'd';
const POLL: Duration = Duration::from_millis(500);
const REACH_PATIENCE: Duration = Duration::from_secs(2);
const STOP_PATIENCE: Duration = Duration::from_secs(15);

/// Runs `borril` with `args`, in `cwd` when given, in a second process that can leave the
/// terminal, and waits until it ends or detaches. Returns the exit code to pass on, or
/// `None` when the caller should run the command itself because no second process could be
/// started.
///
/// Signals that ask the first process to stop are passed on, and the second acts on them.
pub fn run_detachable(args: &[OsString], cwd: Option<&Path>, keys: &ShellKeys) -> Option<u8> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?;
    runtime.block_on(watch_detachable(args, cwd, keys))
}

async fn watch_detachable(args: &[OsString], cwd: Option<&Path>, keys: &ShellKeys) -> Option<u8> {
    use std::os::unix::process::ExitStatusExt;
    use tokio::io::AsyncReadExt;
    use tokio::signal::unix::{SignalKind, signal};
    let mut signals = [
        (SignalKind::interrupt(), ProcessSignal::Interrupt),
        (SignalKind::quit(), ProcessSignal::Quit),
        (SignalKind::hangup(), ProcessSignal::HangUp),
        (SignalKind::terminate(), ProcessSignal::Stop),
    ]
    .into_iter()
    .map(|(kind, passed_on)| Some((signal(kind).ok()?, passed_on)))
    .collect::<Option<Vec<_>>>()?;
    let mut asked_to_stop = std::pin::pin!(futures::future::poll_fn(move |cx| {
        signals
            .iter_mut()
            .find_map(|(signal, passed_on)| signal.poll_recv(cx).is_ready().then_some(*passed_on))
            .map_or(std::task::Poll::Pending, std::task::Poll::Ready)
    }));
    let terminal = Untouched::now();
    let (ours, theirs) = UnixStream::pair().ok()?;
    ours.set_nonblocking(true).ok()?;
    let mut ours = tokio::net::UnixStream::from_std(ours).ok()?;
    sys::pass_to_children(theirs.as_fd()).ok()?;
    let given = format!("{}:{}", theirs.as_raw_fd(), std::process::id());
    let program = std::env::args_os().next();
    let mut child = executables(std::env::current_exe())
        .into_iter()
        .find_map(|exe| {
            let mut command = std::process::Command::new(exe);
            if let Some(program) = &program {
                std::os::unix::process::CommandExt::arg0(&mut command, program);
            }
            command.args(args).env(SHELL_FD_ENV, &given);
            if let Some(cwd) = cwd {
                command.current_dir(cwd);
            }
            let held = keys.pass_to(&mut command, Receiver::Child);
            let child = tokio::process::Command::from(command).spawn().ok();
            drop(held);
            child
        })?;
    drop(theirs);
    let mut said = [0u8; 1];
    let heard = loop {
        tokio::select! {
            heard = ours.read(&mut said) => break heard,
            asked = &mut asked_to_stop => {
                if let Some(pid) = child.id().and_then(|pid| i32::try_from(pid).ok()) {
                    let _ = sys::signal_process(pid, asked);
                }
            }
        }
    };
    if matches!(heard, Ok(1)) && said[0] == DETACHED {
        return Some(0);
    }
    let status = child.wait().await.ok()?;
    if let Some(terminal) = terminal {
        terminal.restore();
    }
    let code = status
        .code()
        .unwrap_or_else(|| 128 + status.signal().unwrap_or(0));
    Some(u8::try_from(code).unwrap_or(1))
}

/// Where this program is, best first: a running program outlives its file when that is
/// replaced, as an upgrade does.
pub fn executables(current: std::io::Result<PathBuf>) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let this = Path::new("/proc/self/exe");
    if cfg!(target_os = "linux") && this.exists() {
        found.push(this.to_path_buf());
    }
    found.extend(current.ok());
    found
}

fn given_fd() -> Option<i32> {
    let given = std::env::var(SHELL_FD_ENV).ok()?;
    let (fd, parent) = given.split_once(':')?;
    (parent.parse() == Ok(sys::current_ppid())).then_some(())?;
    fd.parse().ok()
}

/// This process's hold on the terminal, when it can let go of it.
#[derive(Clone, Debug, Default)]
pub struct Terminal(Arc<Mutex<Option<UnixStream>>>);

impl Terminal {
    /// Takes the descriptor [`run_detachable`] passed down. A `borril` started by a program
    /// this one runs inherits the variable but is not that process's child, so it gets none.
    pub fn from_env() -> Self {
        let fd = given_fd().and_then(|fd| sys::adopt_inherited_fd(fd).ok());
        Self(Arc::new(Mutex::new(fd.map(|fd: OwnedFd| fd.into()))))
    }

    /// Whether [`run_detachable`] started this process.
    pub fn is_child() -> bool {
        given_fd().is_some()
    }

    /// Whether [`leave`](Self::leave) can work.
    pub fn can_leave(&self) -> bool {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_some()
    }

    /// Resolves when the process the shell waits for is gone while this one still has the
    /// terminal, which it then has to leave to the shell. Never resolves without one.
    pub async fn lost(&self) {
        use tokio::io::AsyncReadExt;
        let copy = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .and_then(|stream| stream.try_clone().ok())
            .filter(|stream| stream.set_nonblocking(true).is_ok())
            .and_then(|stream| tokio::net::UnixStream::from_std(stream).ok());
        match copy {
            Some(mut stream) => drop(stream.read(&mut [0u8; 1]).await),
            None => std::future::pending().await,
        }
    }

    /// Hands the terminal back to the shell and goes on without one.
    ///
    /// # Errors
    ///
    /// Returns an error when this process can't leave the terminal; it still has it then.
    pub fn leave(&self) -> std::io::Result<()> {
        let mut shell = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(stream) = shell.as_mut() else {
            return Err(std::io::Error::other(
                "this process can't leave its terminal",
            ));
        };
        sys::leave_terminal()?;
        let _ = stream.write_all(&[DETACHED]);
        *shell = None;
        Ok(())
    }
}

/// What a process that runs an agent says about itself.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    /// The process.
    pub pid: i32,
    /// Its agent.
    pub agent: String,
    /// Whose conversation the terminal that started it showed.
    pub user: String,
    /// The database it holds.
    pub db: String,
    /// The directory it was started in.
    pub cwd: PathBuf,
    /// The project it works in, when that is not the directory it was started in.
    #[serde(default)]
    pub project: Option<PathBuf>,
    /// Its command line, without the program.
    pub args: Vec<String>,
    /// When it started.
    pub started_at_ms: u64,
    /// When it left its terminal, or `None` while it has one.
    pub detached_at_ms: Option<u64>,
}

/// The file that describes the process serving `socket`.
fn record_path(socket: &Path) -> PathBuf {
    socket.with_extension("json")
}

/// This process's own description, removed when dropped.
#[derive(Debug)]
pub struct Announced {
    path: PathBuf,
    record: Record,
}

impl Announced {
    /// Describes this process, which works in `project`, to others for as long as the value
    /// lives.
    ///
    /// # Errors
    ///
    /// Returns an error when nothing answers on `socket`, so nobody could reach this process,
    /// or when the file beside it can't be written.
    pub fn new(
        socket: &Path,
        agent: &str,
        user: &str,
        db: &str,
        project: Option<&Path>,
    ) -> std::io::Result<Self> {
        UnixStream::connect(socket)?;
        let cwd = std::env::current_dir()?;
        let announced = Self {
            path: record_path(socket),
            record: Record {
                pid: i32::try_from(std::process::id()).unwrap_or_default(),
                agent: agent.into(),
                user: user.into(),
                db: db.into(),
                project: project.filter(|root| *root != cwd).map(Path::to_path_buf),
                cwd,
                args: std::env::args_os()
                    .skip(1)
                    .map(|arg| arg.to_string_lossy().into_owned())
                    .collect(),
                started_at_ms: borril_runtime::time::now_epoch_ms(),
                detached_at_ms: None,
            },
        };
        announced.write()?;
        Ok(announced)
    }

    /// Says that this process left its terminal.
    ///
    /// # Errors
    ///
    /// Returns an error when the file can't be written.
    pub fn detached(&mut self) -> std::io::Result<()> {
        self.record.detached_at_ms = Some(borril_runtime::time::now_epoch_ms());
        self.write()
    }

    fn write(&self) -> std::io::Result<()> {
        use std::os::unix::fs::OpenOptionsExt;
        let draft = self.path.with_extension(format!("{}.tmp", self.record.pid));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&draft)?;
        file.write_all(&serde_json::to_vec(&self.record)?)?;
        std::fs::rename(&draft, &self.path)
    }
}

impl Drop for Announced {
    fn drop(&mut self) {
        if read_record(&self.path).is_some_and(|r| r.pid == self.record.pid) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

fn read_record(path: &Path) -> Option<Record> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// A process that runs agents now.
#[derive(Debug)]
pub struct Running {
    /// Names it in `borril agents attach` and `borril agents stop`.
    pub id: String,
    /// The process that serves the socket.
    pub pid: i32,
    /// What it says about itself; `None` for an app or a `borrild`, which say nothing.
    pub record: Option<Record>,
    /// Its loaded or recently used agents, most recently active first.
    pub agents: Vec<InstanceInspection>,
}

impl Running {
    /// Whether a turn or a subagent runs in it.
    pub fn busy(&self) -> bool {
        self.agents.iter().any(is_busy)
    }

    fn current(&self) -> Option<&InstanceInspection> {
        match &self.record {
            Some(r) => self
                .agents
                .iter()
                .find(|a| a.template_id == r.agent && crate::agents::user_of(a) == r.user),
            None => self.agents.first(),
        }
    }

    /// Whether it left its terminal.
    pub fn is_detached(&self) -> bool {
        self.record
            .as_ref()
            .is_some_and(|r| r.detached_at_ms.is_some())
    }

    /// One word for what it does: `working`, `waiting` for an answer, or `idle`.
    pub fn state(&self) -> &'static str {
        if self.busy() {
            "working"
        } else if self
            .agents
            .iter()
            .any(|a| a.suspended_interaction.is_some())
        {
            "waiting"
        } else {
            "idle"
        }
    }

    /// Where it runs: in the background, in a terminal, or inside another program.
    pub fn place(&self) -> &'static str {
        match &self.record {
            None => "app",
            Some(r) if r.detached_at_ms.is_some() => "background",
            Some(_) => "terminal",
        }
    }
}

/// Whether a turn or a subagent of `agent` runs now.
pub fn is_busy(agent: &InstanceInspection) -> bool {
    (agent.active_turn.is_some() && agent.suspended_interaction.is_none())
        || agent.active_subagents > 0
        || agent.awaiting_judge.is_some()
}

/// Names the process that serves `socket`, as `borril agents running` shows it.
pub fn id_of(socket: &Path) -> Option<String> {
    let name = socket.file_stem()?.to_str()?.strip_prefix("attach-")?;
    Some(name.get(..6)?.to_string())
}

async fn reach(socket: PathBuf) -> Option<Running> {
    let id = id_of(&socket)?;
    let asked = async {
        let pid = borrild::attach::connect(&socket)
            .await
            .ok()?
            .peer_cred()
            .ok()?
            .pid()?;
        let remote = Remote::connect(&socket, true, "borril agents".into())
            .await
            .ok()?;
        let agents = remote.instances().await.unwrap_or_default();
        Some((pid, agents))
    };
    let (pid, agents) = tokio::time::timeout(REACH_PATIENCE, asked).await.ok()??;
    Some(Running {
        id,
        pid,
        record: read_record(&record_path(&socket)).filter(|r| r.pid == pid),
        agents,
    })
}

/// Every process of this user that runs agents and answers, the ones in the background first.
pub async fn running() -> Vec<Running> {
    running_in(&borrild::attach::default_dir()).await
}

/// The processes that serve an attach socket in `dir`.
pub async fn running_in(dir: &Path) -> Vec<Running> {
    let sockets: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|e| e == "sock"))
        .collect();
    let mut found: Vec<Running> = futures::future::join_all(sockets.into_iter().map(reach))
        .await
        .into_iter()
        .flatten()
        .collect();
    found.sort_by_key(|r| {
        (
            !r.is_detached(),
            r.record.is_none(),
            r.record
                .as_ref()
                .map(|r| std::cmp::Reverse(r.started_at_ms)),
            r.id.clone(),
        )
    });
    found
}

/// Renders running processes as an aligned table.
pub fn table(running: &[Running], now_ms: u64) -> Vec<String> {
    let mut cells = vec![
        [
            "ID",
            "AGENT",
            "USER",
            "STATE",
            "WHERE",
            "STARTED",
            "COST",
            "DIRECTORY",
        ]
        .map(String::from)
        .to_vec(),
    ];
    for one in running {
        let current = one.current();
        let record = one.record.as_ref();
        let name = record.map(|r| r.agent.clone());
        let user = record.map(|r| r.user.clone());
        let text = |value: Option<String>| value.map_or_else(|| "-".into(), |v| clean_line(&v));
        cells.push(vec![
            one.id.clone(),
            text(name.or_else(|| current.map(|a| a.template_id.clone()))),
            text(user.or_else(|| current.map(crate::agents::user_of))),
            one.state().into(),
            one.place().into(),
            text(record.map(|r| crate::agents::ago(r.started_at_ms, now_ms))),
            text(current.map(|a| crate::status::dollars(a.usage_summary.total_cost_usd))),
            text(record.map(|r| r.cwd.display().to_string())),
        ]);
    }
    crate::agents::aligned(&cells)
}

/// One running process as `borril agents running --json` prints it.
pub fn json_of(one: &Running) -> Value {
    json!({
        "id": one.id,
        "pid": one.pid,
        "state": one.state(),
        "where": one.place(),
        "agent": one.record.as_ref().map(|r| &r.agent),
        "user": one.record.as_ref().map(|r| &r.user),
        "db": one.record.as_ref().map(|r| &r.db),
        "directory": one.record.as_ref().map(|r| &r.cwd),
        "started_at_ms": one.record.as_ref().map(|r| r.started_at_ms),
        "detached_at_ms": one.record.as_ref().and_then(|r| r.detached_at_ms),
        "agents": one.agents.iter().map(crate::agents::row_json).collect::<Vec<_>>(),
    })
}

/// Finds the one process `name` means: its id or the start of it, or the name of the directory
/// it was started in or of its project's.
///
/// # Errors
///
/// Returns a message when nothing or more than one process matches.
pub fn choose<'a>(running: &'a [Running], name: &str) -> Result<&'a Running, String> {
    let named = |r: &&Running| {
        !name.is_empty()
            && (r.id.starts_with(name)
                || r.record.as_ref().is_some_and(|record| {
                    [Some(&record.cwd), record.project.as_ref()]
                        .into_iter()
                        .flatten()
                        .any(|dir| dir.file_name().is_some_and(|dir| dir == name))
                }))
    };
    let mut matches = running.iter().filter(named);
    match (matches.next(), matches.next()) {
        (Some(one), None) => Ok(one),
        (None, _) => Err(format!(
            "no running agent {name:?}; `borril agents running` lists them"
        )),
        (Some(_), Some(_)) => Err(format!(
            "{name:?} names more than one running agent; use an id from `borril agents running`"
        )),
    }
}

/// The command line that opens the agent of `record` again, without the flags only the
/// terminal that starts an agent may give.
pub fn reopen_args(record: &Record) -> Vec<OsString> {
    let mut args = Vec::new();
    let mut given = record.args.iter();
    while let Some(arg) = given.next() {
        match arg.as_str() {
            "--plan" | "--no-sandbox" => {}
            "--mode" => drop(given.next()),
            other if other.starts_with("--mode=") => {}
            other => args.push(other.into()),
        }
    }
    args
}

/// Stops a process that runs an agent and waits until it is gone. A running turn is picked
/// up again when the agent is next opened.
///
/// # Errors
///
/// Returns a message when the process belongs to another program or does not stop.
pub async fn stop(target: &Running) -> Result<(), String> {
    if target.record.is_none() {
        return Err(format!(
            "{} runs inside another program (process {}); stop that program instead",
            target.id, target.pid
        ));
    }
    sys::signal_process(target.pid, ProcessSignal::Stop).map_err(|e| e.to_string())?;
    let deadline = tokio::time::Instant::now() + STOP_PATIENCE;
    while tokio::time::Instant::now() < deadline {
        let still = running().await;
        if !still.iter().any(|r| r.pid == target.pid) {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Err(format!("process {} did not stop", target.pid))
}

/// Tells the background process that serves `db` that a terminal left it for good, so it ends
/// unless something still runs or another terminal is attached.
pub async fn left(db: &str) {
    let Some(socket) = crate::link::attach_socket(db) else {
        return;
    };
    let Some(found) = reach(socket).await else {
        return;
    };
    if found.is_detached() {
        let _ = sys::signal_process(found.pid, ProcessSignal::StopIfIdle);
    }
}

/// Decides when a process that left its terminal ends.
pub struct Watch {
    /// Runs its agents.
    pub runtime: BorrilRuntime,
    /// The terminals attached to it.
    pub clients: AttachedClients,
    asked: Option<tokio::signal::unix::Signal>,
}

impl Watch {
    /// Starts listening for terminals that leave.
    pub fn new(runtime: BorrilRuntime, clients: AttachedClients) -> Self {
        use tokio::signal::unix::{SignalKind, signal};
        Self {
            runtime,
            clients,
            asked: signal(SignalKind::user_defined1()).ok(),
        }
    }

    /// Waits until this process should end: `stopped` resolves, the agent's host goes away, or
    /// nothing runs and no terminal is attached. When `stay`, being idle ends it only after a
    /// terminal asked for that.
    pub async fn until_done(
        mut self,
        stay: bool,
        gone: CancellationToken,
        stopped: impl std::future::Future<Output = u8>,
    ) {
        let mut may_end = !stay;
        tokio::pin!(stopped);
        loop {
            let ask = async {
                match self.asked.as_mut() {
                    Some(signal) => drop(signal.recv().await),
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                _ = &mut stopped => return,
                () = gone.cancelled() => return,
                () = ask => may_end = true,
                () = tokio::time::sleep(POLL) => {
                    if may_end && self.clients.count() == 0
                        && !is_working(&self.runtime).await {
                        return;
                    }
                }
            }
        }
    }
}

/// Whether a turn or a subagent runs in `runtime` now. A turn that waits for a person is
/// stored and does not count.
pub async fn is_working(runtime: &BorrilRuntime) -> bool {
    if runtime.active_subagent_count() > 0 {
        return true;
    }
    let query = borril_runtime::InstanceListQuery {
        limit: 500,
        ..Default::default()
    };
    match runtime.list_instances(&query, true).await {
        Ok(agents) => agents.iter().any(is_busy),
        Err(_) => runtime.active_turn_count().await > 0,
    }
}
