mod agent_wire;
pub mod attach;
pub mod bridge;
pub mod client_auth;
pub mod credentials;
pub mod db;
pub mod launch;
pub mod methods;
pub mod pool;
pub mod server;
pub mod sys;
pub mod tcp;
mod wasm;
pub mod wire;

pub use agent_wire::wire_agent_event;
pub use credentials::{GivenCredentials, ProviderCredentials};
pub use db::{DatabaseHeld, OpenStore, StoreLocation};
pub use server::{
    DaemonConfig, DaemonState, EnvPolicy, PeerRole, serve_connection, serve_connection_as,
};
pub use sys::{ExclusiveFileLock, acquire_db_lock, default_socket_path};

use borril_plugins::{
    Checkpoints, CodingPlugin, OsSandbox, PythonLimits, PythonPlugin, PythonWorker, SandboxLimits,
    SandboxPlugin,
};
use borril_runtime::{BorrilRuntime, RuntimeError};
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::UnixStream;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

/// Settings for the plugins `borrild` ships with.
#[derive(Clone, Debug)]
pub struct BuiltinPlugins {
    /// Whether to offer the `sandbox` plugin at all. Off, no sandbox tool is registered and
    /// no workspace directory is used, as where `bwrap` can't create namespaces.
    pub sandbox_enabled: bool,
    /// Directory that holds a workspace per agent instance for the `sandbox` plugin.
    pub sandbox_root: PathBuf,
    /// Whether to offer `sandbox-net`, the sandbox whose commands may use the network.
    ///
    /// `sandbox` never has the network, so a template's plugin name says whether its commands
    /// can reach it, and only the operator decides whether a networked variant exists.
    pub sandbox_network: bool,
    /// The `bwrap` executable, by path or by name on `PATH`.
    pub sandbox_bwrap: PathBuf,
    /// Resource limits of each sandboxed command.
    pub sandbox_limits: SandboxLimits,
    /// A delegated cgroup v2 directory to run each sandboxed command in its own cgroup under.
    pub sandbox_cgroup: Option<PathBuf>,
    /// Most bytes a workspace may hold, or `None` for no quota.
    pub sandbox_quota: Option<u64>,
    /// How long a workspace may go unused before it is removed, or `None` to keep it.
    pub sandbox_expiry: Option<Duration>,
    /// How often expired workspaces are looked for.
    pub sandbox_sweep_every: Duration,
    /// Host paths mounted read-only at the same place inside the sandbox.
    pub sandbox_read_only_paths: Vec<PathBuf>,
    /// Resource limits of each sandboxed Python call.
    pub python_limits: PythonLimits,
    /// The command each Python call runs in, so its memory is capped and a call over its time
    /// limit is killed, or `None` to run calls in this process without a memory limit. The
    /// `borrild` and `borril` binaries set it to themselves with [`python_worker_for_this_binary`].
    pub python_worker: Option<PythonWorker>,
    /// The project directory of the `coding` plugin, which is registered only when this is
    /// set, because its tools read, write and run commands on the host.
    pub coding_root: Option<PathBuf>,
    /// Paths `coding` seals from every tool call, approved ones included, such as the
    /// host's credential store.
    pub coding_sealed_paths: Vec<PathBuf>,
    /// Keychain services whose entries `coding`'s `bash` may never read.
    pub coding_sealed_keychain_services: Vec<String>,
    /// Path patterns, such as `secrets/**` or `~/.aws/**`, of files `coding` treats as
    /// secret: their values are masked in reads and later results, and `bash` refuses to
    /// print or copy them unless a person approves.
    pub coding_secret_paths: Vec<String>,
    /// Whether `coding`'s `bash` runs in bubblewrap, using [`Self::sandbox_bwrap`], with the
    /// network as [`Self::sandbox_network`] says.
    pub coding_sandbox: bool,
    /// Where `coding` keeps file checkpoints, or `None` to keep none. When the daemon starts
    /// with a coding root and no `--coding-checkpoints`, it uses a directory next to a SQLite
    /// database, or a temporary one for an in-memory database.
    pub coding_checkpoints: Option<PathBuf>,
    /// Whether `coding` keeps no file checkpoints, even with a default location.
    pub coding_checkpoints_off: bool,
    /// Whether `coding` leaves `AGENTS.md`, `CLAUDE.md` and the user's instructions file out of
    /// the prompt.
    pub coding_instructions_off: bool,
    /// How many of the latest turns that changed files keep checkpoints, or `None` for the
    /// plugin's default.
    pub coding_checkpoint_turns: Option<usize>,
    /// Roughly how many bytes one project's checkpoints may take, or `None` for the default.
    pub coding_checkpoint_bytes: Option<u64>,
    /// The size above which a file is left out of snapshots, or `None` for the default.
    pub coding_checkpoint_file_bytes: Option<u64>,
    /// Paths never snapshotted or restored, such as the database and its sidecar files.
    pub coding_checkpoint_exclude: Vec<PathBuf>,
}

