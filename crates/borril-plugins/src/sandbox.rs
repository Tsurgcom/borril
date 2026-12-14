use borril_kernel::{InstanceId, TrustLevel};
use borril_runtime::{Plugin, PluginRegistrar, ToolCx, ToolError, tool_fn};
use cap_std::ambient_authority;
use cap_std::fs::Dir;
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::{self, Read};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::OnceCell;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(25);
const DEFAULT_MAX_OUTPUT: usize = 32 * 1024;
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
/// The sandbox does not limit memory, CPU, disk use or process count.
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
    root: PathBuf,
    network: bool,
    bwrap: PathBuf,
    timeout: Duration,
    max_output: usize,
    read_only_paths: Vec<PathBuf>,
}

impl SandboxPlugin {
    /// Creates the plugin with workspaces under `root`, which is created when first needed.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            config: SandboxConfig {
                root: root.into(),
                network: false,
                bwrap: PathBuf::from("bwrap"),
                timeout: DEFAULT_TIMEOUT,
                max_output: DEFAULT_MAX_OUTPUT,
                read_only_paths: Vec::new(),
            },
        }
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
    /// mounted. Use this for toolchains installed elsewhere, such as `/opt`.
    pub fn read_only_path(mut self, path: impl Into<PathBuf>) -> Self {
        self.config.read_only_paths.push(path.into());
        self
    }

    /// Returns the workspace directory of an instance, whether or not it exists yet.
    pub fn workspace_dir(&self, instance: &InstanceId) -> PathBuf {
        workspace_dir(&self.config.root, instance)
    }
}

impl Plugin for SandboxPlugin {
    fn name(&self) -> &str {
        "sandbox"
    }

    fn description(&self) -> &str {
        "A private workspace per agent, with file tools and bash in a bubblewrap sandbox."
    }

