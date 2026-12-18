#![doc = include_str!("../README.md")]

use schemars::JsonSchema;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use std::fmt::Display;

pub use schemars;
pub use serde;
pub use serde_json;

/// The plugin ABI version this crate implements, returned by the `borril_abi_version` export.
///
/// Version 2 adds the `borril_log` and `borril_now_ms` host imports and the
/// `borril_panic_message` export, so plugins built with this crate need a host that
/// supports it.
pub const ABI_VERSION: i32 = 2;

/// The WebAssembly import module name that host functions are imported from.
pub const IMPORT_MODULE: &str = "borril";

/// The host import that emits a log line.
pub const IMPORT_LOG: &str = "borril_log";

/// The host import that returns the wall-clock time in milliseconds since the Unix epoch.
pub const IMPORT_NOW_MS: &str = "borril_now_ms";

/// The exported linear memory every plugin provides.
pub const EXPORT_MEMORY: &str = "memory";

/// The export that returns the plugin ABI version.
pub const EXPORT_ABI_VERSION: &str = "borril_abi_version";

/// The export that allocates a buffer for the host to write into.
pub const EXPORT_ALLOC: &str = "borril_alloc";

/// The export that releases a buffer allocated by the plugin.
pub const EXPORT_FREE: &str = "borril_free";

/// The export that returns the plugin manifest as JSON.
pub const EXPORT_MANIFEST: &str = "borril_manifest";

/// The export that runs a tool on JSON arguments.
pub const EXPORT_CALL: &str = "borril_call";

/// The optional export that returns the panic message after a trap.
pub const EXPORT_PANIC_MESSAGE: &str = "borril_panic_message";

/// The reserved export name the host moves a module's start function to.
pub const START_EXPORT: &str = "borril:start";

/// The largest WebAssembly module, in bytes, that a host may load.
pub const MAX_MODULE_BYTES: u64 = 64 * 1024 * 1024;

/// The most bytes of a panic message the guest keeps and the host reads.
pub const MAX_PANIC_BYTES: usize = 4096;

/// The manifest field naming the plugin.
pub const MANIFEST_NAME: &str = "name";

/// The manifest field naming the plugin version.
pub const MANIFEST_VERSION: &str = "version";

/// The manifest field holding the plugin description.
pub const MANIFEST_DESCRIPTION: &str = "description";

/// The manifest field holding instructions for enabling agents.
pub const MANIFEST_INSTRUCTIONS: &str = "instructions";

/// The manifest field listing the plugin's tools.
pub const MANIFEST_TOOLS: &str = "tools";

/// The manifest field naming a tool.
pub const TOOL_NAME: &str = "name";

/// The manifest field describing a tool.
pub const TOOL_DESCRIPTION: &str = "description";

/// The manifest field holding a tool's argument schema.
pub const TOOL_PARAMETERS: &str = "parameters";

/// The manifest field declaring a tool's effect.
pub const TOOL_EFFECT: &str = "effect";

/// The tool effect value for a read-only tool.
pub const EFFECT_READ_ONLY: &str = "read_only";

/// The tool effect value for a mutating tool.
pub const EFFECT_MUTATING: &str = "mutating";

/// How important a [`log`](fn@log) line is. The host maps it to the `tracing` level of the same name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    /// Something failed.
    Error = 1,
    /// Something looks wrong.
    Warn = 2,
    /// Normal progress.
    Info = 3,
    /// Detail for debugging.
    Debug = 4,
    /// Very fine detail.
    Trace = 5,
}

#[cfg(target_arch = "wasm32")]
mod host {
    // Host imports need an extern block; the owner approved this unsafe extern with safe fn declarations as an exception to keeping unsafe in borrild/src/sys.rs.
    #[link(wasm_import_module = "borril")]
    unsafe extern "C" {
        pub safe fn borril_log(level: i32, ptr: i32, len: i32);
        pub safe fn borril_now_ms() -> i64;
    }
}

/// Emits a line as a `tracing` event in the host, tagged with the plugin and tool.
///
/// The host keeps at most 1 KiB of a line, 100 lines per call and 100 lines per second for
/// the plugin, and drops the rest. The model never sees log lines. Outside WebAssembly, for
/// example in native unit tests, this does nothing. [`log!`] formats the line for you.
pub fn log(level: Level, message: &str) {
    #[cfg(target_arch = "wasm32")]
    host::borril_log(
        level as i32,
        message.as_ptr() as usize as i32,
        message.len() as i32,
    );
    #[cfg(not(target_arch = "wasm32"))]
    let _ = (level, message);
}

