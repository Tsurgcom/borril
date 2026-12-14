use async_trait::async_trait;
use borril_kernel::{ConcurrencyClass, ToolExecutionOutcome, ToolSpec, TrustLevel};
use borril_runtime::{ActorContext, Plugin, PluginRegistrar, ToolHandler};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use wasmi::errors::LimiterError;
use wasmi::{
    CompilationMode, Config, Engine, ExternType, Instance, Linker, Memory, Module, ResourceLimiter,
    Store, StoreLimits, StoreLimitsBuilder, TrapCode, TypedFunc, TypedResumableCall, WasmParams,
    WasmResults,
};

/// The plugin ABI version this loader implements.
///
/// A module reports its version from the `borril_abi_version` export, and modules built for
/// another version are rejected when they load.
pub const WASM_ABI_VERSION: i32 = 1;

const MAX_MODULE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_MANIFEST_BYTES: usize = 1024 * 1024;
const FUEL_SLICE: u64 = 2_000_000;
const MAX_TABLE_ELEMENTS: usize = 100_000;

/// Limits applied to every call into a WebAssembly plugin.
///
/// Each call runs in a fresh instance, so the limits are per call. At most
/// `max_concurrent_calls` calls of one plugin run at once, which bounds the plugin's memory
/// to `max_concurrent_calls * memory_bytes` no matter how many agents use it. Between calls
/// it holds only its compiled code.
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
    /// The module was built for another plugin ABI version.
    #[error(
        "WASM plugin uses plugin ABI version {found}, but this Borril supports version {supported}; rebuild it against a matching borril-plugin-guest"
    )]
    AbiMismatch {
        /// The version the module reports.
        found: i32,
        /// The version this loader implements, [`WASM_ABI_VERSION`].
        supported: i32,
    },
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawManifest {
    name: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    instructions: Option<String>,
    #[serde(default)]
    tools: Vec<RawTool>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawTool {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    parameters: Option<Value>,
    #[serde(default)]
    effect: Option<String>,
}

/// A plugin compiled from a WebAssembly module, for tools written in any language that
/// targets WebAssembly.
///
/// Loading compiles the module once, checks its ABI version and reads its manifest. Every
/// agent that enables the plugin shares that compiled module. A tool call instantiates the
/// module afresh, runs it on a blocking thread under [`WasmLimits`], and discards the
/// instance, so no guest state survives a call or leaks between agents, and an idle plugin
/// holds no instance memory. Modules get no imports: no WASI, files, network or clock.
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
    engine: Engine,
    module: Module,
    manifest: WasmManifest,
    digest: String,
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

impl WasmPlugin {
    /// Loads a plugin from a `.wasm` file.
    ///
    /// Compiles the module and runs its `borril_abi_version` and `borril_manifest` exports,
    /// so call it from a blocking context, such as `spawn_blocking`, in async code.
    ///
    /// # Errors
    ///
    /// Returns [`WasmPluginError::Io`] when the file cannot be read, and the errors of
    /// [`from_bytes`](Self::from_bytes) otherwise.
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, WasmPluginError> {
        let path = path.as_ref();
        let io_err = |source| WasmPluginError::Io {
            path: path.to_path_buf(),
            source,
        };
        let size = std::fs::metadata(path).map_err(io_err)?.len();
        if size > MAX_MODULE_BYTES {
            return Err(WasmPluginError::Invalid(format!(
                "{} is {size} bytes, more than the {MAX_MODULE_BYTES} byte limit",
                path.display()
            )));
        }
        Self::from_bytes(&std::fs::read(path).map_err(io_err)?)
    }

    /// Loads a plugin from the bytes of a WebAssembly module.
    ///
    /// # Errors
    ///
    /// Returns [`WasmPluginError::Invalid`] when the module doesn't validate, imports
    /// anything, or lacks a required export; [`WasmPluginError::AbiMismatch`] when it was
    /// built for another ABI version; [`WasmPluginError::Call`] when its exports trap or
    /// exceed the default limits; and [`WasmPluginError::Manifest`] when its manifest is
    /// malformed.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, WasmPluginError> {
        let digest = Sha256::digest(bytes)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        let mut config = Config::default();
        config
            .consume_fuel(true)
            .compilation_mode(CompilationMode::LazyTranslation);
        let engine = Engine::new(&config);
        let module =
            Module::new(&engine, bytes).map_err(|e| WasmPluginError::Invalid(e.to_string()))?;
        if let Some(import) = module.imports().next() {
            return Err(WasmPluginError::Invalid(format!(
                "the module imports '{}.{}', but WASM plugins get no imports (no WASI); build it for wasm32-unknown-unknown",
                import.module(),
                import.name()
            )));
        }
        check_exports(&module)?;
        let limits = WasmLimits::default();
        let mut call = Call::new(&engine, &module, &limits, CancellationToken::new())
            .map_err(|e| WasmPluginError::Call(e.describe(&limits)))?;
        let found = call
            .abi_version()
            .map_err(|e| WasmPluginError::Call(e.describe(&limits)))?;
        if found != WASM_ABI_VERSION {
            return Err(WasmPluginError::AbiMismatch {
                found,
                supported: WASM_ABI_VERSION,
            });
        }
        let raw = call
            .manifest(MAX_MANIFEST_BYTES)
            .map_err(|e| WasmPluginError::Call(e.describe(&limits)))?;
        let manifest = parse_manifest(&raw)?;
        Ok(Self {
            compiled: Arc::new(Compiled {
                engine,
                module,
                manifest,
                digest,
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
            plugin.raw_tool(
                spec,
                Arc::new(WasmToolHandler {
                    compiled: self.compiled.clone(),
                    limits: self.limits.clone(),
                    permits: permits.clone(),
                    tool: tool.name.clone(),
                }),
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
                content,
                raw_byte_len,
                profile_patch: None,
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
        let mut call = Call::new(&self.engine, &self.module, limits, cancel).map_err(fail)?;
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
    OutputTooLarge(usize),
    Abi(String),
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
            Self::OutputTooLarge(len) => format!(
                "returned {len} bytes, more than the {} byte limit",
                limits.max_output_bytes
            ),
            Self::Abi(message) => format!("broke the plugin ABI: {message}"),
            Self::Trap(message) => format!("trapped: {message}"),
        }
    }
}

struct CallState {
    limits: StoreLimits,
    memory_exceeded: bool,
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
}

impl Call {
    fn new(
        engine: &Engine,
        module: &Module,
        limits: &WasmLimits,
        cancel: CancellationToken,
    ) -> Result<Self, CallError> {
        let mut store = Store::new(
            engine,
            CallState {
                limits: StoreLimitsBuilder::new()
                    .memory_size(limits.memory_bytes)
                    .table_elements(MAX_TABLE_ELEMENTS)
                    .build(),
                memory_exceeded: false,
            },
        );
        store.limiter(|state| state);
        let fuel_left = limits.fuel;
        let slice = fuel_left.min(FUEL_SLICE);
        store
            .set_fuel(slice)
            .map_err(|e| CallError::Trap(e.to_string()))?;
        let instance = match Linker::new(engine).instantiate_and_start(&mut store, module) {
            Ok(instance) => instance,
            Err(_) if store.data().memory_exceeded => return Err(CallError::MemoryLimit),
            Err(e) if e.as_trap_code() == Some(TrapCode::OutOfFuel) => {
                return Err(CallError::OutOfFuel);
            }
            Err(e) => return Err(CallError::Trap(e.to_string())),
        };
        let used = slice - store.get_fuel().unwrap_or(0);
        let memory = instance
            .get_memory(&store, "memory")
            .ok_or_else(|| CallError::Abi("the module exports no memory named 'memory'".into()))?;
        Ok(Self {
            store,
            instance,
            memory,
            fuel_left: fuel_left.saturating_sub(used),
            deadline: Instant::now() + limits.timeout,
            cancel,
        })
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
                    return Err(CallError::Trap(
                        "it reached an `unreachable` instruction, which is how a Rust plugin panics"
                            .into(),
                    ));
                }
                Err(e) => return Err(CallError::Trap(e.to_string())),
            }
        }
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
        let func = self.func::<(), i32>("borril_abi_version")?;
        self.run(func, ())
    }

    fn manifest(&mut self, max_bytes: usize) -> Result<Vec<u8>, CallError> {
        let func = self.func::<(), i64>("borril_manifest")?;
        let packed = self.run(func, ())?;
        self.read_result(packed, max_bytes)
    }

    fn call(&mut self, tool: &str, args: &[u8], max_bytes: usize) -> Result<Vec<u8>, CallError> {
        let (name_ptr, name_len) = self.write_input(tool.as_bytes())?;
        let (args_ptr, args_len) = self.write_input(args)?;
        let func = self.func::<(i32, i32, i32, i32), i64>("borril_call")?;
        let packed = self.run(func, (name_ptr, name_len, args_ptr, args_len))?;
        self.read_result(packed, max_bytes)
    }

    fn write_input(&mut self, bytes: &[u8]) -> Result<(i32, i32), CallError> {
        if bytes.is_empty() {
            return Ok((0, 0));
        }
        let len = i32::try_from(bytes.len())
            .map_err(|_| CallError::Abi("input is larger than 2 GiB".into()))?;
        let alloc = self.func::<i32, i32>("borril_alloc")?;
        let ptr = self.run(alloc, len)?;
        if ptr == 0 {
            return Err(if self.store.data().memory_exceeded {
                CallError::MemoryLimit
            } else {
                CallError::Abi(format!("borril_alloc({len}) returned 0"))
            });
        }
        self.memory
            .write(&mut self.store, ptr as u32 as usize, bytes)
            .map_err(|_| {
                CallError::Abi(format!(
                    "borril_alloc({len}) returned {ptr}, which is outside the module's memory"
                ))
            })?;
        Ok((ptr, len))
    }

    fn read_result(&mut self, packed: i64, max_bytes: usize) -> Result<Vec<u8>, CallError> {
        let ptr = ((packed as u64) >> 32) as usize;
        let len = (packed as u64 & 0xffff_ffff) as usize;
        if len > max_bytes {
            return Err(CallError::OutputTooLarge(len));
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

fn check_exports(module: &Module) -> Result<(), WasmPluginError> {
    if !matches!(module.get_export("memory"), Some(ExternType::Memory(_))) {
        return Err(WasmPluginError::Invalid(
            "the module exports no memory named 'memory'".into(),
        ));
    }
    for name in [
        "borril_abi_version",
        "borril_alloc",
        "borril_free",
        "borril_manifest",
        "borril_call",
    ] {
        if !matches!(module.get_export(name), Some(ExternType::Func(_))) {
            return Err(WasmPluginError::Invalid(format!(
                "the module does not export the function '{name}'; is it a Borril plugin? Rust plugins use borril_plugin_guest::export!"
            )));
        }
    }
    Ok(())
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

fn parse_manifest(bytes: &[u8]) -> Result<WasmManifest, WasmPluginError> {
    let bad = |message: String| WasmPluginError::Manifest(message);
    let raw: RawManifest =
        serde_json::from_slice(bytes).map_err(|e| bad(format!("not valid JSON: {e}")))?;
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
            None | Some("read_only") => true,
            Some("mutating") => false,
            Some(other) => {
                return Err(bad(format!(
                    "tool '{}' effect '{other}' must be \"read_only\" or \"mutating\"",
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
