mod limits;
mod workspace;

pub use limits::SandboxLimits;
pub use workspace::{SweepReport, WorkspaceLease};

use crate::bwrap::{self, ProbeError};
use crate::filetools::{
    self, LineRange, ListCollector, MAX_LIST_ENTRIES, ReadCollector, ReadMode, ReplaceError,
    SNIFF_BYTES, TextReadOptions, looks_binary, validate_read_mode, with_diff, workspace_path,
};
use crate::fsutil::write_atomic_in_dir;
use async_trait::async_trait;
use borril_kernel::{InstanceId, Permission, TrustLevel};
use borril_runtime::text_edit::{TextReplacement, match_line_endings};
use borril_runtime::{
    FileRoot, FileRootContent, Plugin, PluginRegistrar, ToolCx, ToolDetail, ToolError, ToolOutput,
    is_notebook_path, tool_fn,
};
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
use std::io::{self, BufRead, BufReader, Read};
use std::os::unix::process::ExitStatusExt;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::{Duration, SystemTime};
use tokio::sync::OnceCell;
use workspace::UsageCache;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(25);
const DEFAULT_MAX_OUTPUT: usize = 32 * 1024;
const DEFAULT_QUOTA: u64 = 1 << 30;
const DEFAULT_EXPIRY: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_READ_BYTES: usize = 64 * 1024;
const DEFAULT_READ_LINES: usize = 2000;
const MAX_LIST_DEPTH: usize = 8;
const COVERED_NOTEBOOK_TOOLS: &[&str] = &["read", "write", "edit", "list"];
const UNSUPPORTED_PLATFORM: &str = "sandbox unavailable: the sandbox plugin isolates commands \
     with bubblewrap and Linux namespaces, which this system doesn't have, so its bash runs \
     only on Linux. The file tools still work. Commands are never run unsandboxed.";

struct SandboxFileRoot {
    sandbox: Arc<Sandbox>,
}

#[async_trait]
impl FileRoot for SandboxFileRoot {
    fn label(&self) -> &str {
        "/workspace"
    }