const MIB: u64 = 1 << 20;
const NETWORKED_SANDBOX: &str = "sandbox-net";
const DAY: Duration = Duration::from_secs(24 * 60 * 60);

impl BuiltinPlugins {
    /// Uses `sandbox_root` for workspaces, without `sandbox-net`, `bwrap` from `PATH`, the
    /// default limits and quota, and workspaces removed after 7 days unused.
    pub fn new(sandbox_root: impl Into<PathBuf>) -> Self {
        Self {
            sandbox_enabled: true,
            sandbox_root: sandbox_root.into(),
            sandbox_network: false,
            sandbox_bwrap: PathBuf::from("bwrap"),
            sandbox_limits: SandboxLimits::default(),
            sandbox_cgroup: None,
            sandbox_quota: Some(1 << 30),
            sandbox_expiry: Some(7 * DAY),
            sandbox_sweep_every: Duration::from_secs(60 * 60),
            sandbox_read_only_paths: Vec::new(),
            python_limits: PythonLimits::default(),
            python_worker: None,
            coding_root: None,
            coding_sealed_paths: Vec::new(),
            coding_secret_paths: Vec::new(),
            coding_sealed_keychain_services: Vec::new(),
            coding_sandbox: false,
            coding_checkpoints: None,
            coding_checkpoints_off: false,
            coding_instructions_off: false,
            coding_checkpoint_turns: None,
            coding_checkpoint_bytes: None,
            coding_checkpoint_file_bytes: None,
            coding_checkpoint_exclude: Vec::new(),
        }
    }

