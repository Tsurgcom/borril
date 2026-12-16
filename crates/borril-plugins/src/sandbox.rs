mod limits;
mod workspace;

pub use limits::SandboxLimits;
pub use workspace::{SweepReport, WorkspaceLease};

use borril_kernel::{InstanceId, Permission, TrustLevel};
use borril_runtime::{Plugin, PluginRegistrar, ToolCx, ToolError, tool_fn};
use cap_std::ambient_authority;
use cap_std::fs::Dir;
use limits::{
    CGROUP_FAILED, CommandCgroup, HostLimits, LIMITS_FAILED, SETUP_FAILED_EXIT, cgroup_join_script,
    check_cgroup_parent, diagnose, diagnoses_json, format_bytes,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::{self, Read};
use std::os::unix::process::ExitStatusExt;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::{Duration, SystemTime};
use tokio::sync::OnceCell;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(25);
const DEFAULT_MAX_OUTPUT: usize = 32 * 1024;
const DEFAULT_QUOTA: u64 = 1 << 30;
const DEFAULT_EXPIRY: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_READ_BYTES: usize = 64 * 1024;
const DEFAULT_READ_LINES: usize = 2000;
const MAX_LIST_ENTRIES: usize = 1000;
const MAX_LIST_DEPTH: usize = 8;
const SYSTEM_DIRS: &[&str] = &["/bin", "/sbin", "/lib", "/lib32", "/lib64", "/libx32"];
const SYSTEM_FILES: &[&str] = &[
    "/etc/ld.so.cache",
    "/etc/ld.so.conf",
    "/etc/ld.so.conf.d",
    "/etc/alternatives",
    "/etc/passwd",
    "/etc/group",
    "/etc/nsswitch.conf",
    "/etc/localtime",
    "/etc/profile",
    "/etc/profile.d",
    "/etc/bash.bashrc",
    "/etc/bashrc",
];
const NETWORK_FILES: &[&str] = &[
    "/etc/resolv.conf",
    "/etc/hosts",
    "/etc/gai.conf",
    "/etc/ssl",
    "/etc/ca-certificates",
    "/etc/pki",
];

/// Gives agents a private workspace and a `bash` that runs inside a bubblewrap sandbox.
///
/// Registers as the plugin `sandbox`, with the tools `bash`, `read_file`, `write_file`,
/// `edit_file` and `list_files` and instructions on how to use them. Each instance gets its
/// own directory under the root, named by a hash of its instance ID and created on the first
/// call. The file tools can't reach outside it, through `..`, absolute paths or symlinks.
///
/// `bash` runs `bash -lc <command>` under [bubblewrap](https://github.com/containers/bubblewrap)
/// with the workspace mounted read-write at `/workspace`, the system directories read-only, a
/// fresh `/tmp`, an empty environment, no network unless enabled, and new user, PID, IPC,
/// UTS, cgroup and network namespaces. The command is killed when it times out or the turn is
/// cancelled. If `bwrap` is missing or can't create namespaces, `bash` fails with an error
/// saying what to fix; it never runs a command unsandboxed.
///
/// Each command runs under [`SandboxLimits`], and a result says which limit a command
/// likely ran into. A workspace has a size quota, 1 GiB by default, and a workspace nobody
/// has used for 7 days is removed by
/// [`sweep_expired_workspaces`](Self::sweep_expired_workspaces), which `borrild` runs
/// periodically. Calls hold a [`WorkspaceLease`], so a sweep never removes a workspace in use.
///
/// # Examples
///
/// ```
/// use borril_plugins::SandboxPlugin;
/// use borril_runtime::prelude::*;
///
/// let builder = BorrilRuntime::builder()
///     .plugin(SandboxPlugin::new("/var/lib/my-app/sandbox"))
///     .agent(
///         AgentDef::new("coder")
///             .model("anthropic/claude-sonnet-5-5")
///             .plugin("sandbox"),
///     );
/// ```
#[derive(Clone, Debug)]
pub struct SandboxPlugin {
    config: SandboxConfig,
}

#[derive(Clone, Debug)]
struct SandboxConfig {
    name: String,
    root: PathBuf,
    network: bool,
    bwrap: PathBuf,
    timeout: Duration,
    max_output: usize,
    read_only_paths: Vec<PathBuf>,
    limits: SandboxLimits,
    cgroup: Option<PathBuf>,
    quota: Option<u64>,
    expiry: Option<Duration>,
}

impl SandboxPlugin {
    /// Creates the plugin with workspaces under `root`, which is created when first needed.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            config: SandboxConfig {
                name: "sandbox".into(),
                root: root.into(),
                network: false,
                bwrap: PathBuf::from("bwrap"),
                timeout: DEFAULT_TIMEOUT,
                max_output: DEFAULT_MAX_OUTPUT,
                read_only_paths: Vec::new(),
                limits: SandboxLimits::default(),
                cgroup: None,
                quota: Some(DEFAULT_QUOTA),
                expiry: Some(DEFAULT_EXPIRY),
            },
        }
    }

    /// Registers the plugin under another name than `sandbox`.
    ///
    /// Use it to offer differently configured sandboxes side by side, such as one with the
    /// network on that only some agents enable. Variants with the same root share the
    /// workspaces, so an agent keeps its files when it switches between them. An agent can
    /// enable only one of them, since their tools have the same names.
    ///
    /// # Examples
    ///
    /// ```
    /// use borril_plugins::SandboxPlugin;
    /// use borril_runtime::prelude::*;
    ///
    /// let root = "/var/lib/my-app/sandbox";
    /// let builder = BorrilRuntime::builder()
    ///     .plugin(SandboxPlugin::new(root))
    ///     .plugin(SandboxPlugin::new(root).named("sandbox-net").network(true))
    ///     .agent(AgentDef::new("coder").model("anthropic/claude-sonnet-5-5").plugin("sandbox"))
    ///     .agent(
    ///         AgentDef::new("researcher")
    ///             .model("anthropic/claude-sonnet-5-5")
    ///             .plugin("sandbox-net"),
    ///     );
    /// ```
    pub fn named(mut self, name: impl Into<String>) -> Self {
        self.config.name = name.into();
        self
    }

    /// Lets commands use the network. Off by default.
    ///
    /// With the network on, `bash` results are marked untrusted, because a command can bring
    /// in text from anywhere.
    pub fn network(mut self, enabled: bool) -> Self {
        self.config.network = enabled;
        self
    }

    /// Sets the `bwrap` executable, by path or by name to look up on `PATH`.
    pub fn bwrap_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.config.bwrap = path.into();
        self
    }

    /// Sets the longest a command may run, 25 seconds by default.
    ///
    /// The model may ask for less. The runtime's own tool timeout also applies, so raise
    /// [`RuntimeBuilder::tool_timeout`](borril_runtime::RuntimeBuilder::tool_timeout) to allow
    /// longer commands.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.config.timeout = timeout.max(Duration::from_secs(1));
        self
    }

    /// Sets how many bytes of a command's output the model sees, 32 KiB by default.
    ///
    /// Longer output keeps its start and end, with a marker saying how much was left out.
    pub fn max_output_bytes(mut self, bytes: usize) -> Self {
        self.config.max_output = bytes.max(256);
        self
    }

    /// Mounts another host path read-only at the same place inside the sandbox.
    ///
    /// `/usr` and the libraries and configuration that programs in it need are always
    /// mounted. Use this for toolchains installed elsewhere, such as `/opt`, or to show the
    /// agent a project it may read but not change. Paths under `/tmp` work too: they are
    /// mounted over the sandbox's own empty `/tmp`.
    ///
    /// # Panics
    ///
    /// Panics if [`check_read_only_path`] refuses `path`: it is relative, a path the sandbox
    /// mounts itself, or overlaps the workspace root.
    pub fn read_only_path(mut self, path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        if let Err(problem) = check_read_only_path(&self.config.root, &path) {
            panic!("{problem}");
        }
        self.config.read_only_paths.push(path);
        self
    }

    /// Sets the resource limits of each command, [`SandboxLimits::default`] unless set.
    pub fn limits(mut self, limits: SandboxLimits) -> Self {
        self.config.limits = limits;
        self
    }

    /// Runs each command in its own cgroup under `parent`, a cgroup v2 directory.
    ///
    /// The memory and process limits then apply to the command as a whole, and a command
    /// that uses more memory is killed and reported as such. `parent` must be writable by
    /// the daemon's user, hold no processes itself, and enable the `memory` and `pids`
    /// controllers for its children (`+memory +pids` in its `cgroup.subtree_control`), for
    /// example a subgroup of a systemd service with `Delegate=yes`. If it can't be used,
    /// `bash` fails with an error instead of running the command without it.
    pub fn cgroup(mut self, parent: impl Into<PathBuf>) -> Self {
        self.config.cgroup = Some(parent.into());
        self
    }

    /// Sets the most bytes an instance's workspace may hold, 1 GiB by default. `None`
    /// removes the quota.
    ///
    /// `write_file` and `edit_file` refuse a write that would exceed it. `bash` can't be
    /// stopped partway, so a command may overshoot by what it writes before it ends, and its
    /// result then says the workspace is over quota. Files are counted by the larger of their
    /// size and the disk space they take up. For a hard limit, put the root on a file system
    /// with quotas or a size limit.
    pub fn workspace_quota(mut self, bytes: impl Into<Option<u64>>) -> Self {
        self.config.quota = bytes.into();
        self
    }

    /// Sets how long a workspace may go unused before a sweep removes it, 7 days by default.
    /// `None` keeps workspaces until they are removed explicitly.
    pub fn expire_after(mut self, unused_for: impl Into<Option<Duration>>) -> Self {
        self.config.expiry = unused_for.into();
        self
    }

    /// Returns the workspace directory of an instance, whether or not it exists yet.
    pub fn workspace_dir(&self, instance: &InstanceId) -> PathBuf {
        workspace::workspace_dir(&self.config.root, instance)
    }

    /// Holds an instance's workspace in use, creating it if needed, until the lease is dropped.
    ///
    /// Blocks while the workspace is being removed. Call it from a blocking context, such as
    /// `tokio::task::spawn_blocking`.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when the root or the workspace can't be created or locked.
    pub fn lease_workspace(&self, instance: &InstanceId) -> io::Result<WorkspaceLease> {
        workspace::acquire(&self.config.root, instance)
    }

    /// Removes an instance's workspace and returns whether it existed.
    ///
    /// Waits for calls that are using it to finish.
    /// [`BorrilRuntime::delete_instance`](borril_runtime::BorrilRuntime::delete_instance) calls
    /// it for every instance it deletes. Call it from a blocking context, such as
    /// `tokio::task::spawn_blocking`.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when the workspace can't be locked or removed.
    pub fn remove_workspace(&self, instance: &InstanceId) -> io::Result<bool> {
        workspace::remove(&self.config.root, instance)
    }

    /// Removes every workspace unused for longer than the expiry period, as of now.
    ///
    /// See [`sweep_expired_workspaces_at`](Self::sweep_expired_workspaces_at).
    ///
    /// # Errors
    ///
    /// Returns an I/O error when the root can't be read.
    pub fn sweep_expired_workspaces(&self) -> io::Result<SweepReport> {
        self.sweep_expired_workspaces_at(SystemTime::now())
    }

    /// Removes every workspace unused for longer than the expiry period, as of `now`.
    ///
    /// A workspace counts as used when a lease on it is taken or released. Workspaces with a
    /// lease held, including every tool call in progress, are skipped, and a call that starts
    /// during the sweep waits for the sweep to finish with its workspace. Does nothing when
    /// [`expire_after`](Self::expire_after) is `None`. Blocks on file system work, so call it
    /// from a blocking context.
    ///
    /// # Errors
    ///
    /// Returns an I/O error when the root can't be read. Workspaces that can't be removed
    /// are listed in [`SweepReport::failed`].
    pub fn sweep_expired_workspaces_at(&self, now: SystemTime) -> io::Result<SweepReport> {
        match self.config.expiry {
            Some(expiry) => workspace::sweep(&self.config.root, expiry, now),
            None => Ok(SweepReport::default()),
        }
    }
}