    fn register(&self, plugin: &mut PluginRegistrar) {
        let sandbox = Arc::new(Sandbox {
            config: self.config.clone(),
            probe: OnceCell::new(),
            base_args: OnceLock::new(),
        });
        let bash_trust = if sandbox.config.network {
            TrustLevel::UntrustedExternal
        } else {
            TrustLevel::Trusted
        };
        let s = sandbox.clone();
        plugin.tool(
            tool_fn("bash", move |args: BashArgs, cx: ToolCx| {
                let s = s.clone();
                async move { s.bash(args, cx).await }
            })
            .mutating()
            .trust(bash_trust),
        );
        let s = sandbox.clone();
        plugin.tool(
            tool_fn("read_file", move |args: ReadFileArgs, cx: ToolCx| {
                let s = s.clone();
                async move {
                    let offset = args.offset.unwrap_or(1).max(1);
                    let limit = args.limit.unwrap_or(DEFAULT_READ_LINES).max(1);
                    s.with_workspace(&cx, &args.path, move |dir, path| {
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
                    s.with_workspace(&cx, &args.path, move |dir, path| {
                        write_file(dir, path, &content)
                    })
                    .await
                }
            })
            .mutating(),
        );
        let s = sandbox.clone();
        plugin.tool(
            tool_fn("edit_file", move |args: EditFileArgs, cx: ToolCx| {
                let s = s.clone();
                async move {
                    let (old, new) = (args.old_string, args.new_string);
                    s.with_workspace(&cx, &args.path, move |dir, path| {
                        edit_file(dir, path, &old, &new)
                    })
                    .await
                }
            })
            .mutating(),
        );
        let s = sandbox.clone();
        plugin.tool(
            tool_fn("list_files", move |args: ListFilesArgs, cx: ToolCx| {
                let s = s.clone();
                async move {
                    let recursive = args.recursive.unwrap_or(false);
                    let path = args.path.unwrap_or_else(|| ".".into());
                    s.with_workspace(&cx, &path, move |dir, path| {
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
    probe: OnceCell<()>,
    base_args: OnceLock<Vec<OsString>>,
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
        format!(
            "You have a private workspace that keeps its files between turns. Use `read_file`, \
             `write_file`, `edit_file` and `list_files` with paths relative to it; they also \
             accept paths starting with /workspace/. `bash` runs a command with `bash -lc` in an \
             isolated sandbox that starts in /workspace. Only /workspace is kept: the rest of \
             the system is read-only and /tmp is emptied after each command. {network} A \
             command is stopped after {} seconds and can't read input, so don't start \
             interactive programs or servers. Prefer `edit_file` for small changes to a file.",
            self.config.timeout.as_secs()
        )
    }

    fn ensure_workspace(&self, instance: &InstanceId) -> Result<PathBuf, ToolError> {
        let dir = workspace_dir(&self.config.root, instance);
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .map_err(|e| ToolError::model(format!("cannot create the workspace: {e}")))?;
        Ok(dir)
    }

    async fn with_workspace<T, F>(
        self: &Arc<Self>,
        cx: &ToolCx,
        raw_path: &str,
        op: F,
    ) -> Result<T, ToolError>
    where
        T: Send + 'static,
        F: FnOnce(&Dir, &Path) -> Result<T, ToolError> + Send + 'static,
    {
        let path = workspace_path(raw_path)?;
        let this = self.clone();
        let instance = cx.instance_id.clone();
        tokio::task::spawn_blocking(move || {
            let root = this.ensure_workspace(&instance)?;
            let dir = Dir::open_ambient_dir(&root, ambient_authority())
                .map_err(|e| ToolError::model(format!("cannot open the workspace: {e}")))?;
            op(&dir, &path)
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

    fn base_args(&self) -> &[OsString] {
        self.base_args.get_or_init(|| {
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
            for path in &self.config.read_only_paths {
                args.extend([
                    "--ro-bind".into(),
                    path.clone().into_os_string(),
                    path.clone().into_os_string(),
                ]);
            }
            args.extend(
                ["--proc", "/proc", "--dev", "/dev", "--tmpfs", "/tmp"]
                    .iter()
                    .map(OsString::from),
            );
            args
        })
    }

    async fn probe(&self, bwrap: &Path) -> Result<(), ToolError> {
        self.probe
            .get_or_try_init(|| async {
                let mut cmd = tokio::process::Command::new(bwrap);
                cmd.args(self.base_args())
                    .args(["--remount-ro", "/", "--", "/bin/true"])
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
                    return Ok(());
                }
                let stderr = String::from_utf8_lossy(&output.stderr);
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
            .map(|_| ())
    }

    async fn bash(self: Arc<Self>, args: BashArgs, cx: ToolCx) -> Result<Value, ToolError> {
        let bwrap = self.bwrap()?;
        let this = self.clone();
        let instance = cx.instance_id.clone();
        let workspace = tokio::task::spawn_blocking(move || this.ensure_workspace(&instance))
            .await
            .map_err(|e| ToolError::fatal(format!("workspace task failed: {e}")))??;
        self.probe(&bwrap).await?;

        let timeout = args
            .timeout_secs
            .map(|secs| Duration::from_secs(secs.max(1)))
            .unwrap_or(self.config.timeout)
            .min(self.config.timeout);
        let (reader, writer) = io::pipe()
            .map_err(|e| ToolError::fatal(format!("cannot create an output pipe: {e}")))?;
        let writer_clone = writer
            .try_clone()
            .map_err(|e| ToolError::fatal(format!("cannot create an output pipe: {e}")))?;
        let mut cmd = tokio::process::Command::new(&bwrap);
        cmd.args(self.base_args())
            .arg("--bind")
            .arg(&workspace)
            .arg("/workspace")
            .args(["--chdir", "/workspace", "--remount-ro", "/", "--"])
            .args(["/bin/bash", "-lc"])
            .arg(&args.command)
            .env_clear()
            .stdin(Stdio::null())
            .stdout(writer_clone)
            .stderr(writer)
            .kill_on_drop(true);
        let spawned = cmd.spawn();
        drop(cmd);
        let mut child = spawned.map_err(|e| spawn_error(&bwrap, e))?;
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
            let _ = child.kill().await;
        }
        let output = collector
            .await
            .map_err(|e| ToolError::fatal(format!("reading command output failed: {e}")))?;
        Ok(match ending {
            Ending::Exited(status) => {
                let mut result = json!({ "exit_code": status.code(), "output": output });
                if let Some(signal) = status.signal() {
                    result["signal"] = json!(signal);
                }
                result
            }
            Ending::TimedOut => json!({
                "exit_code": null,
                "timed_out": true,
                "output": format!("{output}\n[command stopped after {} seconds]", timeout.as_secs()),
            }),
            Ending::Cancelled => json!({
                "exit_code": null,
                "cancelled": true,
                "output": format!("{output}\n[command stopped because the call was cancelled]"),
            }),
        })
    }
}

fn workspace_dir(root: &Path, instance: &InstanceId) -> PathBuf {
    let digest = Sha256::digest(instance.canonical().as_bytes());
    root.join(format!("{digest:x}"))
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

fn write_file(dir: &Dir, path: &Path, content: &str) -> Result<Value, ToolError> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        dir.create_dir_all(parent)
            .map_err(|e| io_error(parent, e))?;
    }
    dir.write(path, content).map_err(|e| io_error(path, e))?;
    Ok(json!({ "path": path, "bytes_written": content.len() }))
}

fn edit_file(dir: &Dir, path: &Path, old: &str, new: &str) -> Result<Value, ToolError> {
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
        let a = workspace_dir(root, &InstanceId::new("t", "../../etc"));
        let b = workspace_dir(root, &InstanceId::new("t", "other"));
        assert_ne!(a, b);
        assert_eq!(a.parent(), Some(root));
        assert_eq!(a.file_name().unwrap().len(), 64);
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