    /// Applies a `--sandbox-*` or `--python-*` command-line flag and returns whether it was one.
    ///
    /// `value` supplies the flag's argument for flags that take one. Sandbox numeric limits
    /// accept `0` for no limit; Python limits must be positive.
    ///
    /// # Errors
    ///
    /// Returns a message for the user when the argument is missing or invalid.
    pub fn apply_flag(
        &mut self,
        flag: &str,
        value: impl FnOnce() -> Option<String>,
    ) -> Result<bool, String> {
        if flag == "--sandbox-network" {
            self.sandbox_network = true;
            return Ok(true);
        }
        if flag == "--no-sandbox" {
            self.sandbox_enabled = false;
            return Ok(true);
        }
        if flag == "--coding-sandbox" {
            self.coding_sandbox = true;
            return Ok(true);
        }
        if flag == "--no-coding-instructions" {
            self.coding_instructions_off = true;
            return Ok(true);
        }
        if flag == "--no-coding-checkpoints" {
            self.coding_checkpoints_off = true;
            return Ok(true);
        }
        if let Some(kind) = flag.strip_prefix("--coding-checkpoint-") {
            let raw = value().ok_or_else(|| format!("{flag} requires an argument"))?;
            let number =
                raw.parse::<u64>().ok().filter(|n| *n > 0).ok_or_else(|| {
                    format!("{flag} requires a positive whole number, got '{raw}'")
                })?;
            match kind {
                "turns" => self.coding_checkpoint_turns = usize::try_from(number).ok(),
                "max-mib" => self.coding_checkpoint_bytes = Some(number.saturating_mul(MIB)),
                "file-mib" => self.coding_checkpoint_file_bytes = Some(number.saturating_mul(MIB)),
                _ => return Ok(false),
            }
            return Ok(true);
        }
        if flag == "--coding-checkpoints" {
            let raw = value().ok_or_else(|| format!("{flag} requires an argument"))?;
            self.coding_checkpoints = Some(PathBuf::from(raw));
            return Ok(true);
        }
        if flag == "--coding-secret-path" {
            let raw = value().ok_or_else(|| format!("{flag} requires a path pattern"))?;
            if raw.trim().is_empty() {
                return Err(format!("{flag} requires a non-empty path pattern"));
            }
            self.coding_secret_paths.push(raw);
            return Ok(true);
        }
        if flag == "--coding-root" {
            let raw = value().ok_or_else(|| format!("{flag} requires an argument"))?;
            let root = PathBuf::from(&raw);
            if !root.is_dir() {
                return Err(format!("{flag}: '{raw}' is not a directory"));
            }
            self.coding_root = Some(root);
            return Ok(true);
        }
        if flag.starts_with("--python-") {
            let takes_value = [
                "--python-timeout-secs",
                "--python-max-code-bytes",
                "--python-max-output-bytes",
                "--python-max-recursion",
                "--python-max-concurrency",
                "--python-max-memory-mib",
            ];
            if !takes_value.contains(&flag) {
                return Ok(false);
            }
            let raw = value().ok_or_else(|| format!("{flag} requires an argument"))?;
            let number = raw
                .parse::<u64>()
                .map_err(|_| format!("{flag} requires a whole number, got '{raw}'"))?;
            let mut limits = self.python_limits.clone();
            match flag {
                "--python-timeout-secs" => limits.timeout = Duration::from_secs(number),
                "--python-max-code-bytes" => {
                    limits.max_code_bytes = usize::try_from(number)
                        .map_err(|_| format!("{flag} is too large: {raw}"))?;
                }
                "--python-max-output-bytes" => {
                    limits.max_output_bytes = usize::try_from(number)
                        .map_err(|_| format!("{flag} is too large: {raw}"))?;
                }
                "--python-max-recursion" => {
                    limits.recursion_depth = usize::try_from(number)
                        .map_err(|_| format!("{flag} is too large: {raw}"))?;
                }
                "--python-max-concurrency" => {
                    limits.max_concurrency = usize::try_from(number)
                        .map_err(|_| format!("{flag} is too large: {raw}"))?;
                }
                "--python-max-memory-mib" => {
                    limits.max_memory_bytes = number.saturating_mul(MIB);
                }
                _ => return Ok(false),
            }
            limits.validate().map_err(|e| format!("{flag}: {e}"))?;
            self.python_limits = limits;
            return Ok(true);
        }
        let takes_value = [
            "--sandbox-bwrap",
            "--sandbox-read-only",
            "--sandbox-cgroup",
            "--sandbox-cpu-secs",
            "--sandbox-memory-mib",
            "--sandbox-max-procs",
            "--sandbox-max-file-mib",
            "--sandbox-max-open-files",
            "--sandbox-quota-mib",
            "--sandbox-expire-days",
        ];
        if !takes_value.contains(&flag) {
            return Ok(false);
        }
        let raw = value().ok_or_else(|| format!("{flag} requires an argument"))?;
        let number = || -> Result<Option<u64>, String> {
            match raw.parse::<u64>() {
                Ok(0) => Ok(None),
                Ok(n) => Ok(Some(n)),
                Err(_) => Err(format!(
                    "{flag} requires a whole number (0 for no limit), got '{raw}'"
                )),
            }
        };
        let count = || -> Result<Option<u32>, String> {
            number()?
                .map(|n| u32::try_from(n).map_err(|_| format!("{flag} is too large: {raw}")))
                .transpose()
        };
        let limits = &mut self.sandbox_limits;
        match flag {
            "--sandbox-bwrap" => self.sandbox_bwrap = PathBuf::from(&raw),
            "--sandbox-cgroup" => self.sandbox_cgroup = Some(PathBuf::from(&raw)),
            "--sandbox-read-only" => {
                self.sandbox_read_only_paths.push(PathBuf::from(&raw));
            }
            "--sandbox-cpu-secs" => limits.cpu_time = number()?.map(Duration::from_secs),
            "--sandbox-memory-mib" => limits.memory = number()?.map(|n| n.saturating_mul(MIB)),
            "--sandbox-max-procs" => limits.processes = count()?,
            "--sandbox-max-file-mib" => {
                limits.file_size = number()?.map(|n| n.saturating_mul(MIB));
            }
            "--sandbox-max-open-files" => limits.open_files = count()?,
            "--sandbox-quota-mib" => self.sandbox_quota = number()?.map(|n| n.saturating_mul(MIB)),
            "--sandbox-expire-days" => {
                self.sandbox_expiry =
                    number()?.map(|n| Duration::from_secs(n.saturating_mul(DAY.as_secs())));
            }
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn sandbox(&self) -> SandboxPlugin {
        let mut sandbox = SandboxPlugin::new(&self.sandbox_root)
            .bwrap_path(&self.sandbox_bwrap)
            .limits(self.sandbox_limits)
            .workspace_quota(self.sandbox_quota)
            .expire_after(self.sandbox_expiry);
        if let Some(cgroup) = &self.sandbox_cgroup {
            sandbox = sandbox.cgroup(cgroup);
        }
        for path in &self.sandbox_read_only_paths {
            sandbox = sandbox.read_only_path(path);
        }
        sandbox
    }
}

fn python_plugin(plugins: &BuiltinPlugins) -> PythonPlugin {
    let python = PythonPlugin::new().limits(plugins.python_limits.clone());
    match &plugins.python_worker {
        Some(worker) => python.worker(worker.clone()),
        None => python,
    }
}

/// Returns the worker command that runs Python calls in a new process of this binary.
///
/// Use it only from a binary whose `main` calls [`run_python_worker_if_requested`] first,
/// as `borrild` and `borril` do. On Linux it names `/proc/self/exe`, so a replaced binary
/// still starts the running one.
pub fn python_worker_for_this_binary() -> Option<PythonWorker> {
    let proc_exe = Path::new("/proc/self/exe");
    if cfg!(target_os = "linux") && proc_exe.exists() {
        return Some(PythonWorker::new(proc_exe));
    }
    std::env::current_exe().ok().map(PythonWorker::new)
}

/// Runs this process as a Python worker when the `python` plugin started it as one.
///
/// Call it first in `main`, before parsing arguments or starting threads or an async runtime.
/// When [`borril_plugins::PYTHON_WORKER_ENV`] is set, it limits the process's memory to that
/// many bytes above what it already holds, runs the one call on standard input, writes the
/// reply to standard output and returns the exit code; otherwise it returns `None`.
pub fn run_python_worker_if_requested() -> Option<u8> {
    let raw = std::env::var_os(borril_plugins::PYTHON_WORKER_ENV)?;
    let Some(bytes) = raw.to_str().and_then(|s| s.parse::<u64>().ok()) else {
        eprintln!(
            "{} must be a number of bytes",
            borril_plugins::PYTHON_WORKER_ENV
        );
        return Some(2);
    };
    if let Err(e) = sys::limit_data_memory(bytes) {
        eprintln!("python worker could not limit its memory: {e}");
        return Some(1);
    }
    match borril_plugins::serve_python_worker(std::io::stdin().lock(), std::io::stdout().lock()) {
        Ok(()) => Some(0),
        Err(e) => {
            eprintln!("python worker: {e}");
            Some(1)
        }
    }
}

/// Registers the built-in plugins, so templates can enable them by name.
///
/// They are `python`, a sandboxed Python interpreter without files or network, `sandbox`,
/// whose commands have no network, and, only when [`BuiltinPlugins::sandbox_network`] is
/// set, `sandbox-net`, the same sandbox with the network on. Both sandboxes share the
/// workspaces under [`BuiltinPlugins::sandbox_root`]. `coding`, the project tools, is
/// registered only when [`BuiltinPlugins::coding_root`] names the project. When workspaces
/// expire, this also starts a task that removes expired ones every
/// [`BuiltinPlugins::sandbox_sweep_every`] until the runtime shuts down.
///
/// # Errors
///
/// Returns [`RuntimeError::Validation`] when a plugin of the same name is already registered,
/// when [`PythonLimits::validate`] refuses [`BuiltinPlugins::python_limits`], or when
/// [`borril_plugins::check_read_only_path`] refuses one of
/// [`BuiltinPlugins::sandbox_read_only_paths`].
pub async fn register_builtin_plugins(
    runtime: &BorrilRuntime,
    plugins: &BuiltinPlugins,
) -> Result<(), RuntimeError> {
    plugins
        .python_limits
        .validate()
        .map_err(RuntimeError::Validation)?;
    for path in &plugins.sandbox_read_only_paths {
        borril_plugins::check_read_only_path(&plugins.sandbox_root, path)
            .map_err(RuntimeError::Validation)?;
    }
    runtime.register_plugin(python_plugin(plugins)).await?;
    runtime
        .register_plugin(borril_plugins::WebPlugin::new())
        .await?;
    if let Some(root) = &plugins.coding_root {
        let mut coding =
            CodingPlugin::new(root).instruction_files(!plugins.coding_instructions_off);
        for path in &plugins.coding_sealed_paths {
            coding = coding.seal_path(path);
        }
        for service in &plugins.coding_sealed_keychain_services {
            coding = coding.seal_keychain_service(service);
        }
        for pattern in &plugins.coding_secret_paths {
            coding = coding.secret_path(pattern);
        }
        if plugins.coding_sandbox {
            coding = coding.os_sandbox(
                OsSandbox::new()
                    .bwrap_path(&plugins.sandbox_bwrap)
                    .network(plugins.sandbox_network),
            );
        }
        if let Some(dir) = plugins
            .coding_checkpoints
            .as_ref()
            .filter(|_| !plugins.coding_checkpoints_off)
        {
            let mut checkpoints = Checkpoints::new(dir);
            if let Some(turns) = plugins.coding_checkpoint_turns {
                checkpoints = checkpoints.max_turns(turns);
            }
            if let Some(bytes) = plugins.coding_checkpoint_bytes {
                checkpoints = checkpoints.max_bytes(bytes);
            }
            if let Some(bytes) = plugins.coding_checkpoint_file_bytes {
                checkpoints = checkpoints.max_file_bytes(bytes);
            }
            for path in &plugins.coding_checkpoint_exclude {
                checkpoints = checkpoints.exclude(path);
            }
            coding = coding.checkpoints(checkpoints);
        }
        runtime.register_plugin(coding).await?;
    }
    if !plugins.sandbox_enabled {
        return Ok(());
    }
    let sandbox = plugins.sandbox();
    runtime
        .register_plugin(sandbox.clone().network(false))
        .await?;
    if plugins.sandbox_network {
        runtime
            .register_plugin(sandbox.clone().named(NETWORKED_SANDBOX).network(true))
            .await?;
    }
    if plugins.sandbox_expiry.is_some() {
        start_sandbox_sweeper(
            sandbox,
            plugins.sandbox_sweep_every,
            runtime.shutdown_signal(),
        );
    }
    Ok(())
}

pub(crate) fn withheld_plugin_error(name: &str) -> Option<String> {
    (name == NETWORKED_SANDBOX).then(|| {
        format!(
            "plugin '{NETWORKED_SANDBOX}' gives sandboxed commands network access, which this \
             daemon does not allow; start borrild with --sandbox-network to offer it \
             (Python: Sandbox(network=True)), or enable 'sandbox' for an offline sandbox"
        )
    })
}

pub(crate) fn reserved_plugin_error(name: &str) -> Option<String> {
    (name == NETWORKED_SANDBOX).then(|| {
        format!(
            "plugin name '{NETWORKED_SANDBOX}' is reserved for the built-in sandbox with network \
             access; give the plugin another name"
        )
    })
}

const ACCEPT_RETRY_PAUSE: Duration = Duration::from_millis(100);

#[derive(Default)]
pub(crate) struct AcceptBackoff {
    failing: bool,
}

impl AcceptBackoff {
    pub(crate) fn failed(&mut self) -> bool {
        !std::mem::replace(&mut self.failing, true)
    }

    pub(crate) fn succeeded(&mut self) {
        self.failing = false;
    }

    pub(crate) async fn pause(&self, shutdown: &CancellationToken) {
        tokio::select! {
            biased;
            () = shutdown.cancelled() => {}
            () = tokio::time::sleep(ACCEPT_RETRY_PAUSE) => {}
        }
    }
}

fn start_sandbox_sweeper(sandbox: SandboxPlugin, every: Duration, stop: CancellationToken) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(every.max(Duration::from_millis(10)));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                () = stop.cancelled() => break,
                _ = tick.tick() => {}
            }
            let sweeper = sandbox.clone();
            match tokio::task::spawn_blocking(move || sweeper.sweep_expired_workspaces()).await {
                Ok(Ok(report)) => {
                    for (dir, error) in report.failed {
                        tracing::warn!(
                            workspace = %dir.display(),
                            error = %error,
                            "could not remove an expired workspace"
                        );
                    }
                }
                Ok(Err(error)) => tracing::warn!(error = %error, "workspace sweep failed"),
                Err(error) => tracing::warn!(error = %error, "workspace sweep failed"),
            }
        }
    });
}