/// Checks that a host path can be mounted with [`SandboxPlugin::read_only_path`] in a
/// sandbox whose workspaces are under `root`.
///
/// # Errors
///
/// Returns why the path can't be mounted: it is relative or contains `..`; it is `/`,
/// `/tmp`, or `/proc`, `/dev` or `/workspace` or a path under them, which the sandbox mounts
/// itself; or it holds `root` or lies inside it, which would show agents each other's
/// workspaces.
pub fn check_read_only_path(root: &Path, path: &Path) -> Result<(), String> {
    if !path.is_absolute() {
        return Err(format!(
            "sandbox read-only path '{}' must be absolute",
            path.display()
        ));
    }
    if path.components().any(|c| c == Component::ParentDir) {
        return Err(format!(
            "sandbox read-only path '{}' must not contain '..'",
            path.display()
        ));
    }
    if path == Path::new("/") || path == Path::new("/tmp") {
        return Err(format!(
            "sandbox read-only path '{}' would hide the sandbox's own files; mount a \
             directory below it instead",
            path.display()
        ));
    }
    if let Some(owned) = ["/proc", "/dev", "/workspace"]
        .into_iter()
        .find(|dir| path.starts_with(dir))
    {
        return Err(format!(
            "sandbox read-only path '{}' is under {owned}, which the sandbox mounts itself",
            path.display()
        ));
    }
    let root = std::path::absolute(root).unwrap_or_else(|_| root.to_path_buf());
    if root.starts_with(path) || path.starts_with(&root) {
        return Err(format!(
            "sandbox read-only path '{}' overlaps the workspace root '{}', which would show \
             agents each other's workspaces",
            path.display(),
            root.display()
        ));
    }
    Ok(())
}