/// Returns the host's wall-clock time, in milliseconds since the Unix epoch.
///
/// Outside WebAssembly it reads the system clock.
pub fn now_ms() -> i64 {
    #[cfg(target_arch = "wasm32")]
    return host::borril_now_ms();
    #[cfg(not(target_arch = "wasm32"))]
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        })
}

/// Formats a line and writes it to the host's log with [`log`](fn@log).
///
/// The level is optional and defaults to [`Level::Info`].
///
/// # Examples
///
/// ```
/// use borril_plugin_guest::{log, Level};
///
/// let units = 12;
/// log!("loaded {units} units");
/// log!(Level::Warn, "unknown unit '{}'", "furlong");
/// ```
#[macro_export]
macro_rules! log {
    ($message:literal $($rest:tt)*) => {
        $crate::log($crate::Level::Info, &::std::format!($message $($rest)*))
    };
    ($level:expr, $($rest:tt)+) => {
        $crate::log($level, &::std::format!($($rest)+))
    };
}

type Handler = Box<dyn Fn(Value) -> Result<Value, String>>;

/// A tool a plugin exports, with its arguments type, description and effect.
///
/// Use [`PluginDef::tool`] for the common case. Build a `Tool` directly to override the
/// description or to mark a tool as mutating.
///
/// # Examples
///
/// ```
/// use borril_plugin_guest::{PluginDef, Tool};
///
/// /// Add two numbers.
/// #[derive(serde::Deserialize, schemars::JsonSchema)]
/// struct AddArgs {
///     a: f64,
///     b: f64,
/// }
///
/// fn add(args: AddArgs) -> Result<f64, String> {
///     Ok(args.a + args.b)
/// }
///
/// let plugin = PluginDef::new("calc", "0.1.0").with_tool(Tool::new("add", add).mutating());
/// assert_eq!(plugin.manifest()["tools"][0]["effect"], "mutating");
/// ```
pub struct Tool {
    name: String,
    description: String,
    parameters: Value,
    mutating: bool,
    handler: Handler,
}

impl Tool {
    /// Creates a read-only tool named `name` that runs `f` on its decoded arguments.
    ///
    /// The tool description is the `///` doc comment on the arguments type, and each field's
    /// doc comment describes that parameter to the model. `f` returns any serializable value,
    /// or an error whose text the model sees as the tool error.
    pub fn new<A, R, E, F>(name: impl Into<String>, f: F) -> Self
    where
        A: DeserializeOwned + JsonSchema,
        R: Serialize,
        E: Display,
        F: Fn(A) -> Result<R, E> + 'static,
    {
        let (parameters, description) = args_schema::<A>();
        Self {
            name: name.into(),
            description: description.unwrap_or_default(),
            parameters,
            mutating: false,
            handler: Box::new(move |args| {
                let args: A =
                    serde_json::from_value(args).map_err(|e| format!("invalid arguments: {e}"))?;
                let out = f(args).map_err(|e| e.to_string())?;
                serde_json::to_value(out).map_err(|e| format!("unserializable result: {e}"))
            }),
        }
    }

    /// Replaces the description taken from the arguments type.
    pub fn description(mut self, text: impl Into<String>) -> Self {
        self.description = text.into();
        self
    }

    /// Marks the tool as changing state, so the runtime never runs it in parallel or speculatively.
    pub fn mutating(mut self) -> Self {
        self.mutating = true;
        self
    }
}

/// Describes a plugin: its name, version, instructions and tools.
///
/// Build one in a function and export it with [`export!`]. The host calls that function
/// on a fresh WebAssembly instance for every request, so a plugin keeps no state between
/// calls.
///
/// # Examples
///
/// ```
/// use borril_plugin_guest::PluginDef;
///
/// /// Repeat a word.
/// #[derive(serde::Deserialize, schemars::JsonSchema)]
/// struct EchoArgs {
///     /// The word to repeat.
///     word: String,
/// }
///
/// fn echo(args: EchoArgs) -> Result<String, String> {
///     Ok(format!("{0} {0}", args.word))
/// }
///
/// fn plugin() -> PluginDef {
///     PluginDef::new("echo", "0.1.0")
///         .description("Repeats words.")
///         .tool("echo", echo)
/// }
///
/// let manifest = plugin().manifest();
/// assert_eq!(manifest["tools"][0]["description"], "Repeat a word.");
/// let reply = plugin().call("echo", br#"{"word":"hi"}"#);
/// assert_eq!(reply, serde_json::json!({"ok": "hi hi"}));
/// ```
pub struct PluginDef {
    name: String,
    version: String,
    description: String,
    instructions: String,
    tools: Vec<Tool>,
}