/// A running attach socket, stopped with [`stop_attach_socket`].
pub struct AttachSocket {
    stop: CancellationToken,
    task: tokio::task::JoinHandle<()>,
    owned: Option<Arc<DaemonState>>,
}

/// Serves the attach socket of a runtime this process drives in code, with no wire host,
/// so other terminals can join its agents as clients.
///
/// Returns `None` when `config` names no socket or it can't be served.
pub fn serve_attach_in_process(
    runtime: BorrilRuntime,
    config: DaemonConfig,
) -> Option<AttachSocket> {
    let state = Arc::new(DaemonState::with_config(runtime, Vec::new(), config));
    let mut attach = serve_attach_socket(&state)?;
    attach.owned = Some(state);
    Some(attach)
}

/// Starts the attach socket [`DaemonConfig::attach_socket`] names, if any, so other processes
/// can join `state` as clients.
///
/// A socket that can't be served, because its directory is not private or the bind fails,
/// is logged and skipped: the daemon runs on without one.
pub fn serve_attach_socket(state: &Arc<DaemonState>) -> Option<AttachSocket> {
    let socket = state.config.attach_socket.clone()?;
    let stop = CancellationToken::new();
    match attach::serve(state.clone(), &socket, stop.clone()) {
        Ok(task) => Some(AttachSocket {
            stop,
            task,
            owned: None,
        }),
        Err(e) => {
            tracing::warn!(socket = %socket.display(), "no attach socket: {e}");
            None
        }
    }
}