impl Plugin for SandboxPlugin {
    fn name(&self) -> &str {
        &self.config.name
    }

    fn description(&self) -> &str {
        if self.config.network {
            "A private workspace per agent, with file tools and bash in a bubblewrap sandbox with network access."
        } else {
            "A private workspace per agent, with file tools and bash in a bubblewrap sandbox."
        }
    }

    fn on_instance_deleted(
        &self,
        instance: &InstanceId,
    ) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        self.remove_workspace(instance)?;
        Ok(())
    }

    fn register(&self, plugin: &mut PluginRegistrar) {
        let sandbox = Arc::new(Sandbox {
            config: self.config.clone(),
            prepared: OnceCell::new(),
            cgroup_counter: AtomicU64::new(0),
        });
        let (bash_trust, bash_permission) = if sandbox.config.network {
            (TrustLevel::UntrustedExternal, Permission::AskIfMutating)
        } else {
            (TrustLevel::Trusted, Permission::Allow)
        };
        let s = sandbox.clone();
        plugin.tool(
            tool_fn("bash", move |args: BashArgs, cx: ToolCx| {
                let s = s.clone();
                async move { s.bash(args, cx).await }
            })
            .mutating()
            .permission(bash_permission)
            .trust(bash_trust),
        );
        let s = sandbox.clone();
        plugin.tool(
            tool_fn("read_file", move |args: ReadFileArgs, cx: ToolCx| {
                let s = s.clone();
                async move {
                    let offset = args.offset.unwrap_or(1).max(1);
                    let limit = args.limit.unwrap_or(DEFAULT_READ_LINES).max(1);
                    s.with_workspace(&cx, &args.path, move |dir, path, _| {
                        read_file(dir, path, offset, limit)
                    })
                    .await
                }
            })
            .read_only(),
        );
        let s = sandbox.clone();
        plugin.tool(
            tool_fn("write_file", move |args: WriteFileArgs, cx: ToolCx| {
                let s = s.clone();
                async move {
                    let content = args.content;
                    s.with_workspace(&cx, &args.path, move |dir, path, quota| {
                        write_file(dir, path, &content, quota)
                    })
                    .await
                }
            })
            .mutating()
            .permission(Permission::Allow),
        );
        let s = sandbox.clone();
        plugin.tool(
            tool_fn("edit_file", move |args: EditFileArgs, cx: ToolCx| {
                let s = s.clone();
                async move {
                    let (old, new) = (args.old_string, args.new_string);
                    s.with_workspace(&cx, &args.path, move |dir, path, quota| {
                        edit_file(dir, path, &old, &new, quota)
                    })
                    .await
                }
            })
            .mutating()
            .permission(Permission::Allow),
        );
        let s = sandbox.clone();
        plugin.tool(
            tool_fn("list_files", move |args: ListFilesArgs, cx: ToolCx| {
                let s = s.clone();
                async move {
                    let recursive = args.recursive.unwrap_or(false);
                    let path = args.path.unwrap_or_else(|| ".".into());
                    s.with_workspace(&cx, &path, move |dir, path, _| {
                        list_files(dir, path, recursive)
                    })
                    .await
                }
            })
            .read_only(),
        );
        plugin.instructions(sandbox.instructions());
    }
}

