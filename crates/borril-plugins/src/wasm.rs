use async_trait::async_trait;
use borril_kernel::{ConcurrencyClass, Permission, ToolExecutionOutcome, ToolSpec, TrustLevel};
use borril_runtime::{ActorContext, Plugin, PluginRegistrar, ToolHandler};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use wasmi::errors::LimiterError;
use wasmi::{
    Caller, CompilationMode, Config, Engine, Extern, ExternType, Instance, Linker, Memory, Module,
    ResourceLimiter, Store, StoreLimits, StoreLimitsBuilder, TrapCode, TypedFunc,
    TypedResumableCall, ValType, WasmParams, WasmResults,
};

pub use borril_plugin_guest::{
    ABI_VERSION, EFFECT_MUTATING, EFFECT_READ_ONLY, EXPORT_ABI_VERSION, EXPORT_ALLOC, EXPORT_CALL,
    EXPORT_FREE, EXPORT_MANIFEST, EXPORT_MEMORY, EXPORT_PANIC_MESSAGE, IMPORT_LOG, IMPORT_MODULE,
    IMPORT_NOW_MS, MANIFEST_DESCRIPTION, MANIFEST_INSTRUCTIONS, MANIFEST_NAME, MANIFEST_TOOLS,
    MANIFEST_VERSION, MAX_MODULE_BYTES, MAX_PANIC_BYTES, START_EXPORT, TOOL_DESCRIPTION,
    TOOL_EFFECT, TOOL_NAME, TOOL_PARAMETERS,
};

/// The newest plugin ABI version this loader implements.
///
/// A module reports its version from the `borril_abi_version` export. Versions 1 and 2 are
/// accepted; version 2 adds the `borril_log` and `borril_now_ms` imports and the optional
/// `borril_panic_message` export. Other versions are rejected when the module loads.
pub const WASM_ABI_VERSION: i32 = ABI_VERSION;

const OLDEST_ABI_VERSION: i32 = 1;
const MAX_MANIFEST_BYTES: usize = 1024 * 1024;
const FUEL_SLICE: u64 = 2_000_000;
const MAX_TABLE_ELEMENTS: usize = 100_000;
const MAX_TABLES: usize = 1;
const PANIC_FUEL: u64 = 1_000_000;
const MAX_LOG_LINE_BYTES: usize = 1024;
const MAX_LOG_LINES_PER_CALL: u32 = 100;
const MAX_LOG_LINES_PER_SECOND: u32 = 100;
const MAX_FUEL: u64 = 1_000_000_000_000;
const MIN_MEMORY_BYTES: usize = 64 * 1024;
const MAX_MEMORY_BYTES: u64 = 4 * 1024 * 1024 * 1024;
const MAX_TIMEOUT: Duration = Duration::from_secs(600);
const MAX_OUTPUT_BYTES: usize = 8 * 1024 * 1024;
const MAX_CONCURRENT_CALLS: usize = 256;

/// Limits applied to every call into a WebAssembly plugin.
///
/// Each call runs in a fresh instance, so the limits are per call, and they cover the
/// module's start function, which runs at the beginning of every call. At most
/// `max_concurrent_calls` calls of one loaded plugin run at once, which bounds its memory to
/// `max_concurrent_calls * memory_bytes` no matter how many agents use it, plus one table of
/// at most 100,000 entries per call; a module with more than one table is refused. Between
/// calls it holds only its compiled code.
///
/// # Examples
///
/// ```
/// use borril_plugins::WasmLimits;
/// use std::time::Duration;
///
/// let limits = WasmLimits {
///     timeout: Duration::from_secs(2),
///     ..WasmLimits::default()
/// };
/// assert_eq!(limits.memory_bytes, 64 * 1024 * 1024);
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WasmLimits {
    /// Fuel for one call: roughly the number of WebAssembly instructions it may execute.
    pub fuel: u64,
    /// Largest linear memory a call may use, in bytes.
    pub memory_bytes: usize,
    /// Longest a call may run.
    pub timeout: Duration,
    /// Largest result a call may return, in bytes of JSON.
    pub max_output_bytes: usize,
    /// Most calls of the plugin that run at once; further calls wait.
    pub max_concurrent_calls: usize,
}

impl WasmLimits {
    /// Checks that every limit is within the bounds a loader accepts from outside the process.
    ///
    /// The bounds are: fuel from 1 to 10^12, memory from 64 KiB to 4 GiB, a timeout from 1 ms
    /// to 10 minutes, results from 1 byte to 8 MiB, and 1 to 256 concurrent calls. `borrild`
    /// checks limits it receives with this. Limits set in Rust with [`WasmPlugin::limits`]
    /// are not checked, so tests and trusted hosts can lift them.
    ///
    /// # Errors
    ///
    /// Returns [`WasmPluginError::Limits`] naming the first limit out of bounds.
    ///
    /// # Examples
    ///
    /// ```
    /// use borril_plugins::WasmLimits;
    ///
    /// assert!(WasmLimits::default().validate().is_ok());
    /// let zero = WasmLimits { fuel: 0, ..WasmLimits::default() };
    /// assert!(zero.validate().unwrap_err().to_string().contains("fuel"));
    /// ```
    pub fn validate(&self) -> Result<(), WasmPluginError> {
        let out_of_bounds = |what: &str, bounds: &str| {
            Err(WasmPluginError::Limits(format!("{what} must be {bounds}")))
        };
        if !(1..=MAX_FUEL).contains(&self.fuel) {
            return out_of_bounds("fuel", &format!("between 1 and {MAX_FUEL}"));
        }
        if self.memory_bytes < MIN_MEMORY_BYTES || self.memory_bytes as u64 > MAX_MEMORY_BYTES {
            return out_of_bounds(
                "memory",
                &format!("between {MIN_MEMORY_BYTES} and {MAX_MEMORY_BYTES} bytes"),
            );
        }
        if self.timeout < Duration::from_millis(1) || self.timeout > MAX_TIMEOUT {
            return out_of_bounds(
                "the timeout",
                &format!("between 1 ms and {} s", MAX_TIMEOUT.as_secs()),
            );
        }
        if !(1..=MAX_OUTPUT_BYTES).contains(&self.max_output_bytes) {
            return out_of_bounds(
                "the output limit",
                &format!("between 1 and {MAX_OUTPUT_BYTES} bytes"),
            );
        }
        if !(1..=MAX_CONCURRENT_CALLS).contains(&self.max_concurrent_calls) {
            return out_of_bounds(
                "the concurrency limit",
                &format!("between 1 and {MAX_CONCURRENT_CALLS} calls"),
            );
        }
        Ok(())
    }
}