/// Stops an attach socket: attached clients are disconnected and the socket file removed.
pub async fn stop_attach_socket(attach: Option<AttachSocket>) {
    if let Some(attach) = attach {
        attach.stop.cancel();
        let _ = attach.task.await;
        if let Some(state) = attach.owned {
            state.daemon_shutdown.cancel();
            state.tasks.close();
            let _ = tokio::time::timeout(Duration::from_secs(2), state.tasks.wait()).await;
        }
    }
}

pub async fn run_daemon(
    runtime: BorrilRuntime,
    socket_path: impl AsRef<Path>,
    shutdown: CancellationToken,
) -> std::io::Result<()> {
    run_daemon_with_config(runtime, socket_path, DaemonConfig::default(), shutdown).await
}

pub async fn run_daemon_with_config(
    runtime: BorrilRuntime,
    socket_path: impl AsRef<Path>,
    config: DaemonConfig,
    shutdown: CancellationToken,
) -> std::io::Result<()> {
    let socket_path: PathBuf = socket_path.as_ref().to_path_buf();

    if std::fs::metadata(&socket_path).is_ok_and(|meta| !meta.file_type().is_socket()) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!(
                "refusing to replace {}: it exists and is not a socket; pass another --socket path",
                socket_path.display()
            ),
        ));
    }

    sys::ensure_private_parent_dir(&socket_path)?;

    let _socket_lock = sys::acquire_socket_lock(&socket_path)?;

    if socket_path.exists() {
        if UnixStream::connect(&socket_path).await.is_ok() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AddrInUse,
                format!(
                    "another borrild instance is already listening on {}",
                    socket_path.display()
                ),
            ));
        }
        let _ = std::fs::remove_file(&socket_path);
    }

    let reaped_orphans = runtime
        .reap_orphans_on_boot()
        .await
        .map_err(|e| std::io::Error::other(e.to_string()))?;

    let listener = sys::bind_private_unix_listener(&socket_path)?;
    let tcp = match config.tcp.clone() {
        Some(endpoint) => {
            let tcp_listener = tcp::bind(&endpoint).await?;
            tracing::info!(
                addr = %tcp_listener.local_addr()?,
                tls = endpoint.is_tls(),
                "listening for TCP on {} ({})",
                tcp_listener.local_addr()?,
                if endpoint.is_tls() { "TLS" } else { "plaintext loopback" }
            );
            Some((tcp_listener, endpoint))
        }
        None => None,
    };

    let max_conns = config.max_connections.max(1);
    let allowed_uids = config.allowed_uids.clone();
    let state = Arc::new(DaemonState::with_config(
        runtime.clone(),
        reaped_orphans,
        config,
    ));
    state.load_configured_wasm_plugins().await?;
    state.install_hook_router().await;
    server::spawn_proactive_forwarder(&state);
    server::spawn_memory_release(&state);
    let attach = serve_attach_socket(&state);

    let conn_shutdown = CancellationToken::new();
    let conn_sem = Arc::new(Semaphore::new(max_conns));
    let mut backoff = AcceptBackoff::default();
    let mut tcp_backoff = AcceptBackoff::default();
    let tcp_pending = Arc::new(Semaphore::new(tcp::MAX_PENDING_TCP_PEERS));

    loop {
        tokio::select! {
            biased;
            () = shutdown.cancelled() => {
                break;
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _addr)) => {
                        backoff.succeeded();
                        if let Err(err) = sys::verify_peer_uid(&stream, &allowed_uids) {
                            tracing::warn!(error = %err, "rejected an unauthorized UDS peer");
                            drop(stream);
                            continue;
                        }
                        let Ok(permit) = conn_sem.clone().try_acquire_owned() else {
                            tracing::warn!(
                                max_connections = max_conns,
                                "rejected a connection: max_connections reached"
                            );
                            drop(stream);
                            continue;
                        };
                        let (reader, writer) = stream.into_split();
                        let st = state.clone();
                        let cs = conn_shutdown.clone();
                        state.tasks.spawn(async move {
                            let _permit = permit;
                            serve_connection(reader, writer, st, cs).await;
                        });
                    }
                    Err(e) => {
                        if backoff.failed() {
                            tracing::error!(error = %e, "accept failed; retrying until it succeeds");
                        }
                        backoff.pause(&shutdown).await;
                    }
                }
            }
            accepted = accept_tcp(tcp.as_ref()) => {
                let Some((_, endpoint)) = &tcp else { continue };
                match accepted {
                    Ok((stream, peer)) => {
                        tcp_backoff.succeeded();
                        let Ok(pending) = tcp_pending.clone().try_acquire_owned() else {
                            tracing::warn!(
                                %peer,
                                "rejected a TCP connection: too many peers still authenticating"
                            );
                            drop(stream);
                            continue;
                        };
                        state.tasks.spawn(tcp::serve_tcp_connection(
                            stream,
                            peer,
                            endpoint.clone(),
                            state.clone(),
                            conn_shutdown.clone(),
                            tcp::Admission {
                                pending,
                                connections: conn_sem.clone(),
                            },
                        ));
                    }
                    Err(e) => {
                        if tcp_backoff.failed() {
                            tracing::error!(error = %e, "TCP accept failed; retrying until it succeeds");
                        }
                        tcp_backoff.pause(&shutdown).await;
                    }
                }
            }
        }
    }

    drop(tcp);
    drop(listener);
    let _ = std::fs::remove_file(&socket_path);
    stop_attach_socket(attach).await;

    let _ = runtime.shutdown_with_timeout(Duration::from_secs(5)).await;

    state.daemon_shutdown.cancel();
    state.close_mounts().await;
    conn_shutdown.cancel();
    state.tasks.close();
    let _ = tokio::time::timeout(Duration::from_secs(3), state.tasks.wait()).await;

    Ok(())
}