/// Run a shell command in your sandboxed workspace and get its exit code and combined output.
#[derive(Deserialize, JsonSchema)]
struct BashArgs {
    /// Command for `bash -lc`. It starts in /workspace.
    command: String,
    /// Seconds before the command is stopped. Capped by the sandbox's limit.
    #[serde(default)]
    timeout_secs: Option<u64>,
}

/// Read a UTF-8 text file from your workspace.
#[derive(Deserialize, JsonSchema)]
struct ReadFileArgs {
    /// Path relative to the workspace, or starting with /workspace/.
    path: String,
    /// First line to return, counting from 1.
    #[serde(default)]
    offset: Option<usize>,
    /// Most lines to return. Defaults to 2000.
    #[serde(default)]
    limit: Option<usize>,
}

/// Create or overwrite a file in your workspace, creating parent directories as needed.
#[derive(Deserialize, JsonSchema)]
struct WriteFileArgs {
    /// Path relative to the workspace, or starting with /workspace/.
    path: String,
    /// Full new content of the file.
    content: String,
}

/// Replace one exact occurrence of a string in a workspace file.
#[derive(Deserialize, JsonSchema)]
struct EditFileArgs {
    /// Path relative to the workspace, or starting with /workspace/.
    path: String,
    /// Exact text to replace. It must occur exactly once in the file.
    old_string: String,
    /// Replacement text.
    new_string: String,
}

/// List files in a workspace directory. Directories end with `/` and symlinks with `@`.
#[derive(Deserialize, JsonSchema)]
struct ListFilesArgs {
    /// Directory relative to the workspace. Defaults to the workspace itself.
    #[serde(default)]
    path: Option<String>,
    /// List subdirectories too.
    #[serde(default)]
    recursive: Option<bool>,
}

struct Sandbox {
    config: SandboxConfig,
    prepared: OnceCell<Prepared>,
    cgroup_counter: AtomicU64,
}

struct Prepared {
    base_args: Vec<OsString>,
    preamble: String,
}

struct Quota<'a> {
    dir: &'a Path,
    limit: Option<u64>,
}

impl Quota<'_> {
    fn check(&self, ws: &Dir, path: &Path, new_len: u64) -> Result<(), ToolError> {
        let Some(limit) = self.limit else {
            return Ok(());
        };
        let used = workspace::disk_usage(self.dir)
            .map_err(|e| ToolError::model(format!("cannot measure the workspace: {e}")))?;
        let replaced = ws
            .symlink_metadata(path)
            .ok()
            .filter(|meta| meta.is_file())
            .map_or(0, |meta| meta.len());
        let after = used.saturating_sub(replaced).saturating_add(new_len);
        if after <= limit {
            return Ok(());
        }
        Err(ToolError::model(format!(
            "workspace quota exceeded: writing {} would bring the workspace to {}, over its \
             quota of {} ({} used now). Delete files you no longer need with bash, then try again.",
            path.display(),
            format_bytes(after),
            format_bytes(limit),
            format_bytes(used)
        )))
    }
}

enum Ending {
    Exited(std::process::ExitStatus),
    TimedOut,
    Cancelled,
}

impl Sandbox {
    fn instructions(&self) -> String {
        let network = if self.config.network {
            "Commands can use the network."
        } else {
            "Commands have no network access."
        };
        let mut text = format!(
            "You have a private workspace that keeps its files between turns. Use `read_file`, \
             `write_file`, `edit_file` and `list_files` with paths relative to it; they also \
             accept paths starting with /workspace/. `bash` runs a command with `bash -lc` in an \
             isolated sandbox that starts in /workspace. Only /workspace is kept: the rest of \
             the system is read-only and /tmp is emptied after each command. {network} A \
             command is stopped after {} seconds and can't read input, so don't start \
             interactive programs or servers. Prefer `edit_file` for small changes to a file.",
            self.config.timeout.as_secs()
        );
        if let Some(limits) = self.config.limits.describe() {
            text.push_str(&format!(" Each command may use at most {limits}."));
        }
        if let Some(quota) = self.config.quota {
            text.push_str(&format!(
                " The workspace holds at most {}; writes beyond that are refused, so delete \
                 files you no longer need.",
                format_bytes(quota)
            ));
        }
        if let Some(expiry) = self.config.expiry {
            let days = expiry.as_secs() / 86_400;
            let span = match days {
                0 => format!("{} hours", (expiry.as_secs() / 3600).max(1)),
                1 => "1 day".into(),
                n => format!("{n} days"),
            };
            text.push_str(&format!(" A workspace left unused for {span} is deleted."));
        }
        text
    }

