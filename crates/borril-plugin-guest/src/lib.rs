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
pub const ABI_VERSION: i32 = 1;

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
                json!({
                    "name": t.name,
                    "description": t.description,
                    "parameters": t.parameters,
                    "effect": if t.mutating { "mutating" } else { "read_only" },
                })
            })
            .collect();
        let mut manifest = json!({
            "name": self.name,
            "version": self.version,
            "description": self.description,
            "tools": tools,
        });
        if !self.instructions.trim().is_empty() {
            manifest["instructions"] = Value::String(self.instructions.clone());
        }
        manifest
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
        if len <= 0 {
            return 0;
        }
        keep(vec![0; len as usize]).0
    }

    pub fn free(ptr: i32, len: i32) {
        drop(take(ptr, len));
    }

    pub fn manifest(plugin: PluginDef) -> i64 {
        pack(plugin.manifest().to_string().into_bytes())
    }

    pub fn call(
        plugin: PluginDef,
        name_ptr: i32,
        name_len: i32,
        args_ptr: i32,
        args_len: i32,
    ) -> i64 {
        let name = take(name_ptr, name_len);
        let args = take(args_ptr, args_len);
        let reply = plugin.call(&String::from_utf8_lossy(&name), &args);
        pack(reply.to_string().into_bytes())
    }
}

/// Exports a plugin from a function that returns its [`PluginDef`].
///
/// Expands to the five functions the host calls: `borril_abi_version`, `borril_alloc`,
/// `borril_free`, `borril_manifest` and `borril_call`. Use it once, in a crate built as a
/// `cdylib` for `wasm32-unknown-unknown`.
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
        // The ABI needs fixed export names; the owner approved #[unsafe(no_mangle)] here as the one exception to keeping unsafe in borrild/src/sys.rs.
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
            $crate::abi::manifest($plugin())
        }

        #[unsafe(no_mangle)]
        pub extern "C" fn borril_call(
            name_ptr: i32,
            name_len: i32,
            args_ptr: i32,
            args_len: i32,
        ) -> i64 {
            $crate::abi::call($plugin(), name_ptr, name_len, args_ptr, args_len)
        }
    };
}