async fn accept_tcp(
    tcp: Option<&(tokio::net::TcpListener, Arc<tcp::TcpEndpoint>)>,
) -> std::io::Result<(tokio::net::TcpStream, std::net::SocketAddr)> {
    match tcp {
        Some((listener, _)) => listener.accept().await,
        None => std::future::pending().await,
    }
}

pub async fn run_stdio_streams<R, W>(
    runtime: BorrilRuntime,
    reader: R,
    writer: W,
    config: DaemonConfig,
    shutdown: CancellationToken,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let reaped_orphans = runtime
        .reap_orphans_on_boot()
        .await
        .map_err(|e| std::io::Error::other(e.to_string()))?;

    let state = Arc::new(DaemonState::with_config(
        runtime.clone(),
        reaped_orphans,
        config,
    ));
    state.load_configured_wasm_plugins().await?;
    state.install_hook_router().await;
    server::spawn_proactive_forwarder(&state);
    server::spawn_memory_release(&state);
    let attach = serve_attach_socket(&state);

    let conn_shutdown = CancellationToken::new();
    let handoff = tokio::spawn({
        let runtime = runtime.clone();
        let conn_shutdown = conn_shutdown.clone();
        async move {
            shutdown.cancelled().await;
            let _ = runtime.shutdown_with_timeout(Duration::from_secs(5)).await;
            conn_shutdown.cancel();
        }
    });
    serve_connection(reader, writer, state.clone(), conn_shutdown).await;
    handoff.abort();
    stop_attach_socket(attach).await;

    let _ = runtime.shutdown_with_timeout(Duration::from_secs(5)).await;
    state.daemon_shutdown.cancel();
    state.close_mounts().await;
    state.tasks.close();
    let _ = tokio::time::timeout(Duration::from_secs(3), state.tasks.wait()).await;

    Ok(())
}