    async fn lease(&self, instance: &InstanceId) -> Result<WorkspaceLease, ToolError> {
        let root = self.config.root.clone();
        let instance = instance.clone();
        tokio::task::spawn_blocking(move || workspace::acquire(&root, &instance))
            .await
            .map_err(|e| ToolError::fatal(format!("workspace task failed: {e}")))?
            .map_err(|e| ToolError::model(format!("cannot open the workspace: {e}")))
    }

    async fn with_workspace<T, F>(
        self: &Arc<Self>,
        cx: &ToolCx,
        raw_path: &str,
        op: F,
    ) -> Result<T, ToolError>
    where
        T: Send + 'static,
        F: FnOnce(&Dir, &Path, &Quota<'_>) -> Result<T, ToolError> + Send + 'static,
    {
        let path = workspace_path(raw_path)?;
        let root = self.config.root.clone();
        let limit = self.config.quota;
        let instance = cx.instance_id.clone();
        tokio::task::spawn_blocking(move || {
            let lease = workspace::acquire(&root, &instance)
                .map_err(|e| ToolError::model(format!("cannot open the workspace: {e}")))?;
            let dir = Dir::open_ambient_dir(lease.path(), ambient_authority())
                .map_err(|e| ToolError::model(format!("cannot open the workspace: {e}")))?;
            let quota = Quota {
                dir: lease.path(),
                limit,
            };
            op(&dir, &path, &quota)
        })
        .await
        .map_err(|e| ToolError::fatal(format!("workspace task failed: {e}")))?
    }

    fn bwrap(&self) -> Result<PathBuf, ToolError> {
        let configured = &self.config.bwrap;
        let found = if configured.components().count() > 1 || configured.is_absolute() {
            configured.is_file().then(|| configured.clone())
        } else {
            std::env::var_os("PATH").and_then(|paths| {
                std::env::split_paths(&paths)
                    .map(|dir| dir.join(configured))
                    .find(|candidate| candidate.is_file())
            })
        };
        found.ok_or_else(|| {
            ToolError::model(format!(
                "sandbox unavailable: bubblewrap was not found at '{}'. Install it \
                 (`apt install bubblewrap`, `dnf install bubblewrap` or `pacman -S bubblewrap`) \
                 or configure the sandbox's bwrap path. Commands are never run unsandboxed.",
                configured.display()
            ))
        })
    }

    fn base_args(&self, sized_tmpfs: bool) -> Vec<OsString> {
        let mut args: Vec<OsString> = Vec::new();
        let mut push = |items: &[&str]| args.extend(items.iter().map(OsString::from));
        push(&[
            "--unshare-all",
            "--die-with-parent",
            "--new-session",
            "--clearenv",
            "--cap-drop",
            "ALL",
            "--hostname",
            "sandbox",
            "--setenv",
            "PATH",
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
            "--setenv",
            "HOME",
            "/workspace",
            "--setenv",
            "LANG",
            "C.UTF-8",
            "--setenv",
            "TERM",
            "dumb",
            "--setenv",
            "TMPDIR",
            "/tmp",
            "--ro-bind",
            "/usr",
            "/usr",
        ]);
        if self.config.network {
            push(&["--share-net"]);
        }
        for dir in SYSTEM_DIRS {
            let path = Path::new(dir);
            match std::fs::symlink_metadata(path) {
                Ok(meta) if meta.file_type().is_symlink() => {
                    if let Ok(target) = std::fs::read_link(path) {
                        args.push("--symlink".into());
                        args.push(target.into_os_string());
                        args.push(path.into());
                    }
                }
                Ok(meta) if meta.is_dir() => {
                    args.extend(["--ro-bind".into(), path.into(), path.into()]);
                }
                _ => {}
            }
        }
        let network_files: &[&str] = if self.config.network {
            NETWORK_FILES
        } else {
            &[]
        };
        for file in SYSTEM_FILES.iter().chain(network_files) {
            args.extend(["--ro-bind-try".into(), (*file).into(), (*file).into()]);
        }
        args.extend(["--proc", "/proc", "--dev", "/dev"].map(OsString::from));
        let tmpfs_size = self
            .config
            .limits
            .memory
            .filter(|_| sized_tmpfs)
            .map(|bytes| OsString::from(bytes.to_string()));
        for dest in ["/dev/shm", "/tmp"] {
            if let Some(size) = &tmpfs_size {
                args.extend(["--size".into(), size.clone()]);
            }
            args.extend(["--tmpfs".into(), dest.into()]);
            if dest == "/dev/shm" {
                args.extend(["--remount-ro", "/dev"].map(OsString::from));
            }
        }
        for path in &self.config.read_only_paths {
            args.extend([
                "--ro-bind".into(),
                path.clone().into_os_string(),
                path.clone().into_os_string(),
            ]);
        }
        args
    }

    async fn prepare(&self, bwrap: &Path) -> Result<&Prepared, ToolError> {
        self.prepared
            .get_or_try_init(|| async {
                if let Some(parent) = &self.config.cgroup {
                    check_cgroup_parent(parent, &self.config.limits)?;
                }
                let sized_tmpfs = bwrap_supports_size(bwrap).await;
                let prepared = Prepared {
                    base_args: self.base_args(sized_tmpfs),
                    preamble: limits::preamble(&self.config.limits, &HostLimits::read()),
                };
                let mut cmd = tokio::process::Command::new(bwrap);
                cmd.args(&prepared.base_args)
                    .args(["--remount-ro", "/", "--", "/bin/bash", "-c"])
                    .arg(&prepared.preamble)
                    .args(["borril-sandbox", "true"])
                    .env_clear()
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::piped())
                    .kill_on_drop(true);
                let child = cmd.spawn().map_err(|e| spawn_error(bwrap, e))?;
                let output = tokio::time::timeout(PROBE_TIMEOUT, child.wait_with_output())
                    .await
                    .map_err(|_| {
                        ToolError::model("sandbox unavailable: bubblewrap did not start in time")
                    })?
                    .map_err(|e| spawn_error(bwrap, e))?;
                if output.status.success() {
                    return Ok(prepared);
                }
                let stderr = String::from_utf8_lossy(&output.stderr);
                if stderr.contains(LIMITS_FAILED) {
                    return Err(ToolError::model(
                        "sandbox unavailable: the sandbox could not apply its resource limits. \
                         Commands are never run without their limits.",
                    ));
                }
                Err(ToolError::model(format!(
                    "sandbox unavailable: bubblewrap could not create a sandbox ({}). It needs \
                     unprivileged user namespaces: set the sysctl \
                     kernel.unprivileged_userns_clone=1, or on Ubuntu 24.04 and later \
                     kernel.apparmor_restrict_unprivileged_userns=0 or an AppArmor profile for \
                     bwrap; in a container, allow it to create namespaces. Commands are never \
                     run unsandboxed.",
                    stderr.trim()
                )))
            })
            .await
    }