impl Default for WasmLimits {
    fn default() -> Self {
        Self {
            fuel: 1_000_000_000,
            memory_bytes: 64 * 1024 * 1024,
            timeout: Duration::from_secs(10),
            max_output_bytes: 1024 * 1024,
            max_concurrent_calls: 4,
        }
    }
}

/// Why a WebAssembly plugin could not be loaded.
#[derive(Debug, thiserror::Error)]
pub enum WasmPluginError {
    /// The module file could not be read.
    #[error("cannot read WASM plugin {path}: {source}")]
    Io {
        /// The module file.
        path: PathBuf,
        /// The underlying error.
        source: std::io::Error,
    },
    /// The bytes are not a valid WebAssembly module, or it imports or exports the wrong things.
    #[error("invalid WASM plugin: {0}")]
    Invalid(String),
    /// The module was built for a plugin ABI version this loader doesn't implement.
    #[error(
        "WASM plugin uses plugin ABI version {found}, but this Borril supports versions 1 to {supported}; rebuild it against a matching borril-plugin-guest"
    )]
    AbiMismatch {
        /// The version the module reports.
        found: i32,
        /// The newest version this loader implements, [`WASM_ABI_VERSION`].
        supported: i32,
    },
    /// A limit is out of the bounds [`WasmLimits::validate`] accepts.
    #[error("invalid WASM plugin limits: {0}")]
    Limits(String),
    /// The module's manifest is not valid.
    #[error("invalid WASM plugin manifest: {0}")]
    Manifest(String),
    /// Running the module's `borril_abi_version` or `borril_manifest` failed.
    #[error("WASM plugin failed while loading: {0}")]
    Call(String),
}

/// A tool declared in a WebAssembly plugin's manifest.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct WasmToolInfo {
    /// Tool name the model calls.
    pub name: String,
    /// Description shown to the model.
    pub description: String,
    /// JSON schema of the arguments.
    pub parameters: Value,
    /// Whether the tool only reads, so calls may run in parallel.
    pub read_only: bool,
}

/// What a WebAssembly plugin declares about itself, read from `borril_manifest`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct WasmManifest {
    /// Name agents enable the plugin by.
    pub name: String,
    /// The plugin's own version string.
    pub version: String,
    /// One-line description.
    pub description: String,
    /// Text appended to the instructions of every agent that enables the plugin.
    pub instructions: String,
    /// The plugin's tools.
    pub tools: Vec<WasmToolInfo>,
}

struct RawManifest {
    name: String,
    version: String,
    description: String,
    instructions: Option<String>,
    tools: Vec<RawTool>,
}

struct RawTool {
    name: String,
    description: String,
    parameters: Option<Value>,
    effect: Option<String>,
}

/// A plugin compiled from a WebAssembly module, for tools written in any language that
/// targets WebAssembly.
///
/// Loading compiles the module once, checks its ABI version and reads its manifest. Every
/// agent that enables the plugin shares that compiled module. A tool call instantiates the
/// module afresh, runs it on a blocking thread under [`WasmLimits`], and discards the
/// instance, so no guest state survives a call or leaks between agents, and an idle plugin
/// holds no instance memory. Modules may import only two host functions, one that writes a
/// log line through `tracing` and one that reads the clock: no WASI, files or network.
/// Cloning a `WasmPlugin` shares the compiled module.
///
/// The module ABI is described in the crate documentation, and the `borril-plugin-guest`
/// crate implements it for plugins written in Rust.
///
/// # Examples
///
/// ```
/// use borril_plugins::WasmPlugin;
/// use borril_runtime::prelude::*;
///
/// # #[tokio::main]
/// # async fn main() -> Result<(), Box<dyn std::error::Error>> {
/// # let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/unit_convert.wasm");
/// let plugin = WasmPlugin::from_file(path)?;
/// assert_eq!(plugin.manifest().name, "unit-convert");
/// # let provider = std::sync::Arc::new(borril_providers::ScriptedProvider::new("mock", vec![]));
/// let rt = BorrilRuntime::builder()
/// #   .provider(provider)
///     .plugin(plugin)
///     .agent(AgentDef::new("helper").model("mock/demo-1").plugin("unit-convert"))
///     .build()
///     .await?;
/// assert_eq!(rt.list_plugins().await[0].tools, ["convert", "list_units"]);
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct WasmPlugin {
    compiled: Arc<Compiled>,
    limits: WasmLimits,
}

struct Compiled {
    code: Code,
    manifest: WasmManifest,
    digest: String,
    abi_version: i32,
}

struct Code {
    engine: Engine,
    module: Module,
    linker: Linker<CallState>,
    has_start: bool,
    has_panic_message: bool,
    log_window: Arc<Mutex<LogWindow>>,
}

impl std::fmt::Debug for WasmPlugin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WasmPlugin")
            .field("name", &self.compiled.manifest.name)
            .field("digest", &self.compiled.digest)
            .field("limits", &self.limits)
            .finish()
    }
}