pub async fn run_stdio(
    runtime: BorrilRuntime,
    config: DaemonConfig,
    shutdown: CancellationToken,
) -> std::io::Result<()> {
    run_stdio_streams(
        runtime,
        tokio::io::stdin(),
        tokio::io::stdout(),
        config,
        shutdown,
    )
    .await
}

/// Asks the daemon listening on `socket_path` whether it is healthy, as `borrild health` does.
///
/// Healthy means it answers `daemon.health` within five seconds with status `ok`.
///
/// # Errors
///
/// Returns a one-line reason when the socket can't be reached, the daemon refuses the
/// connection, it is draining, or it doesn't answer in time.
pub async fn probe_health(socket_path: &Path) -> Result<(), String> {
    let health = async {
        let mut stream = connect_probe(socket_path).await?;
        let reply = probe_rpc(&mut stream, "daemon.health", serde_json::json!({})).await?;
        match reply.get("status").and_then(serde_json::Value::as_str) {
            Some("ok") => Ok(()),
            Some(other) => Err(format!("daemon status is '{other}'")),
            None => Err("daemon.health returned no status".into()),
        }
    };
    within_probe_limit(health).await
}

/// Asks the daemon listening on `socket_path` whether it can serve its agents, as
/// `borrild health --ready` does.
///
/// Ready means that within five seconds it answers that it recovered its stored work, is not
/// draining, has at least one agent registered, and misses no tool or gate of one.
///
/// # Errors
///
/// Returns a one-line reason, naming what is missing.
pub async fn probe_ready(socket_path: &Path) -> Result<(), String> {
    let ready = async {
        let mut stream = connect_probe(socket_path).await?;
        let hello = serde_json::json!({
            "protocol_version": wire::PROTOCOL_VERSION,
            "host_id": "borrild-health",
            "role": "client",
        });
        probe_rpc(&mut stream, "host.hello", hello).await?;
        let reply = probe_rpc(&mut stream, "daemon.stats", serde_json::json!({})).await?;
        match (reply["ready"].as_bool(), reply["not_ready"].as_str()) {
            (Some(true), _) => Ok(()),
            (_, Some(reason)) => Err(reason.to_string()),
            _ => Err("this daemon is too old to report readiness".into()),
        }
    };
    within_probe_limit(ready).await
}

async fn within_probe_limit(
    probe: impl std::future::Future<Output = Result<(), String>>,
) -> Result<(), String> {
    tokio::time::timeout(Duration::from_secs(5), probe)
        .await
        .map_err(|_| "the daemon did not answer within 5 s".to_string())?
}

async fn connect_probe(socket_path: &Path) -> Result<UnixStream, String> {
    UnixStream::connect(socket_path)
        .await
        .map_err(|e| format!("cannot connect to {}: {e}", socket_path.display()))
}

async fn probe_rpc(
    stream: &mut UnixStream,
    method: &str,
    params: serde_json::Value,
) -> Result<serde_json::Value, String> {
    wire::write_frame(stream, wire::WireFrame::request(1, method, params))
        .await
        .map_err(|e| format!("cannot send {method}: {e}"))?;
    loop {
        match wire::read_frame(stream).await {
            Ok(wire::WireFrame::Response { result, .. }) => {
                return result.map_err(|e| format!("{method} failed: {}", e.message));
            }
            Ok(wire::WireFrame::Notification { .. }) => {}
            Ok(_) => return Err(format!("unexpected frame in reply to {method}")),
            Err(e) => return Err(format!("no reply to {method}: {e}")),
        }
    }
}