    async fn bash(self: Arc<Self>, args: BashArgs, cx: ToolCx) -> Result<Value, ToolError> {
        let bwrap = self.bwrap()?;
        let prepared = self.prepare(&bwrap).await?;
        let lease = self.lease(&cx.instance_id).await?;
        let limits = self.config.limits;

        let timeout = args
            .timeout_secs
            .map(|secs| Duration::from_secs(secs.max(1)))
            .unwrap_or(self.config.timeout)
            .min(self.config.timeout);
        let cgroup = match &self.config.cgroup {
            Some(parent) => Some(CommandCgroup::create(
                parent,
                &limits,
                &self.cgroup_counter,
            )?),
            None => None,
        };
        let (reader, writer) = io::pipe()
            .map_err(|e| ToolError::fatal(format!("cannot create an output pipe: {e}")))?;
        let writer_clone = writer
            .try_clone()
            .map_err(|e| ToolError::fatal(format!("cannot create an output pipe: {e}")))?;
        let mut cmd = match &cgroup {
            Some(cgroup) => {
                let mut cmd = tokio::process::Command::new("/bin/sh");
                cmd.arg("-c")
                    .arg(cgroup_join_script())
                    .arg("borril-sandbox")
                    .arg(cgroup.procs())
                    .arg(&bwrap);
                cmd
            }
            None => tokio::process::Command::new(&bwrap),
        };
        cmd.args(&prepared.base_args)
            .arg("--bind")
            .arg(lease.path())
            .arg("/workspace")
            .args(["--chdir", "/workspace", "--remount-ro", "/", "--"])
            .args(["/bin/bash", "-c"])
            .arg(&prepared.preamble)
            .arg("borril-sandbox")
            .arg(&args.command)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(writer_clone)
            .stderr(writer)
            .kill_on_drop(true);
        let spawned = cmd.spawn();
        drop(cmd);
        let mut child = match spawned {
            Ok(child) => child,
            Err(e) => {
                if let Some(cgroup) = cgroup {
                    cgroup.remove().await;
                }
                return Err(spawn_error(&bwrap, e));
            }
        };
        let max_output = self.config.max_output;
        let collector = tokio::task::spawn_blocking(move || collect_output(reader, max_output));

        let ending = tokio::select! {
            status = child.wait() => match status {
                Ok(status) => Ending::Exited(status),
                Err(e) => return Err(ToolError::fatal(format!("waiting for bash failed: {e}"))),
            },
            () = tokio::time::sleep(timeout) => Ending::TimedOut,
            () = cx.cancel.cancelled() => Ending::Cancelled,
        };
        if !matches!(ending, Ending::Exited(_)) {
            if let Some(cgroup) = &cgroup {
                cgroup.kill();
            }
            let _ = child.kill().await;
        }
        let output = collector
            .await
            .map_err(|e| ToolError::fatal(format!("reading command output failed: {e}")))?;
        let events = cgroup.as_ref().map(CommandCgroup::events);
        if let Some(cgroup) = cgroup {
            cgroup.remove().await;
        }

        let mut notes: Vec<String> = Vec::new();
        let mut result = match ending {
            Ending::Exited(status) => {
                let code = status.code();
                if code == Some(SETUP_FAILED_EXIT)
                    && (output.contains(LIMITS_FAILED) || output.contains(CGROUP_FAILED))
                {
                    return Err(ToolError::model(format!(
                        "sandbox unavailable: {}. Commands are never run without their limits.",
                        output.trim()
                    )));
                }
                let mut result = json!({ "exit_code": code });
                if let Some(signal) = status.signal() {
                    result["signal"] = json!(signal);
                }
                let found = diagnose(&limits, code, &output, events);
                if !found.is_empty() {
                    notes.extend(found.iter().map(|d| format!("limit: {}", d.message)));
                    result["limits"] = diagnoses_json(&found);
                }
                result
            }
            Ending::TimedOut => {
                notes.push(format!(
                    "command stopped after {} seconds",
                    timeout.as_secs()
                ));
                json!({ "exit_code": null, "timed_out": true })
            }
            Ending::Cancelled => {
                notes.push("command stopped because the call was cancelled".into());
                json!({ "exit_code": null, "cancelled": true })
            }
        };

        if let Some(quota) = self.config.quota {
            let dir = lease.path().to_path_buf();
            let used = tokio::task::spawn_blocking(move || workspace::disk_usage(&dir))
                .await
                .map_err(|e| ToolError::fatal(format!("workspace task failed: {e}")))?
                .map_err(|e| ToolError::model(format!("cannot measure the workspace: {e}")))?;
            if used > quota {
                notes.push(format!(
                    "workspace quota exceeded: the workspace holds {}, over its quota of {}. \
                     Delete files you no longer need; writes are refused until it is under",
                    format_bytes(used),
                    format_bytes(quota)
                ));
                result["workspace"] = json!({
                    "used_bytes": used,
                    "quota_bytes": quota,
                    "over_quota": true,
                });
            }
        }
        drop(lease);

        let mut output = output;
        for note in notes {
            output.push_str(&format!("\n[{note}]"));
        }
        result["output"] = json!(output);
        Ok(result)
    }
}