/// Reads a WebAssembly module file, refusing anything but a regular file of at most
/// [`MAX_MODULE_BYTES`].
///
/// The size is enforced while reading, so a file that grows after it was opened is still
/// refused. Reading blocks, so call it from a blocking context in async code.
///
/// # Errors
///
/// Returns [`WasmPluginError::Io`] when the file cannot be opened or read, and
/// [`WasmPluginError::Invalid`] when it is not a regular file or is too large.
pub fn read_module_file(path: impl AsRef<Path>) -> Result<Vec<u8>, WasmPluginError> {
    use std::io::Read;
    let path = path.as_ref();
    let io_err = |source| WasmPluginError::Io {
        path: path.to_path_buf(),
        source,
    };
    let too_large = || {
        WasmPluginError::Invalid(format!(
            "{} is more than the {MAX_MODULE_BYTES} byte limit",
            path.display()
        ))
    };
    let metadata = std::fs::metadata(path).map_err(io_err)?;
    if !metadata.is_file() {
        return Err(WasmPluginError::Invalid(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    if metadata.len() > MAX_MODULE_BYTES {
        return Err(too_large());
    }
    let file = std::fs::File::open(path).map_err(io_err)?;
    if !file.metadata().map_err(io_err)?.is_file() {
        return Err(WasmPluginError::Invalid(format!(
            "{} is not a regular file",
            path.display()
        )));
    }
    let mut bytes = Vec::new();
    file.take(MAX_MODULE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(io_err)?;
    if bytes.len() as u64 > MAX_MODULE_BYTES {
        return Err(too_large());
    }
    Ok(bytes)
}

impl WasmPlugin {
    /// Loads a plugin from a `.wasm` file.
    ///
    /// Compiles the module and runs its `borril_abi_version` and `borril_manifest` exports,
    /// so call it from a blocking context, such as `spawn_blocking`, in async code.
    ///
    /// # Errors
    ///
    /// The errors of [`read_module_file`] while reading the file, and the errors of
    /// [`from_bytes`](Self::from_bytes) otherwise.
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, WasmPluginError> {
        let path = path.as_ref();
        Self::from_bytes(&read_module_file(path)?)
    }

    /// Loads a plugin from the bytes of a WebAssembly module, under the default limits.
    ///
    /// # Errors
    ///
    /// The errors of [`from_bytes_with_limits`](Self::from_bytes_with_limits).
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, WasmPluginError> {
        Self::from_bytes_with_limits(bytes, WasmLimits::default())
    }

    /// Loads a plugin from the bytes of a WebAssembly module, with the limits its calls run
    /// under.
    ///
    /// Reading the manifest runs the module once under `limits` too, so a module whose
    /// start function or initial memory doesn't fit them fails here rather than on every
    /// call. The limits are not [validated](WasmLimits::validate).
    ///
    /// # Errors
    ///
    /// Returns [`WasmPluginError::Invalid`] when the module doesn't validate, imports
    /// anything but the `borril` host functions, or lacks a required export;
    /// [`WasmPluginError::AbiMismatch`] when it was built for another ABI version;
    /// [`WasmPluginError::Call`] when its start function or exports trap or exceed the
    /// limits; and [`WasmPluginError::Manifest`] when its manifest is malformed.
    pub fn from_bytes_with_limits(
        bytes: &[u8],
        limits: WasmLimits,
    ) -> Result<Self, WasmPluginError> {
        let digest = Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        let mut config = Config::default();
        config
            .consume_fuel(true)
            .compilation_mode(CompilationMode::LazyTranslation);
        let engine = Engine::new(&config);
        let invalid = |e: wasmi::Error| WasmPluginError::Invalid(e.to_string());
        let mut module = Module::new(&engine, bytes).map_err(invalid)?;
        let rewritten = move_start_to_export(bytes);
        let has_start = rewritten.is_some();
        if let Some(rewritten) = rewritten {
            module = Module::new(&engine, rewritten).map_err(invalid)?;
        }
        let imports = check_imports(&module)?;
        let has_panic_message = check_exports(&module)?;
        let code = Code {
            linker: host_linker(&engine)?,
            engine,
            module,
            has_start,
            has_panic_message,
            log_window: Arc::new(Mutex::new(LogWindow::default())),
        };
        let fail = |e: CallError| WasmPluginError::Call(e.describe(&limits));
        let mut call = Call::new(&code, &limits, CancellationToken::new(), "", "").map_err(fail)?;
        let found = call.abi_version().map_err(fail)?;
        if !(OLDEST_ABI_VERSION..=WASM_ABI_VERSION).contains(&found) {
            return Err(WasmPluginError::AbiMismatch {
                found,
                supported: WASM_ABI_VERSION,
            });
        }
        if found == 1 && imports {
            return Err(WasmPluginError::Invalid(
                "the module reports plugin ABI version 1, which has no imports, but imports borril host functions; report version 2".into(),
            ));
        }
        let raw = call.manifest(MAX_MANIFEST_BYTES).map_err(fail)?;
        drop(call);
        let manifest = parse_manifest(&raw)?;
        Ok(Self {
            compiled: Arc::new(Compiled {
                code,
                manifest,
                digest,
                abi_version: found,
            }),
            limits,
        })
    }

    /// Replaces the per-call limits, which default to [`WasmLimits::default`].
    pub fn limits(mut self, limits: WasmLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Returns the manifest the module declared.
    pub fn manifest(&self) -> &WasmManifest {
        &self.compiled.manifest
    }

    /// Returns the plugin ABI version the module reports, 1 or 2.
    pub fn abi_version(&self) -> i32 {
        self.compiled.abi_version
    }

    /// Returns the SHA-256 of the module bytes, as lowercase hex.
    pub fn digest(&self) -> &str {
        &self.compiled.digest
    }

    /// Calls a tool directly, outside any agent, and returns its result.
    ///
    /// Runs on the calling thread, so call it from a blocking context in async code.
    ///
    /// # Errors
    ///
    /// Returns the message an agent would see as the tool error: the guest's own error, or
    /// a trap, limit or unknown-tool error.
    pub fn call_blocking(&self, tool: &str, args: &Value) -> Result<Value, String> {
        let bytes = serde_json::to_vec(args).map_err(|e| e.to_string())?;
        self.compiled
            .invoke(tool, &bytes, &self.limits, CancellationToken::new())
            .map(|(value, _)| value)
    }
}

impl Plugin for WasmPlugin {
    fn name(&self) -> &str {
        &self.compiled.manifest.name
    }

    fn description(&self) -> &str {
        &self.compiled.manifest.description
    }

    fn register(&self, plugin: &mut PluginRegistrar) {
        let permits = Arc::new(Semaphore::new(self.limits.max_concurrent_calls.max(1)));
        for tool in &self.compiled.manifest.tools {
            let spec = ToolSpec {
                name: tool.name.clone(),
                description: tool.description.clone(),
                params_schema: tool.parameters.clone(),
                concurrency: if tool.read_only {
                    ConcurrencyClass::ReadOnlyParallel
                } else {
                    ConcurrencyClass::Exclusive
                },
                trust: TrustLevel::Trusted,
                deferred: false,
            };
            plugin.raw_tool_with_permission(
                spec,
                Arc::new(WasmToolHandler {
                    compiled: self.compiled.clone(),
                    limits: self.limits.clone(),
                    permits: permits.clone(),
                    tool: tool.name.clone(),
                }),
                Permission::Allow,
            );
        }
        plugin.instructions(self.compiled.manifest.instructions.clone());
    }
}

struct WasmToolHandler {
    compiled: Arc<Compiled>,
    limits: WasmLimits,
    permits: Arc<Semaphore>,
    tool: String,
}

#[async_trait]
impl ToolHandler for WasmToolHandler {
    async fn execute(
        &self,
        ctx: &ActorContext,
        args: Value,
        _approved: bool,
    ) -> ToolExecutionOutcome {
        let permit = tokio::select! {
            permit = self.permits.clone().acquire_owned() => match permit {
                Ok(permit) => permit,
                Err(_) => return error_outcome("the plugin is shutting down".into()),
            },
            () = ctx.cancel.cancelled() => return error_outcome("the call was cancelled".into()),
        };
        let bytes = match serde_json::to_vec(&args) {
            Ok(bytes) => bytes,
            Err(e) => return error_outcome(e.to_string()),
        };
        let cancel = ctx.cancel.child_token();
        let _stop_on_drop = cancel.clone().drop_guard();
        let compiled = self.compiled.clone();
        let limits = self.limits.clone();
        let tool = self.tool.clone();
        let joined = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            compiled.invoke(&tool, &bytes, &limits, cancel)
        })
        .await;
        match joined {
            Ok(Ok((content, raw_byte_len))) => ToolExecutionOutcome::Ok {
                details: None,
                content,
                raw_byte_len,
                profile_patch: None,
                trust: TrustLevel::Trusted,
                attachments: Vec::new(),
            },
            Ok(Err(message)) => error_outcome(message),
            Err(e) => error_outcome(format!("the plugin call failed: {e}")),
        }
    }
}

fn error_outcome(message: String) -> ToolExecutionOutcome {
    ToolExecutionOutcome::Error { message }
}

impl Compiled {
    fn invoke(
        &self,
        tool: &str,
        args: &[u8],
        limits: &WasmLimits,
        cancel: CancellationToken,
    ) -> Result<(Value, usize), String> {
        let name = &self.manifest.name;
        let fail =
            |e: CallError| format!("WASM plugin '{name}' tool '{tool}' {}", e.describe(limits));
        let mut call = Call::new(&self.code, limits, cancel, name, tool).map_err(fail)?;
        let raw = call
            .call(tool, args, limits.max_output_bytes)
            .map_err(fail)?;
        let reply: Value = serde_json::from_slice(&raw).map_err(|e| {
            format!("WASM plugin '{name}' tool '{tool}' returned invalid JSON: {e}")
        })?;
        match reply {
            Value::Object(mut map) if map.len() == 1 && map.contains_key("ok") => {
                Ok((map.remove("ok").unwrap_or(Value::Null), raw.len()))
            }
            Value::Object(mut map) if map.len() == 1 && map.contains_key("error") => {
                Err(match map.remove("error") {
                    Some(Value::String(message)) => message,
                    Some(other) => other.to_string(),
                    None => String::new(),
                })
            }
            _ => Err(format!(
                "WASM plugin '{name}' tool '{tool}' returned neither {{\"ok\": ...}} nor {{\"error\": ...}}"
            )),
        }
    }
}

enum CallError {
    OutOfFuel,
    Timeout,
    Cancelled,
    MemoryLimit,
    OutputTooLarge { len: usize, limit: usize },
    Abi(String),
    Panic(String),
    Trap(String),
}

impl CallError {
    fn describe(&self, limits: &WasmLimits) -> String {
        match self {
            Self::OutOfFuel => format!(
                "ran out of fuel after {} units and was stopped; it may loop forever or need more work than its limit allows",
                limits.fuel
            ),
            Self::Timeout => format!("was stopped after {:?}", limits.timeout),
            Self::Cancelled => "was cancelled".into(),
            Self::MemoryLimit => {
                format!("exceeded its memory limit of {} bytes", limits.memory_bytes)
            }
            Self::OutputTooLarge { len, limit } => {
                format!("returned {len} bytes, more than the {limit} byte limit")
            }
            Self::Abi(message) => format!("broke the plugin ABI: {message}"),
            Self::Panic(message) => format!("panicked: {message}"),
            Self::Trap(message) => format!("trapped: {message}"),
        }
    }
}

struct CallState {
    limits: StoreLimits,
    memory_exceeded: bool,
    log: LogSink,
}

#[derive(Default)]
struct LogWindow {
    started: Option<Instant>,
    lines: u32,
}

struct LogSink {
    plugin: String,
    tool: String,
    window: Arc<Mutex<LogWindow>>,
    lines: u32,
    dropped: u32,
}

impl LogSink {
    fn write(&mut self, level: i32, text: Option<String>) {
        let Some(text) = text else {
            self.dropped += 1;
            return;
        };
        if self.lines >= MAX_LOG_LINES_PER_CALL || !self.window_allows() {
            self.dropped += 1;
            return;
        }
        self.lines += 1;
        let (plugin, tool) = (self.plugin.as_str(), self.tool.as_str());
        match level {
            ..=1 => tracing::error!(plugin, tool, "{text}"),
            2 => tracing::warn!(plugin, tool, "{text}"),
            3 => tracing::info!(plugin, tool, "{text}"),
            4 => tracing::debug!(plugin, tool, "{text}"),
            _ => tracing::trace!(plugin, tool, "{text}"),
        }
    }

    fn window_allows(&self) -> bool {
        let Ok(mut window) = self.window.lock() else {
            return false;
        };
        let now = Instant::now();
        if window
            .started
            .is_none_or(|started| now.duration_since(started) >= Duration::from_secs(1))
        {
            window.started = Some(now);
            window.lines = 0;
        }
        if window.lines >= MAX_LOG_LINES_PER_SECOND {
            return false;
        }
        window.lines += 1;
        true
    }
}

impl Drop for LogSink {
    fn drop(&mut self) {
        if self.dropped > 0 {
            tracing::warn!(
                plugin = self.plugin.as_str(),
                tool = self.tool.as_str(),
                dropped = self.dropped,
                "dropped WASM plugin log lines over the limit of {MAX_LOG_LINES_PER_CALL} per call and {MAX_LOG_LINES_PER_SECOND} per second, or outside the module's memory"
            );
        }
    }
}

fn log_text(bytes: &[u8], truncated: bool) -> String {
    let mut text: String = String::from_utf8_lossy(bytes)
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if truncated {
        text.push_str("...");
    }
    text
}

fn host_linker(engine: &Engine) -> Result<Linker<CallState>, WasmPluginError> {
    let mut linker = Linker::new(engine);
    let define = |e: wasmi::errors::LinkerError| WasmPluginError::Invalid(e.to_string());
    linker
        .func_wrap(
            IMPORT_MODULE,
            IMPORT_LOG,
            |mut caller: Caller<'_, CallState>, level: i32, ptr: i32, len: i32| {
                let (ptr, len) = (ptr as u32 as usize, len as u32 as usize);
                let mut bytes = vec![0; len.min(MAX_LOG_LINE_BYTES)];
                let text = caller
                    .get_export("memory")
                    .and_then(Extern::into_memory)
                    .and_then(|memory| memory.read(&caller, ptr, &mut bytes).ok())
                    .map(|()| log_text(&bytes, len > MAX_LOG_LINE_BYTES));
                caller.data_mut().log.write(level, text);
            },
        )
        .map_err(define)?;
    linker
        .func_wrap(IMPORT_MODULE, IMPORT_NOW_MS, || -> i64 {
            i64::try_from(borril_runtime::time::now_epoch_ms()).unwrap_or(i64::MAX)
        })
        .map_err(define)?;
    Ok(linker)
}

impl ResourceLimiter for CallState {
    fn memory_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> Result<bool, LimiterError> {
        let allowed = self.limits.memory_growing(current, desired, maximum)?;
        if !allowed {
            self.memory_exceeded = true;
        }
        Ok(allowed)
    }

    fn table_growing(
        &mut self,
        current: usize,
        desired: usize,
        maximum: Option<usize>,
    ) -> Result<bool, LimiterError> {
        self.limits.table_growing(current, desired, maximum)
    }

    fn instances(&self) -> usize {
        1
    }

    fn tables(&self) -> usize {
        self.limits.tables()
    }

    fn memories(&self) -> usize {
        1
    }
}

struct Call {
    store: Store<CallState>,
    instance: Instance,
    memory: Memory,
    fuel_left: u64,
    deadline: Instant,
    cancel: CancellationToken,
    has_panic_message: bool,
}

impl Call {
    fn new(
        code: &Code,
        limits: &WasmLimits,
        cancel: CancellationToken,
        plugin: &str,
        tool: &str,
    ) -> Result<Self, CallError> {
        let deadline = Instant::now() + limits.timeout;
        let mut store = Store::new(
            &code.engine,
            CallState {
                limits: StoreLimitsBuilder::new()
                    .memory_size(limits.memory_bytes)
                    .table_elements(MAX_TABLE_ELEMENTS)
                    .tables(MAX_TABLES)
                    .build(),
                memory_exceeded: false,
                log: LogSink {
                    plugin: plugin.to_owned(),
                    tool: tool.to_owned(),
                    window: code.log_window.clone(),
                    lines: 0,
                    dropped: 0,
                },
            },
        );
        store.limiter(|state| state);
        store
            .set_fuel(limits.fuel)
            .map_err(|e| CallError::Trap(e.to_string()))?;
        let instance = match code.linker.instantiate_and_start(&mut store, &code.module) {
            Ok(instance) => instance,
            Err(_) if store.data().memory_exceeded => return Err(CallError::MemoryLimit),
            Err(e) if e.as_trap_code() == Some(TrapCode::OutOfFuel) => {
                return Err(CallError::OutOfFuel);
            }
            Err(e) => return Err(CallError::Trap(e.to_string())),
        };
        let used = limits.fuel - store.get_fuel().unwrap_or(0).min(limits.fuel);
        let memory = instance
            .get_memory(&store, "memory")
            .ok_or_else(|| CallError::Abi("the module exports no memory named 'memory'".into()))?;
        let mut call = Self {
            store,
            instance,
            memory,
            fuel_left: limits.fuel - used,
            deadline,
            cancel,
            has_panic_message: code.has_panic_message,
        };
        if code.has_start {
            let start = call.func::<(), ()>(START_EXPORT)?;
            call.run(start, ())?;
        }
        Ok(call)
    }

    fn func<P: WasmParams, R: WasmResults>(
        &self,
        name: &str,
    ) -> Result<TypedFunc<P, R>, CallError> {
        self.instance
            .get_typed_func::<P, R>(&self.store, name)
            .map_err(|e| CallError::Abi(format!("export '{name}': {e}")))
    }

    fn run<P: WasmParams, R: WasmResults>(
        &mut self,
        func: TypedFunc<P, R>,
        params: P,
    ) -> Result<R, CallError> {
        let mut slice = self.next_slice(0)?;
        let mut state = func.call_resumable(&mut self.store, params);
        loop {
            match state {
                Ok(TypedResumableCall::Finished(result)) => {
                    let left = self.store.get_fuel().unwrap_or(0);
                    self.fuel_left = self.fuel_left.saturating_sub(slice - left.min(slice));
                    return Ok(result);
                }
                Ok(TypedResumableCall::OutOfFuel(paused)) => {
                    self.fuel_left = self.fuel_left.saturating_sub(slice);
                    slice = self.next_slice(paused.required_fuel())?;
                    state = paused.resume(&mut self.store);
                }
                Ok(TypedResumableCall::HostTrap(_)) => {
                    return Err(CallError::Trap("unexpected host trap".into()));
                }
                Err(_) if self.store.data().memory_exceeded => return Err(CallError::MemoryLimit),
                Err(e) if e.as_trap_code() == Some(TrapCode::OutOfFuel) => {
                    return Err(CallError::OutOfFuel);
                }
                Err(e) if e.as_trap_code() == Some(TrapCode::UnreachableCodeReached) => {
                    return Err(self.panic_message().map_or_else(
                        || {
                            CallError::Trap(
                                "it reached an `unreachable` instruction, which is how a Rust plugin panics"
                                    .into(),
                            )
                        },
                        CallError::Panic,
                    ));
                }
                Err(e) => return Err(CallError::Trap(e.to_string())),
            }
        }
    }

    fn panic_message(&mut self) -> Option<String> {
        if !self.has_panic_message {
            return None;
        }
        let func = self
            .instance
            .get_typed_func::<(), i64>(&self.store, EXPORT_PANIC_MESSAGE)
            .ok()?;
        self.store.set_fuel(PANIC_FUEL).ok()?;
        let packed = func.call(&mut self.store, ()).ok()?;
        let ptr = ((packed as u64) >> 32) as usize;
        let len = (packed as u64 & 0xffff_ffff) as usize;
        let mut bytes = vec![0; len.min(MAX_PANIC_BYTES)];
        self.memory.read(&self.store, ptr, &mut bytes).ok()?;
        let text = log_text(&bytes, len > MAX_PANIC_BYTES).trim().to_owned();
        (!text.is_empty()).then_some(text)
    }

    fn next_slice(&mut self, required: u64) -> Result<u64, CallError> {
        if self.cancel.is_cancelled() {
            return Err(CallError::Cancelled);
        }
        if Instant::now() >= self.deadline {
            return Err(CallError::Timeout);
        }
        let slice = self.fuel_left.min(FUEL_SLICE.max(required));
        if slice == 0 || slice < required {
            return Err(CallError::OutOfFuel);
        }
        self.store
            .set_fuel(slice)
            .map_err(|e| CallError::Trap(e.to_string()))?;
        Ok(slice)
    }

    fn abi_version(&mut self) -> Result<i32, CallError> {
        let func = self.func::<(), i32>(EXPORT_ABI_VERSION)?;
        self.run(func, ())
    }

    fn manifest(&mut self, max_bytes: usize) -> Result<Vec<u8>, CallError> {
        let func = self.func::<(), i64>(EXPORT_MANIFEST)?;
        let packed = self.run(func, ())?;
        self.read_result(packed, max_bytes)
    }

    fn call(&mut self, tool: &str, args: &[u8], max_bytes: usize) -> Result<Vec<u8>, CallError> {
        let (name_ptr, name_len) = self.write_input(tool.as_bytes())?;
        let (args_ptr, args_len) = self.write_input(args)?;
        let func = self.func::<(i32, i32, i32, i32), i64>(EXPORT_CALL)?;
        let packed = self.run(func, (name_ptr, name_len, args_ptr, args_len))?;
        self.read_result(packed, max_bytes)
    }

    fn write_input(&mut self, bytes: &[u8]) -> Result<(i32, i32), CallError> {
        if bytes.is_empty() {
            return Ok((0, 0));
        }
        let len = i32::try_from(bytes.len())
            .map_err(|_| CallError::Abi("input is larger than 2 GiB".into()))?;
        let alloc = self.func::<i32, i32>(EXPORT_ALLOC)?;
        let ptr = self.run(alloc, len)?;
        if ptr == 0 {
            return Err(if self.store.data().memory_exceeded {
                CallError::MemoryLimit
            } else {
                CallError::Abi(format!("{EXPORT_ALLOC}({len}) returned 0"))
            });
        }
        self.memory
            .write(&mut self.store, ptr as u32 as usize, bytes)
            .map_err(|_| {
                CallError::Abi(format!(
                    "{EXPORT_ALLOC}({len}) returned {ptr}, which is outside the module's memory"
                ))
            })?;
        Ok((ptr, len))
    }

    fn read_result(&mut self, packed: i64, max_bytes: usize) -> Result<Vec<u8>, CallError> {
        let ptr = ((packed as u64) >> 32) as usize;
        let len = (packed as u64 & 0xffff_ffff) as usize;
        if len > max_bytes {
            return Err(CallError::OutputTooLarge {
                len,
                limit: max_bytes,
            });
        }
        let mut out = vec![0; len];
        self.memory.read(&self.store, ptr, &mut out).map_err(|_| {
            CallError::Abi(format!(
                "the result at {ptr} with length {len} is outside the module's memory"
            ))
        })?;
        Ok(out)
    }
}

fn check_imports(module: &Module) -> Result<bool, WasmPluginError> {
    let mut any = false;
    for import in module.imports() {
        let allowed = import.module() == IMPORT_MODULE
            && match (import.name(), import.ty()) {
                (IMPORT_LOG, ExternType::Func(ty)) => {
                    ty.params() == [ValType::I32; 3] && ty.results().is_empty()
                }
                (IMPORT_NOW_MS, ExternType::Func(ty)) => {
                    ty.params().is_empty() && ty.results() == [ValType::I64]
                }
                _ => false,
            };
        if !allowed {
            return Err(WasmPluginError::Invalid(format!(
                "the module imports '{}.{}', but WASM plugins may import only {IMPORT_MODULE}.{IMPORT_LOG}(i32, i32, i32) and {IMPORT_MODULE}.{IMPORT_NOW_MS}() -> i64, and no WASI; build it for wasm32-unknown-unknown",
                import.module(),
                import.name()
            )));
        }
        any = true;
    }
    Ok(any)
}

fn check_exports(module: &Module) -> Result<bool, WasmPluginError> {
    if !matches!(
        module.get_export(EXPORT_MEMORY),
        Some(ExternType::Memory(_))
    ) {
        return Err(WasmPluginError::Invalid(format!(
            "the module exports no memory named '{EXPORT_MEMORY}'"
        )));
    }
    for name in [
        EXPORT_ABI_VERSION,
        EXPORT_ALLOC,
        EXPORT_FREE,
        EXPORT_MANIFEST,
        EXPORT_CALL,
    ] {
        if !matches!(module.get_export(name), Some(ExternType::Func(_))) {
            return Err(WasmPluginError::Invalid(format!(
                "the module does not export the function '{name}'; is it a Borril plugin? Rust plugins use borril_plugin_guest::export!"
            )));
        }
    }
    match module.get_export(EXPORT_PANIC_MESSAGE) {
        None => Ok(false),
        Some(ExternType::Func(ty)) if ty.params().is_empty() && ty.results() == [ValType::I64] => {
            Ok(true)
        }
        Some(_) => Err(WasmPluginError::Invalid(format!(
            "the export '{EXPORT_PANIC_MESSAGE}' must be a function of type () -> i64"
        ))),
    }
}

fn read_leb_u32(bytes: &[u8]) -> Option<(u32, usize)> {
    let mut value: u32 = 0;
    for (i, byte) in bytes.iter().take(5).enumerate() {
        value |= u32::from(byte & 0x7f) << (7 * i);
        if byte & 0x80 == 0 {
            return Some((value, i + 1));
        }
    }
    None
}

fn write_leb_u32(out: &mut Vec<u8>, mut value: u32) {
    loop {
        let byte = (value & 0x7f) as u8;
        value >>= 7;
        if value == 0 {
            out.push(byte);
            return;
        }
        out.push(byte | 0x80);
    }
}

fn move_start_to_export(bytes: &[u8]) -> Option<Vec<u8>> {
    const EXPORT_SECTION: u8 = 7;
    const START_SECTION: u8 = 8;
    let mut sections = Vec::new();
    let mut pos = 8;
    while pos < bytes.len() {
        let header = pos;
        let id = bytes[pos];
        let (size, read) = read_leb_u32(bytes.get(pos + 1..)?)?;
        let body = pos + 1 + read;
        let end = body
            .checked_add(size as usize)
            .filter(|&end| end <= bytes.len())?;
        sections.push((id, header, body, end));
        pos = end;
    }
    let &(_, _, body, end) = sections.iter().find(|s| s.0 == START_SECTION)?;
    let (start, _) = read_leb_u32(&bytes[body..end])?;
    let mut out = bytes.get(..8)?.to_vec();
    let mut exported = false;
    for &(id, header, body, end) in &sections {
        match id {
            START_SECTION => {}
            EXPORT_SECTION => {
                let (count, read) = read_leb_u32(&bytes[body..end])?;
                let mut section = Vec::with_capacity(end - body + START_EXPORT.len() + 8);
                write_leb_u32(&mut section, count.checked_add(1)?);
                section.extend_from_slice(&bytes[body + read..end]);
                write_leb_u32(&mut section, START_EXPORT.len() as u32);
                section.extend_from_slice(START_EXPORT.as_bytes());
                section.push(0x00);
                write_leb_u32(&mut section, start);
                out.push(EXPORT_SECTION);
                write_leb_u32(&mut out, u32::try_from(section.len()).ok()?);
                out.extend_from_slice(&section);
                exported = true;
            }
            _ => out.extend_from_slice(&bytes[header..end]),
        }
    }
    exported.then_some(out)
}

fn valid_plugin_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

fn valid_tool_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn field_string(map: &serde_json::Map<String, Value>, key: &str) -> Result<Option<String>, String> {
    match map.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(format!("invalid type for field `{key}`, expected a string")),
    }
}

fn required_field(map: &serde_json::Map<String, Value>, key: &str) -> Result<String, String> {
    field_string(map, key)?.ok_or_else(|| format!("missing field `{key}`"))
}

fn reject_unknown_fields(
    map: &serde_json::Map<String, Value>,
    allowed: &[&str],
) -> Result<(), String> {
    if let Some(key) = map.keys().find(|key| !allowed.contains(&key.as_str())) {
        return Err(format!(
            "unknown field `{key}`, expected one of {}",
            allowed
                .iter()
                .map(|name| format!("`{name}`"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    Ok(())
}

fn parse_raw_manifest(value: &Value) -> Result<RawManifest, String> {
    let Value::Object(map) = value else {
        return Err("expected a JSON object".into());
    };
    reject_unknown_fields(
        map,
        &[
            MANIFEST_NAME,
            MANIFEST_VERSION,
            MANIFEST_DESCRIPTION,
            MANIFEST_INSTRUCTIONS,
            MANIFEST_TOOLS,
        ],
    )?;
    let tools = match map.get(MANIFEST_TOOLS) {
        None => Vec::new(),
        Some(Value::Array(items)) => items
            .iter()
            .map(parse_raw_tool)
            .collect::<Result<Vec<_>, _>>()?,
        Some(_) => {
            return Err(format!(
                "invalid type for field `{MANIFEST_TOOLS}`, expected a list"
            ));
        }
    };
    Ok(RawManifest {
        name: required_field(map, MANIFEST_NAME)?,
        version: field_string(map, MANIFEST_VERSION)?.unwrap_or_default(),
        description: field_string(map, MANIFEST_DESCRIPTION)?.unwrap_or_default(),
        instructions: field_string(map, MANIFEST_INSTRUCTIONS)?,
        tools,
    })
}

fn parse_raw_tool(value: &Value) -> Result<RawTool, String> {
    let Value::Object(map) = value else {
        return Err("expected each tool to be a JSON object".into());
    };
    reject_unknown_fields(
        map,
        &[TOOL_NAME, TOOL_DESCRIPTION, TOOL_PARAMETERS, TOOL_EFFECT],
    )?;
    let parameters = match map.get(TOOL_PARAMETERS) {
        None | Some(Value::Null) => None,
        Some(value) => Some(value.clone()),
    };
    Ok(RawTool {
        name: required_field(map, TOOL_NAME)?,
        description: field_string(map, TOOL_DESCRIPTION)?.unwrap_or_default(),
        parameters,
        effect: field_string(map, TOOL_EFFECT)?,
    })
}

fn parse_manifest(bytes: &[u8]) -> Result<WasmManifest, WasmPluginError> {
    let bad = |message: String| WasmPluginError::Manifest(message);
    let value: Value =
        serde_json::from_slice(bytes).map_err(|e| bad(format!("not valid JSON: {e}")))?;
    let raw = parse_raw_manifest(&value).map_err(|e| bad(format!("not valid JSON: {e}")))?;
    if !valid_plugin_name(&raw.name) {
        return Err(bad(format!(
            "plugin name '{}' must be 1-64 lowercase letters, digits, '-' or '_'",
            raw.name
        )));
    }
    let mut seen = HashSet::new();
    let mut tools = Vec::with_capacity(raw.tools.len());
    for tool in raw.tools {
        if !valid_tool_name(&tool.name) {
            return Err(bad(format!(
                "tool name '{}' must be 1-64 letters, digits, '-' or '_'",
                tool.name
            )));
        }
        if !seen.insert(tool.name.clone()) {
            return Err(bad(format!("tool '{}' is declared twice", tool.name)));
        }
        let parameters = match tool.parameters {
            None => serde_json::json!({ "type": "object", "properties": {} }),
            Some(Value::Object(map)) if map.get("type").is_none_or(|t| t == "object") => {
                Value::Object(map)
            }
            Some(_) => {
                return Err(bad(format!(
                    "tool '{}' parameters must be a JSON schema of type object",
                    tool.name
                )));
            }
        };
        let read_only = match tool.effect.as_deref() {
            None | Some(EFFECT_READ_ONLY) => true,
            Some(EFFECT_MUTATING) => false,
            Some(other) => {
                return Err(bad(format!(
                    "tool '{}' effect '{other}' must be \"{EFFECT_READ_ONLY}\" or \"{EFFECT_MUTATING}\"",
                    tool.name
                )));
            }
        };
        tools.push(WasmToolInfo {
            name: tool.name,
            description: tool.description,
            parameters,
            read_only,
        });
    }
    Ok(WasmManifest {
        name: raw.name,
        version: raw.version,
        description: raw.description,
        instructions: raw.instructions.unwrap_or_default().trim().to_owned(),
        tools,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use borril_providers::ScriptedProvider;
    use borril_runtime::{AgentDef, BorrilRuntime};

    const FIXTURE: &[u8] = include_bytes!("../tests/fixtures/unit_convert.wasm");

    #[tokio::test]
    async fn one_compiled_module_serves_every_template_and_instance() {
        use borril_kernel::{StopReason, TokenUsage};
        use borril_providers::ProviderEvent;
        let plugin = WasmPlugin::from_bytes(FIXTURE).unwrap();
        let probe = plugin.clone();
        let tools = plugin.manifest().tools.len();
        let turn = |id: &str| {
            vec![
                vec![
                    ProviderEvent::ToolCallReady {
                        index: 0,
                        call_id: id.into(),
                        name: "convert".into(),
                        args: serde_json::json!({"value": 1, "from": "km", "to": "m"}),
                    },
                    ProviderEvent::Completed {
                        stop_reason: StopReason::ToolUse,
                        usage: TokenUsage::default(),
                    },
                ],
                vec![
                    ProviderEvent::TextDelta("done".into()),
                    ProviderEvent::Completed {
                        stop_reason: StopReason::EndTurn,
                        usage: TokenUsage::default(),
                    },
                ],
            ]
        };
        let script = (0..6).flat_map(|i| turn(&format!("c{i}"))).collect();
        let provider = Arc::new(ScriptedProvider::new("mock", script));
        let rt = BorrilRuntime::builder()
            .provider(provider.clone())
            .plugin(plugin)
            .agent(
                AgentDef::new("a")
                    .model("mock/demo-1")
                    .plugin("unit-convert"),
            )
            .agent(
                AgentDef::new("b")
                    .model("mock/demo-1")
                    .plugin("unit-convert"),
            )
            .build()
            .await
            .unwrap();
        let registered = Arc::strong_count(&probe.compiled);
        assert_eq!(registered, 2 + tools);
        for key in ["u1", "u2", "u3"] {
            for agent in ["a", "b"] {
                let reply = rt.session(agent, key).run("convert").await.unwrap();
                assert_eq!(reply.text, "done");
            }
        }
        let seen = format!("{:?}", provider.seen_requests());
        assert!(seen.matches("1000.0").count() >= 6);
        assert_eq!(Arc::strong_count(&probe.compiled), registered);
        rt.shutdown().await;
    }

    #[tokio::test]
    async fn cancelling_stops_a_running_call() {
        let wasm = wat_loop_plugin();
        let plugin = WasmPlugin::from_bytes(&wasm).unwrap().limits(WasmLimits {
            fuel: u64::MAX,
            timeout: Duration::from_secs(60),
            ..WasmLimits::default()
        });
        let cancel = CancellationToken::new();
        let compiled = plugin.compiled.clone();
        let limits = plugin.limits.clone();
        let token = cancel.clone();
        let started = Instant::now();
        let call =
            tokio::task::spawn_blocking(move || compiled.invoke("spin", b"{}", &limits, token));
        tokio::time::sleep(Duration::from_millis(100)).await;
        cancel.cancel();
        let err = call.await.unwrap().unwrap_err();
        assert!(err.ends_with("was cancelled"), "{err}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    fn wat_loop_plugin() -> Vec<u8> {
        let manifest = r#"{"name":"spin","tools":[{"name":"spin"}]}"#;
        wat::parse_str(format!(
            r#"(module
  (memory (export "memory") 1)
  (data (i32.const 16) "{}")
  (func (export "borril_abi_version") (result i32) (i32.const 1))
  (func (export "borril_alloc") (param i32) (result i32) (i32.const 1024))
  (func (export "borril_free") (param i32 i32))
  (func (export "borril_manifest") (result i64) (i64.or (i64.shl (i64.const 16) (i64.const 32)) (i64.const {})))
  (func (export "borril_call") (param i32 i32 i32 i32) (result i64) (loop $spin (br $spin)) (i64.const 0)))"#,
            manifest.replace('"', "\\\""),
            manifest.len()
        ))
        .unwrap()
    }
}