    fn covered_notebook_tools(&self) -> &'static [&'static str] {
        COVERED_NOTEBOOK_TOOLS
    }

    fn write_tool(&self) -> &'static str {
        "write_file"
    }

    fn write_permission(&self) -> Permission {
        Permission::Allow
    }

    fn same_path(&self, _cx: &ToolCx, a: &str, b: &str) -> Result<bool, ToolError> {
        Ok(workspace_path(a)? == workspace_path(b)?)
    }

    async fn read_text(
        &self,
        cx: &ToolCx,
        path: &str,
        max_bytes: usize,
        _for_move: bool,
    ) -> Result<String, ToolError> {
        let limit = (max_bytes as u64).min(MAX_FILE_BYTES);
        self.sandbox
            .with_workspace(cx, path, move |dir, path, _| {
                let shown = path.display().to_string();
                let meta = dir.metadata(path).map_err(|e| io_error(path, e))?;
                if !meta.is_file() {
                    return Err(ToolError::model(format!("{shown} is not a regular file")));
                }
                if meta.len() > limit {
                    return Err(ToolError::model(format!(
                        "{shown} is {} bytes, over the {limit} byte transfer limit",
                        meta.len()
                    )));
                }
                let bytes = dir.read(path).map_err(|e| io_error(path, e))?;
                if looks_binary(&bytes) {
                    return Err(ToolError::model(format!(
                        "{shown} is a binary file and cannot be copied as UTF-8 text"
                    )));
                }
                String::from_utf8(bytes)
                    .map_err(|_| ToolError::model(format!("{shown} is not UTF-8 text")))
            })
            .await
    }

    async fn read_for_send(
        &self,
        cx: &ToolCx,
        path: &str,
        max_bytes: usize,
    ) -> Result<FileRootContent, ToolError> {
        let limit = (max_bytes as u64).min(MAX_FILE_BYTES);
        self.sandbox
            .with_workspace(cx, path, move |dir, path, _| {
                let shown = path.display().to_string();
                let meta = dir.metadata(path).map_err(|e| io_error(path, e))?;
                if !meta.is_file() {
                    return Err(ToolError::model(format!("{shown} is not a regular file")));
                }
                if meta.len() > limit {
                    return Err(ToolError::model(format!(
                        "{shown} is {} bytes, over the {limit} byte send_file limit",
                        meta.len()
                    )));
                }
                let bytes = dir.read(path).map_err(|e| io_error(path, e))?;
                if !looks_binary(&bytes)
                    && let Ok(text) = String::from_utf8(bytes.clone())
                {
                    return Ok(FileRootContent::Text(text));
                }
                Ok(FileRootContent::Binary(bytes))
            })
            .await
    }

    async fn write_text(
        &self,
        cx: &ToolCx,
        path: &str,
        content: &str,
    ) -> Result<ToolOutput, ToolError> {
        let content = content.to_string();
        self.sandbox
            .with_workspace(cx, path, move |dir, path, quota| {
                write_file(dir, path, &content, false, quota)
            })
            .await
    }

    async fn remove_file(&self, cx: &ToolCx, path: &str) -> Result<(), ToolError> {
        self.sandbox
            .with_workspace(cx, path, move |dir, path, quota| {
                let shown = path.display().to_string();
                let meta = dir.metadata(path).map_err(|e| io_error(path, e))?;
                if !meta.is_file() {
                    return Err(ToolError::model(format!("{shown} is not a regular file")));
                }
                dir.remove_file(path).map_err(|e| io_error(path, e))?;
                quota.invalidate();
                Ok(())
            })
            .await
    }
}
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
            usage_cache: Arc::new(UsageCache::default()),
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
                    if is_notebook_path(&args.path)
                        && let Some(nb) = cx.notebook()
                    {
                        return nb
                            .read_with(
                                &args.path,
                                args.offset,
                                args.limit,
                                args.tail,
                                args.ranges.as_deref(),
                                args.outline,
                            )
                            .await;
                    }
                    let mode = validate_read_mode(
                        args.offset,
                        args.limit,
                        args.tail,
                        args.ranges.as_deref(),
                        args.outline,
                        DEFAULT_READ_LINES,
                    )?;
                    s.with_workspace(&cx, &args.path, move |dir, path, _| {
                        read_file(dir, path, mode)
                    })
                    .await
                }
            })
            .read_only()
            .untrusted(),
        );
        let s = sandbox.clone();
        plugin.tool(
            tool_fn("write_file", move |args: WriteFileArgs, cx: ToolCx| {
                let s = s.clone();
                async move {
                    if is_notebook_path(&args.path)
                        && let Some(nb) = cx.notebook()
                    {
                        return nb.write_with(&args.path, &args.content, args.append).await;
                    }
                    let content = args.content;
                    let append = args.append;
                    s.with_workspace(&cx, &args.path, move |dir, path, quota| {
                        write_file(dir, path, &content, append, quota)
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
                    if is_notebook_path(&args.path)
                        && let Some(nb) = cx.notebook()
                    {
                        let rep = TextReplacement {
                            old_string: args.old_string,
                            new_string: args.new_string,
                            replace_all: args.replace_all,
                        };
                        return nb.edit(&args.path, &rep).await;
                    }
                    let (old, new, replace_all) =
                        (args.old_string, args.new_string, args.replace_all);
                    s.with_workspace(&cx, &args.path, move |dir, path, quota| {
                        edit_file(dir, path, &old, &new, replace_all, quota)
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
                    if args.path.as_deref().is_some_and(is_notebook_path)
                        && let Some(nb) = cx.notebook()
                    {
                        let depth = if args.recursive.unwrap_or(false) {
                            5
                        } else {
                            1
                        };
                        return nb.list(args.path.as_deref(), depth).await;
                    }
                    let recursive = args.recursive.unwrap_or(false);
                    let path = args.path.unwrap_or_else(|| ".".into());
                    s.with_workspace(&cx, &path, move |dir, path, _| {
                        list_files(dir, path, recursive).map(ToolOutput::json)
                    })
                    .await
                }
            })
            .read_only(),
        );
        plugin.file_root(Arc::new(SandboxFileRoot {
            sandbox: sandbox.clone(),
        }));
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

/// Read a UTF-8 text file from your workspace. Pass `tail` to read the last N lines, `ranges` to
/// fetch multiple disjoint line ranges in one call, or `outline: true` to list structural
/// symbols/headings with line numbers.
#[derive(Deserialize, JsonSchema)]
struct ReadFileArgs {
    /// Path relative to the workspace, or starting with /workspace/.
    path: String,
    /// First line to return, counting from 1. Mutually exclusive with `tail`, `ranges`, and
    /// `outline`.
    #[serde(default)]
    offset: Option<usize>,
    /// Most lines to return. Defaults to 2000. Mutually exclusive with `tail`, `ranges`, and
    /// `outline`.
    #[serde(default)]
    limit: Option<usize>,
    /// Read the last N lines of the file. Mutually exclusive with `offset`, `limit`, `ranges`,
    /// and `outline`.
    #[serde(default)]
    tail: Option<usize>,
    /// Disjoint 1-based inclusive line ranges to read in one call. Mutually exclusive with
    /// `offset`, `limit`, `tail`, and `outline`.
    #[serde(default)]
    ranges: Option<Vec<LineRange>>,
    /// Return only structural symbols/headings with their line numbers instead of full text.
    /// Mutually exclusive with `offset`, `limit`, `tail`, and `ranges`.
    #[serde(default)]
    outline: bool,
}

/// Create, overwrite, or append to a file in your workspace, creating parent directories as
/// needed. Set `append: true` to append text without reading the file first.
#[derive(Deserialize, JsonSchema)]
struct WriteFileArgs {
    /// Path relative to the workspace, or starting with /workspace/.
    path: String,
    /// Content to write (or append when `append` is true).
    content: String,
    /// Append `content` to the end of the file instead of overwriting (default false).
    #[serde(default)]
    append: bool,
}

/// Replace exact text in a workspace file.
#[derive(Deserialize, JsonSchema)]
struct EditFileArgs {
    /// Path relative to the workspace, or starting with /workspace/.
    path: String,
    /// Exact text to replace. Must match once unless `replace_all` is true.
    old_string: String,
    /// Replacement text (empty string deletes the matched text).
    new_string: String,
    /// Replace every occurrence of `old_string` (default false).
    #[serde(default)]
    replace_all: bool,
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
    usage_cache: Arc<UsageCache>,
}

struct Prepared {
    base_args: Vec<OsString>,
    preamble: String,
}

enum QuotaUpdate {
    Unchanged,
    Measured(u64),
    Estimated(u64),
    Invalidate,
}

struct Quota<'a> {
    dir: &'a Path,
    limit: Option<u64>,
    cached_used: Option<u64>,
    update: QuotaUpdate,
}

fn estimated_disk_bytes(len: u64) -> u64 {
    if len == 0 {
        0
    } else {
        len.div_ceil(4096).saturating_mul(4096)
    }
}

impl Quota<'_> {
    fn invalidate(&mut self) {
        self.update = QuotaUpdate::Invalidate;
    }

    fn check(&mut self, ws: &Dir, path: &Path, new_len: u64) -> Result<(), ToolError> {
        let Some(limit) = self.limit else {
            return Ok(());
        };
        let replaced = ws
            .symlink_metadata(path)
            .ok()
            .filter(|meta| meta.is_file())
            .map_or(0, |meta| meta.len());
        let new_disk = estimated_disk_bytes(new_len);
        if let Some(cached) = self.cached_used
            && cached <= limit
        {
            let optimistic = cached.saturating_sub(replaced).saturating_add(new_disk);
            if optimistic <= limit {
                self.update = QuotaUpdate::Estimated(optimistic);
                return Ok(());
            }
        }
        let used = workspace::disk_usage(self.dir)
            .map_err(|e| ToolError::model(format!("cannot measure the workspace: {e}")))?;
        self.cached_used = Some(used);
        let after = used.saturating_sub(replaced).saturating_add(new_len);
        if after <= limit {
            self.update =
                QuotaUpdate::Measured(used.saturating_sub(replaced).saturating_add(new_disk));
            return Ok(());
        }
        self.update = QuotaUpdate::Measured(used);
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
        F: FnOnce(&Dir, &Path, &mut Quota<'_>) -> Result<T, ToolError> + Send + 'static,
    {
        let path = workspace_path(raw_path)?;
        let root = self.config.root.clone();
        let limit = self.config.quota;
        let instance = cx.instance_id.clone();
        let cache = self.usage_cache.clone();
        tokio::task::spawn_blocking(move || {
            let mut lease = workspace::acquire(&root, &instance)
                .map_err(|e| ToolError::model(format!("cannot open the workspace: {e}")))?;
            let dir = Dir::open_ambient_dir(lease.path(), ambient_authority())
                .map_err(|e| ToolError::model(format!("cannot open the workspace: {e}")))?;
            let prev = lease.prev_modified();
            let cached_used = cache.get(lease.path(), prev);
            let mut quota = Quota {
                dir: lease.path(),
                limit,
                cached_used,
                update: QuotaUpdate::Unchanged,
            };
            let result = op(&dir, &path, &mut quota);
            let update = quota.update;
            let cached_used = quota.cached_used;
            let mtime = lease.stamp_modified();
            match (&result, update) {
                (_, QuotaUpdate::Invalidate) => cache.invalidate(lease.path()),
                (Ok(_), QuotaUpdate::Measured(used)) => {
                    cache.record_measured(lease.path().to_path_buf(), used, mtime);
                }
                (Ok(_), QuotaUpdate::Estimated(used)) => {
                    cache.record_estimated(lease.path().to_path_buf(), prev, used, mtime);
                }
                (Err(_), QuotaUpdate::Measured(_)) => {
                    if let Some(used) = cached_used {
                        cache.record_measured(lease.path().to_path_buf(), used, mtime);
                    }
                }
                (_, QuotaUpdate::Unchanged) | (Err(_), QuotaUpdate::Estimated(_)) => {
                    cache.refresh_mtime(lease.path(), prev, mtime);
                }
            }
            result
        })
        .await
        .map_err(|e| ToolError::fatal(format!("workspace task failed: {e}")))?
    }

    fn bwrap(&self) -> Result<PathBuf, ToolError> {
        if !cfg!(target_os = "linux") {
            return Err(ToolError::model(UNSUPPORTED_PLATFORM));
        }
        let configured = &self.config.bwrap;
        bwrap::find(configured).ok_or_else(|| {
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
                let sized_tmpfs = bwrap::supports_size(bwrap).await;
                let base_args = self.base_args(sized_tmpfs);
                let preamble = limits::preamble(&self.config.limits, &HostLimits::read());
                let mut args = base_args.clone();
                args.extend(
                    ["--remount-ro", "/", "--", "/bin/bash", "-c"]
                        .into_iter()
                        .map(OsString::from),
                );
                args.push(OsString::from(&preamble));
                args.extend(["borril-sandbox", "true"].into_iter().map(OsString::from));
                let output = match bwrap::run_probe(bwrap, &args, true).await {
                    Ok(output) => output,
                    Err(ProbeError::Spawn(e)) => return Err(spawn_error(bwrap, e)),
                    Err(ProbeError::TimedOut) => {
                        return Err(ToolError::model(
                            "sandbox unavailable: bubblewrap did not start in time",
                        ));
                    }
                };
                if output.status.success() {
                    return Ok(Prepared {
                        base_args,
                        preamble,
                    });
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
        let mut lease = self.lease(&cx.instance_id).await?;
        self.usage_cache.invalidate(lease.path());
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
        let known = cx.known_secret_values().to_vec();
        let collector =
            tokio::task::spawn_blocking(move || collect_output(reader, max_output, &known));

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
            let mtime = lease.stamp_modified();
            self.usage_cache
                .record_measured(lease.path().to_path_buf(), used, mtime);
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

fn io_error(path: &Path, err: io::Error) -> ToolError {
    ToolError::model(format!("{}: {err}", path.display()))
}

fn read_text(dir: &Dir, path: &Path) -> Result<String, ToolError> {
    let meta = dir.metadata(path).map_err(|e| io_error(path, e))?;
    let too_large = |shown: &str| {
        format!("{shown} is larger than {MAX_FILE_BYTES} bytes; inspect it with bash instead")
    };
    let binary = |shown: &str| format!("{shown} is a binary file; it can't be edited as text");
    filetools::read_text_with(
        path,
        meta.is_file(),
        meta.len(),
        |path| path.display().to_string(),
        || dir.read(path).map_err(|e| io_error(path, e)),
        TextReadOptions {
            max_bytes: MAX_FILE_BYTES,
            too_large: &too_large,
            binary: Some(&binary),
        },
    )
}

fn read_file(dir: &Dir, path: &Path, mode: ReadMode) -> Result<ToolOutput, ToolError> {
    let shown = path.display().to_string();
    let meta = dir.metadata(path).map_err(|e| io_error(path, e))?;
    if !meta.is_file() {
        return Err(ToolError::model(format!("{shown} is not a regular file")));
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(ToolError::model(format!(
            "{shown} is larger than {MAX_FILE_BYTES} bytes; inspect it with bash instead"
        )));
    }
    let mut file = dir.open(path).map_err(|e| io_error(path, e))?;
    let mut head = vec![0u8; SNIFF_BYTES];
    let mut filled = 0;
    while filled < head.len() {
        match file.read(&mut head[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) => return Err(io_error(path, e)),
        }
    }
    head.truncate(filled);
    if looks_binary(&head) {
        return Err(ToolError::model(format!(
            "{shown} is a binary file of {} bytes, so it isn't shown",
            meta.len()
        )));
    }
    let mut reader = BufReader::new(io::Cursor::new(head).chain(file));
    match mode {
        ReadMode::Slice {
            start: offset,
            limit,
        } => {
            let end_limit = offset.saturating_add(limit);
            let mut content = String::new();
            let mut total = 0usize;
            let mut end = offset - 1;
            let mut cut_short = false;
            let mut raw_line = Vec::new();
            loop {
                raw_line.clear();
                let n = reader
                    .read_until(b'\n', &mut raw_line)
                    .map_err(|e| io_error(path, e))?;
                if n == 0 {
                    break;
                }
                total += 1;
                let line = std::str::from_utf8(&raw_line)
                    .map_err(|_| ToolError::model(format!("{shown} is not UTF-8 text")))?;
                if total < offset || total >= end_limit || cut_short {
                    continue;
                }
                if !content.is_empty() && content.len() + line.len() > MAX_READ_BYTES {
                    cut_short = true;
                    continue;
                }
                content.push_str(line);
                end = total;
            }
            if offset > total.max(1) {
                return Err(ToolError::model(format!(
                    "offset {offset} is past the end of {shown} ({total} lines)"
                )));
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
            let detail = ToolDetail::File {
                path: shown,
                start_line: (end >= offset).then_some(offset as u64),
                end_line: (end >= offset).then_some(end as u64),
            };
            Ok(ToolOutput::json(result).with_detail(detail))
        }
        mode @ (ReadMode::Tail(_) | ReadMode::Ranges(_) | ReadMode::Outline) => {
            let mut collector = ReadCollector::new(mode, &shown, MAX_READ_BYTES, 2000, false);
            let mut total = 0usize;
            let mut raw_line = Vec::new();
            loop {
                raw_line.clear();
                let n = reader
                    .read_until(b'\n', &mut raw_line)
                    .map_err(|e| io_error(path, e))?;
                if n == 0 {
                    break;
                }
                total += 1;
                let line = std::str::from_utf8(&raw_line)
                    .map_err(|_| ToolError::model(format!("{shown} is not UTF-8 text")))?;
                if !collector.wants_line(total) {
                    continue;
                }
                let text = line.strip_suffix('\n').unwrap_or(line);
                let text = text.strip_suffix('\r').unwrap_or(text);
                collector.push_line(total, text);
            }
            collector.finish(shown, total, None)
        }
    }
}

fn write_file(
    dir: &Dir,
    path: &Path,
    content: &str,
    append: bool,
    quota: &mut Quota<'_>,
) -> Result<ToolOutput, ToolError> {
    let shown = path.display().to_string();
    let (created, before) = match dir.metadata(path) {
        Ok(meta) if !meta.is_file() => {
            return Err(ToolError::model(format!("{shown} is not a regular file")));
        }
        Ok(meta) if meta.len() > MAX_FILE_BYTES => (false, None),
        Ok(_) => {
            let bytes = dir.read(path).map_err(|e| io_error(path, e))?;
            (
                false,
                (!looks_binary(&bytes) && !(append && std::str::from_utf8(&bytes).is_err()))
                    .then(|| String::from_utf8_lossy(&bytes).into_owned()),
            )
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => (true, Some(String::new())),
        Err(e) => return Err(io_error(path, e)),
    };
    if append && before.is_none() {
        return Err(ToolError::model(format!(
            "Cannot append to {shown}: file is not UTF-8 text or exceeds the {MAX_FILE_BYTES} byte limit"
        )));
    }
    let final_content: std::borrow::Cow<'_, str> = if append {
        match before.as_deref() {
            Some(old) if !old.is_empty() => {
                if old.len().saturating_add(content.len()) as u64 > MAX_FILE_BYTES {
                    return Err(ToolError::model(format!(
                        "Cannot append to {shown}: resulting file would exceed {MAX_FILE_BYTES} bytes"
                    )));
                }
                let added = match_line_endings(old, content);
                let mut combined = String::with_capacity(old.len() + added.len());
                combined.push_str(old);
                combined.push_str(&added);
                std::borrow::Cow::Owned(combined)
            }
            _ => std::borrow::Cow::Borrowed(content),
        }
    } else {
        std::borrow::Cow::Borrowed(content)
    };
    let mut created_dir = false;
    let total_written = filetools::write_text(
        final_content.as_ref(),
        |len| quota.check(dir, path, len),
        || {
            if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty())
                && dir.symlink_metadata(parent).is_err()
            {
                dir.create_dir_all(parent)
                    .map_err(|e| io_error(parent, e))?;
                created_dir = true;
            }
            Ok(())
        },
        || write_atomic_in_dir(dir, path, final_content.as_bytes()).map_err(|e| io_error(path, e)),
    )?;
    if created_dir {
        quota.invalidate();
    }
    let mut result = json!({
        "path": path,
        "bytes_written": content.len(),
        "created": created,
    });
    if append {
        result["appended"] = json!(true);
        result["total_bytes"] = json!(total_written);
    }
    if before.is_none() {
        result["note"] = json!("The replaced content was binary or too large to show a diff.");
    }
    Ok(with_diff(
        result,
        &shown,
        before.as_deref().unwrap_or(""),
        final_content.as_ref(),
    ))
}

fn edit_file(
    dir: &Dir,
    path: &Path,
    old: &str,
    new: &str,
    replace_all: bool,
    quota: &mut Quota<'_>,
) -> Result<ToolOutput, ToolError> {
    let shown = path.display().to_string();
    if old.is_empty() {
        return Err(ToolError::model("old_string must not be empty"));
    }
    if old == new {
        return Err(ToolError::model(
            "old_string and new_string are the same, so nothing would change",
        ));
    }
    let text = read_text(dir, path)?;
    match filetools::replace_text_crlf(&text, old, new, replace_all) {
        Ok((updated, replaced)) => {
            quota.check(dir, path, updated.len() as u64)?;
            write_atomic_in_dir(dir, path, updated.as_bytes()).map_err(|e| io_error(path, e))?;
            let result = json!({ "path": path, "replaced": replaced });
            Ok(with_diff(result, &shown, &text, &updated))
        }
        Err(ReplaceError::NotFound) => {
            let hint = filetools::near_match_hint(&text, old);
            Err(ToolError::model(format!(
                "old_string was not found in {shown}.{hint}"
            )))
        }
        Err(ReplaceError::Multiple(n)) => Err(ToolError::model(format!(
            "old_string occurs {n} times in {shown}; include more surrounding text so it matches \
             once, or set replace_all"
        ))),
    }
}

fn list_files(dir: &Dir, path: &Path, recursive: bool) -> Result<Value, ToolError> {
    let start = if path == Path::new(".") {
        dir.try_clone().map_err(|e| io_error(path, e))?
    } else {
        dir.open_dir(path).map_err(|e| io_error(path, e))?
    };
    let mut collector = ListCollector::new(MAX_LIST_ENTRIES);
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
            let name = prefix.join(child.file_name());
            let Ok(kind) = child.file_type() else {
                continue;
            };
            let shown = name.to_string_lossy().into_owned();
            let is_dir = kind.is_dir();
            let is_symlink = kind.is_symlink();
            if !collector.push(&shown, is_dir, is_symlink) {
                break;
            }
            if is_dir && !is_symlink && recursive {
                if depth + 1 >= MAX_LIST_DEPTH {
                    collector.mark_truncated();
                } else if let Ok(sub) = child.open_dir() {
                    pending.push_back((sub, name, depth + 1));
                }
            }
        }
    }
    let (entries, truncated) = collector.finish();
    Ok(json!({ "path": path, "entries": entries, "truncated": truncated }))
}

fn collect_output(reader: impl Read, max: usize, known: &[String]) -> String {
    crate::output::collect_output(reader, max, known, |_| {}).0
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
            usage_cache: Arc::new(UsageCache::default()),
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
        let short = collect_output(&b"hello"[..], 256, &[]);
        assert_eq!(short, "hello");
        let data: Vec<u8> = (0..10_000)
            .map(|i| {
                if i % 10 == 9 {
                    b' '
                } else {
                    b'a' + (i % 26) as u8
                }
            })
            .collect();
        let out = collect_output(&data[..], 1000, &[]);
        assert!(out.starts_with("abcde"));
        assert!(out.contains("[output truncated: 9009 of 10000 bytes omitted]"));
        assert!(out.ends_with(std::str::from_utf8(&data[9309..]).unwrap()));
        let token = "ghp_Y2sAg5BANBJxTVJpeRATrFToJSYIaUzHytjI";
        let split = format!("{} {token} {}", "x ".repeat(140), "y ".repeat(5000));
        let out = collect_output(split.as_bytes(), 1000, &[]);
        assert!(!out.contains("ghp_"), "{out}");
        assert!(!out.contains(&token[10..]), "{out}");
    }
}