impl PluginDef {
    /// Starts a plugin named `name`, which agents enable it by.
    ///
    /// Names are 1 to 64 lowercase ASCII letters, digits, `-` and `_`. The host checks this
    /// when it loads the module.
    pub fn new(name: impl Into<String>, version: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            version: version.into(),
            description: String::new(),
            instructions: String::new(),
            tools: Vec::new(),
        }
    }

    /// Sets the one-line description shown in plugin listings.
    pub fn description(mut self, text: impl Into<String>) -> Self {
        self.description = text.into();
        self
    }

    /// Sets text appended to the instructions of every agent that enables the plugin.
    pub fn instructions(mut self, text: impl Into<String>) -> Self {
        self.instructions = text.into();
        self
    }

    /// Adds a read-only tool named `name` that runs `f`. See [`Tool::new`].
    pub fn tool<A, R, E, F>(self, name: impl Into<String>, f: F) -> Self
    where
        A: DeserializeOwned + JsonSchema,
        R: Serialize,
        E: Display,
        F: Fn(A) -> Result<R, E> + 'static,
    {
        self.with_tool(Tool::new(name, f))
    }

    /// Adds a tool built with [`Tool::new`].
    pub fn with_tool(mut self, tool: Tool) -> Self {
        self.tools.push(tool);
        self
    }

    /// Returns the manifest the `borril_manifest` export hands to the host.
    pub fn manifest(&self) -> Value {
        let tools: Vec<Value> = self
            .tools
            .iter()
            .map(|t| {
                let mut tool = Map::new();
                tool.insert(TOOL_NAME.to_owned(), Value::String(t.name.clone()));
                tool.insert(
                    TOOL_DESCRIPTION.to_owned(),
                    Value::String(t.description.clone()),
                );
                tool.insert(TOOL_PARAMETERS.to_owned(), t.parameters.clone());
                tool.insert(
                    TOOL_EFFECT.to_owned(),
                    Value::String(
                        if t.mutating {
                            EFFECT_MUTATING
                        } else {
                            EFFECT_READ_ONLY
                        }
                        .to_owned(),
                    ),
                );
                Value::Object(tool)
            })
            .collect();
        let mut manifest = Map::new();
        manifest.insert(MANIFEST_NAME.to_owned(), Value::String(self.name.clone()));
        manifest.insert(
            MANIFEST_VERSION.to_owned(),
            Value::String(self.version.clone()),
        );
        manifest.insert(
            MANIFEST_DESCRIPTION.to_owned(),
            Value::String(self.description.clone()),
        );
        manifest.insert(MANIFEST_TOOLS.to_owned(), Value::Array(tools));
        if !self.instructions.trim().is_empty() {
            manifest.insert(
                MANIFEST_INSTRUCTIONS.to_owned(),
                Value::String(self.instructions.clone()),
            );
        }
        Value::Object(manifest)
    }

    /// Runs the tool `name` on JSON-encoded `args` and returns `{"ok": ...}` or `{"error": ...}`.
    pub fn call(&self, name: &str, args: &[u8]) -> Value {
        let Some(tool) = self.tools.iter().find(|t| t.name == name) else {
            return json!({ "error": format!("unknown tool '{name}'") });
        };
        let args = if args.is_empty() {
            Ok(Value::Object(Map::new()))
        } else {
            serde_json::from_slice(args).map_err(|e| format!("arguments are not JSON: {e}"))
        };
        match args.and_then(|args| (tool.handler)(args)) {
            Ok(value) => json!({ "ok": value }),
            Err(message) => json!({ "error": message }),
        }
    }
}

fn args_schema<A: JsonSchema>() -> (Value, Option<String>) {
    let mut schema = serde_json::to_value(schemars::schema_for!(A)).unwrap_or_else(|_| json!({}));
    let mut description = None;
    if let Value::Object(map) = &mut schema {
        map.remove("$schema");
        map.remove("title");
        if let Some(Value::String(text)) = map.remove("description") {
            description = Some(text);
        }
    }
    (schema, description)
}

#[doc(hidden)]
pub mod abi {
    use super::PluginDef;
    use std::cell::RefCell;
    use std::collections::BTreeMap;

    thread_local! {
        static BUFFERS: RefCell<BTreeMap<i32, Vec<u8>>> = const { RefCell::new(BTreeMap::new()) };
    }

    fn keep(mut bytes: Vec<u8>) -> (i32, i32) {
        if bytes.is_empty() {
            return (0, 0);
        }
        let ptr = bytes.as_mut_ptr() as usize as i32;
        let len = bytes.len() as i32;
        BUFFERS.with(|b| b.borrow_mut().insert(ptr, bytes));
        (ptr, len)
    }

    fn take(ptr: i32, len: i32) -> Vec<u8> {
        if len <= 0 {
            return Vec::new();
        }
        let mut bytes = BUFFERS
            .with(|b| b.borrow_mut().remove(&ptr))
            .unwrap_or_default();
        bytes.truncate(len as usize);
        bytes
    }