async fn bwrap_supports_size(bwrap: &Path) -> bool {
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

fn spawn_error(bwrap: &Path, err: io::Error) -> ToolError {
    if err.kind() == io::ErrorKind::NotFound {
        ToolError::model(format!(
            "sandbox unavailable: bubblewrap was not found at '{}'. Install it \
             (`apt install bubblewrap`, `dnf install bubblewrap` or `pacman -S bubblewrap`) or \
             configure the sandbox's bwrap path. Commands are never run unsandboxed.",
            bwrap.display()
        ))
    } else {
        ToolError::model(format!(
            "sandbox unavailable: cannot start bubblewrap at '{}': {err}",
            bwrap.display()
        ))
    }
}

fn workspace_path(raw: &str) -> Result<PathBuf, ToolError> {
    let trimmed = raw.trim();
    let relative = match trimmed.strip_prefix("/workspace") {
        Some("") => "",
        Some(rest) if rest.starts_with('/') => rest.trim_start_matches('/'),
        _ => trimmed,
    };
    if relative.starts_with('/') {
        return Err(ToolError::model(format!(
            "'{raw}' is outside the workspace; use a relative path or one starting with /workspace/"
        )));
    }
    let path = Path::new(relative);
    if path.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err(ToolError::model(format!(
            "'{raw}' uses '..'; paths must stay inside the workspace"
        )));
    }
    Ok(if relative.is_empty() {
        PathBuf::from(".")
    } else {
        path.to_path_buf()
    })
}

fn io_error(path: &Path, err: io::Error) -> ToolError {
    ToolError::model(format!("{}: {err}", path.display()))
}