    fn pack(bytes: Vec<u8>) -> i64 {
        let (ptr, len) = keep(bytes);
        (((ptr as u32 as u64) << 32) | len as u32 as u64) as i64
    }

    pub fn alloc(len: i32) -> i32 {
        install_panic_hook();
        if len <= 0 {
            return 0;
        }
        keep(vec![0; len as usize]).0
    }

    pub fn free(ptr: i32, len: i32) {
        drop(take(ptr, len));
    }

    pub fn manifest(plugin: fn() -> PluginDef) -> i64 {
        install_panic_hook();
        pack(plugin().manifest().to_string().into_bytes())
    }

    thread_local! {
        static PANIC: RefCell<String> = const { RefCell::new(String::new()) };
    }

    #[cfg(target_arch = "wasm32")]
    fn install_panic_hook() {
        static INSTALL: std::sync::Once = std::sync::Once::new();
        INSTALL.call_once(|| {
            std::panic::set_hook(Box::new(|info| {
                let message = info.payload_as_str().unwrap_or("a panic without a message");
                let mut text = match info.location() {
                    Some(at) => format!("{message} (at {}:{})", at.file(), at.line()),
                    None => message.to_owned(),
                };
                if text.len() > super::MAX_PANIC_BYTES {
                    let mut end = super::MAX_PANIC_BYTES;
                    while !text.is_char_boundary(end) {
                        end -= 1;
                    }
                    text.truncate(end);
                }
                PANIC.with(|slot| {
                    if let Ok(mut slot) = slot.try_borrow_mut() {
                        *slot = text;
                    }
                });
            }));
        });
    }

    #[cfg(not(target_arch = "wasm32"))]
    fn install_panic_hook() {}

    pub fn panic_message() -> i64 {
        PANIC.with(|slot| match slot.try_borrow() {
            Ok(text) if !text.is_empty() && text.len() <= super::MAX_PANIC_BYTES => {
                ((text.as_ptr() as usize as u64) << 32 | text.len() as u64) as i64
            }
            _ => 0,
        })
    }

    pub fn call(
        plugin: fn() -> PluginDef,
        name_ptr: i32,
        name_len: i32,
        args_ptr: i32,
        args_len: i32,
    ) -> i64 {
        install_panic_hook();
        let name = take(name_ptr, name_len);
        let args = take(args_ptr, args_len);
        let reply = plugin().call(&String::from_utf8_lossy(&name), &args);
        pack(reply.to_string().into_bytes())
    }
}

/// Exports a plugin from a function that returns its [`PluginDef`].
///
/// Expands to the functions the host calls: `borril_abi_version`, `borril_alloc`,
/// `borril_free`, `borril_manifest`, `borril_call` and `borril_panic_message`. Use it once,
/// in a crate built as a `cdylib` for `wasm32-unknown-unknown`.
///
/// It also installs a panic hook in WebAssembly builds, so a tool that panics fails with the
/// panic message and its source location, which the model sees as the tool error.
///
/// # Examples
///
/// ```
/// use borril_plugin_guest::PluginDef;
///
/// fn plugin() -> PluginDef {
///     PluginDef::new("empty", "0.1.0")
/// }
///
/// borril_plugin_guest::export!(plugin);
///
/// assert_eq!(borril_abi_version(), borril_plugin_guest::ABI_VERSION);
/// ```
#[macro_export]
macro_rules! export {
    ($plugin:path) => {
        // The ABI needs fixed export names; the owner approved #[unsafe(no_mangle)] here as an exception to keeping unsafe in borrild/src/sys.rs.
        #[unsafe(no_mangle)]
        pub extern "C" fn borril_abi_version() -> i32 {
            $crate::ABI_VERSION
        }

        #[unsafe(no_mangle)]
        pub extern "C" fn borril_alloc(len: i32) -> i32 {
            $crate::abi::alloc(len)
        }

        #[unsafe(no_mangle)]
        pub extern "C" fn borril_free(ptr: i32, len: i32) {
            $crate::abi::free(ptr, len)
        }

        #[unsafe(no_mangle)]
        pub extern "C" fn borril_manifest() -> i64 {
            $crate::abi::manifest($plugin)
        }

        #[unsafe(no_mangle)]
        pub extern "C" fn borril_call(
            name_ptr: i32,
            name_len: i32,
            args_ptr: i32,
            args_len: i32,
        ) -> i64 {
            $crate::abi::call($plugin, name_ptr, name_len, args_ptr, args_len)
        }

        #[unsafe(no_mangle)]
        pub extern "C" fn borril_panic_message() -> i64 {
            $crate::abi::panic_message()
        }
    };
}