fn read_text(dir: &Dir, path: &Path) -> Result<String, ToolError> {
    let meta = dir.metadata(path).map_err(|e| io_error(path, e))?;
    if !meta.is_file() {
        return Err(ToolError::model(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(ToolError::model(format!(
            "{} is larger than {MAX_FILE_BYTES} bytes; inspect it with bash instead",
            path.display()
        )));
    }
    let bytes = dir.read(path).map_err(|e| io_error(path, e))?;
    String::from_utf8(bytes)
        .map_err(|_| ToolError::model(format!("{} is not UTF-8 text", path.display())))
}

fn read_file(dir: &Dir, path: &Path, offset: usize, limit: usize) -> Result<Value, ToolError> {
    let text = read_text(dir, path)?;
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let total = lines.len();
    if offset > total.max(1) {
        return Err(ToolError::model(format!(
            "offset {offset} is past the end of {} ({total} lines)",
            path.display()
        )));
    }
    let mut content = String::new();
    let mut end = offset - 1;
    for line in lines.iter().skip(offset - 1).take(limit) {
        if !content.is_empty() && content.len() + line.len() > MAX_READ_BYTES {
            break;
        }
        content.push_str(line);
        end += 1;
    }
    let mut result = json!({
        "path": path,
        "content": content,
        "start_line": offset,
        "end_line": end,
        "total_lines": total,
    });
    if end < total {
        result["next_offset"] = json!(end + 1);
    }
    Ok(result)
}

fn write_file(
    dir: &Dir,
    path: &Path,
    content: &str,
    quota: &Quota<'_>,
) -> Result<Value, ToolError> {
    quota.check(dir, path, content.len() as u64)?;
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        dir.create_dir_all(parent)
            .map_err(|e| io_error(parent, e))?;
    }
    dir.write(path, content).map_err(|e| io_error(path, e))?;
    Ok(json!({ "path": path, "bytes_written": content.len() }))
}

fn edit_file(
    dir: &Dir,
    path: &Path,
    old: &str,
    new: &str,
    quota: &Quota<'_>,
) -> Result<Value, ToolError> {
    if old.is_empty() {
        return Err(ToolError::model("old_string must not be empty"));
    }
    let text = read_text(dir, path)?;
    match text.matches(old).count() {
        0 => Err(ToolError::model(format!(
            "old_string was not found in {}",
            path.display()
        ))),
        1 => {
            let updated = text.replacen(old, new, 1);
            quota.check(dir, path, updated.len() as u64)?;
            dir.write(path, &updated).map_err(|e| io_error(path, e))?;
            Ok(json!({ "path": path, "replaced": 1 }))
        }
        n => Err(ToolError::model(format!(
            "old_string occurs {n} times in {}; include more surrounding text so it matches once",
            path.display()
        ))),
    }
}

fn list_files(dir: &Dir, path: &Path, recursive: bool) -> Result<Value, ToolError> {
    let start = if path == Path::new(".") {
        dir.try_clone().map_err(|e| io_error(path, e))?
    } else {
        dir.open_dir(path).map_err(|e| io_error(path, e))?
    };
    let mut entries = Vec::new();
    let mut truncated = false;
    let mut pending: VecDeque<(Dir, PathBuf, usize)> = VecDeque::new();
    pending.push_back((start, PathBuf::new(), 0));
    while let Some((current, prefix, depth)) = pending.pop_front() {
        let mut children: Vec<_> = current
            .entries()
            .map_err(|e| io_error(path, e))?
            .filter_map(Result::ok)
            .collect();
        children.sort_by_key(|e| e.file_name());
        for child in children {
            if entries.len() >= MAX_LIST_ENTRIES {
                truncated = true;
                break;
            }
            let name = prefix.join(child.file_name());
            let Ok(kind) = child.file_type() else {
                continue;
            };
            let shown = name.to_string_lossy().into_owned();
            if kind.is_symlink() {
                entries.push(format!("{shown}@"));
            } else if kind.is_dir() {
                entries.push(format!("{shown}/"));
                if recursive {
                    if depth + 1 >= MAX_LIST_DEPTH {
                        truncated = true;
                    } else if let Ok(sub) = child.open_dir() {
                        pending.push_back((sub, name, depth + 1));
                    }
                }
            } else {
                entries.push(shown);
            }
        }
        if truncated && entries.len() >= MAX_LIST_ENTRIES {
            break;
        }
    }
    Ok(json!({ "path": path, "entries": entries, "truncated": truncated }))
}

fn collect_output(mut reader: impl Read, max: usize) -> String {
    let head_cap = max / 2;
    let tail_cap = max - head_cap;
    let mut head: Vec<u8> = Vec::new();
    let mut tail: VecDeque<u8> = VecDeque::new();
    let mut total = 0usize;
    let mut buf = [0u8; 8192];
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        total += n;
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
        return String::from_utf8_lossy(&head).into_owned();
    }
    format!(
        "{}\n[output truncated: {} of {total} bytes omitted]\n{}",
        String::from_utf8_lossy(&head),
        total - head.len() - tail.len(),
        String::from_utf8_lossy(&tail)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_paths_stay_relative() {
        assert_eq!(workspace_path("a/b.txt").unwrap(), PathBuf::from("a/b.txt"));
        assert_eq!(
            workspace_path("/workspace/a.txt").unwrap(),
            PathBuf::from("a.txt")
        );
        assert_eq!(workspace_path("/workspace").unwrap(), PathBuf::from("."));
        assert_eq!(workspace_path("").unwrap(), PathBuf::from("."));
        assert!(workspace_path("/etc/passwd").is_err());
        assert!(workspace_path("/workspaces/x").is_err());
        assert!(workspace_path("../x").is_err());
        assert!(workspace_path("a/../../x").is_err());
    }

    #[test]
    fn workspace_dirs_are_hashed_per_instance() {
        let root = Path::new("/r");
        let a = workspace::workspace_dir(root, &InstanceId::new("t", "../../etc"));
        let b = workspace::workspace_dir(root, &InstanceId::new("t", "other"));
        assert_ne!(a, b);
        assert_eq!(a.parent(), Some(root));
        assert_eq!(a.file_name().unwrap().len(), 64);
    }

    #[test]
    fn read_only_paths_are_mounted_after_the_sandbox_tmp() {
        let plugin = SandboxPlugin::new("/r").read_only_path("/tmp/project");
        let sandbox = Sandbox {
            config: plugin.config.clone(),
            prepared: OnceCell::new(),
            cgroup_counter: AtomicU64::new(0),
        };
        let args = sandbox.base_args(true);
        let position = |flag: &str, value: &str| {
            args.windows(2)
                .position(|pair| pair[0] == flag && pair[1] == value)
                .unwrap_or_else(|| panic!("no {flag} {value} in {args:?}"))
        };
        assert!(position("--tmpfs", "/tmp") < position("--ro-bind", "/tmp/project"));
    }

    #[test]
    fn read_only_paths_the_sandbox_owns_are_refused() {
        let root = Path::new("/srv/borril/workspaces");
        assert!(check_read_only_path(root, Path::new("/opt/tools")).is_ok());
        assert!(check_read_only_path(root, Path::new("/tmp/project")).is_ok());
        assert!(check_read_only_path(root, Path::new("/srv/borril/projects")).is_ok());
        for bad in [
            "relative",
            "/",
            "/tmp",
            "/tmp/../proc",
            "/proc/1",
            "/dev/null",
            "/workspace/a",
            "/srv/borril",
            "/srv/borril/workspaces",
            "/srv/borril/workspaces/abc",
        ] {
            assert!(check_read_only_path(root, Path::new(bad)).is_err(), "{bad}");
        }
        let refused = std::panic::catch_unwind(|| SandboxPlugin::new("/r").read_only_path("/dev"));
        assert!(refused.is_err());
    }

    #[test]
    fn long_output_keeps_head_and_tail() {
        let short = collect_output(&b"hello"[..], 256);
        assert_eq!(short, "hello");
        let data: Vec<u8> = (0..10_000).map(|i| b'a' + (i % 26) as u8).collect();
        let out = collect_output(&data[..], 1000);
        assert!(out.starts_with("abcde"));
        assert!(out.contains("[output truncated: 9000 of 10000 bytes omitted]"));
        assert!(out.ends_with(std::str::from_utf8(&data[9500..]).unwrap()));
    }
}
