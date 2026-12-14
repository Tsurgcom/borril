use crate::DaemonConfig;
use crate::server::DaemonState;
use crate::wire::RpcError;
use borril_plugins::{WasmLimits, WasmPlugin};
use borril_runtime::BorrilRuntime;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::Mutex;

const MAX_MODULE_BYTES: u64 = 64 * 1024 * 1024;

struct LoadedWasm {
    digest: String,
    limits: WasmLimits,
    info: Value,
}

impl LoadedWasm {
    fn again(&self, limits: &WasmLimits) -> Result<Value, RpcError> {
        if self.limits == *limits {
            return Ok(with_loaded(self.info.clone(), false));
        }
        Err(RpcError::validation(format!(
            "plugin '{}' is already loaded from this module with other limits ({}); loaded plugins are immutable, so load it with the same limits or restart the daemon",
            self.info["name"].as_str().unwrap_or_default(),
            self.info["limits"]
        )))
    }
}

#[derive(Default)]
pub(crate) struct WasmPluginRegistry {
    loaded: Mutex<HashMap<String, LoadedWasm>>,
}

impl WasmPluginRegistry {
    pub(crate) async fn names(&self) -> Vec<String> {
        self.loaded.lock().await.keys().cloned().collect()
    }

    async fn load(
        &self,
        runtime: &BorrilRuntime,
        path: &Path,
        limits: WasmLimits,
    ) -> Result<Value, RpcError> {
        limits
            .validate()
            .map_err(|e| RpcError::validation(e.to_string()))?;
        let source = path.to_path_buf();
        let bytes = tokio::task::spawn_blocking(move || read_module(&source))
            .await
            .map_err(|e| RpcError::internal(e.to_string()))??;
        let digest = hex_sha256(&bytes);
        if let Some(loaded) = self
            .loaded
            .lock()
            .await
            .values()
            .find(|loaded| loaded.digest == digest)
        {
            return loaded.again(&limits);
        }
        let call_limits = limits.clone();
        let plugin = tokio::task::spawn_blocking(move || {
            WasmPlugin::from_bytes_with_limits(&bytes, call_limits)
        })
        .await
        .map_err(|e| RpcError::internal(e.to_string()))?
        .map_err(|e| RpcError::validation(format!("{}: {e}", path.display())))?;
        let manifest = plugin.manifest();
        let name = manifest.name.clone();
        let info = json!({
            "ok": true,
            "name": name,
            "version": manifest.version,
            "description": manifest.description,
            "tools": manifest.tools.iter().map(|t| t.name.clone()).collect::<Vec<_>>(),
            "digest": digest,
            "abi_version": plugin.abi_version(),
            "limits": limits_json(&limits),
        });
        let mut loaded = self.loaded.lock().await;
        if let Some(existing) = loaded.get(&name) {
            if existing.digest == digest {
                return existing.again(&limits);
            }
            return Err(RpcError::validation(format!(
                "plugin '{name}' is already loaded from a different module; loaded plugins are immutable, so give the new one another name or restart the daemon"
            )));
        }
        runtime
            .register_plugin(plugin)
            .await
            .map_err(|e| RpcError::validation(e.to_string()))?;
        loaded.insert(
            name,
            LoadedWasm {
                digest,
                limits,
                info: info.clone(),
            },
        );
        Ok(with_loaded(info, true))
    }
}

fn limits_json(limits: &WasmLimits) -> Value {
    json!({
        "fuel": limits.fuel,
        "memory_bytes": limits.memory_bytes,
        "timeout_ms": u64::try_from(limits.timeout.as_millis()).unwrap_or(u64::MAX),
        "max_output_bytes": limits.max_output_bytes,
        "max_concurrent_calls": limits.max_concurrent_calls,
    })
}

fn with_loaded(mut info: Value, loaded: bool) -> Value {
    info["loaded"] = Value::Bool(loaded);
    info
}

fn hex_sha256(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn read_module(path: &Path) -> Result<Vec<u8>, RpcError> {
    let fail = |e: std::io::Error| RpcError::validation(format!("{}: {e}", path.display()));
    let size = std::fs::metadata(path).map_err(fail)?.len();
    if size > MAX_MODULE_BYTES {
        return Err(RpcError::validation(format!(
            "{}: {size} bytes is more than the {MAX_MODULE_BYTES} byte limit for a WASM plugin",
            path.display()
        )));
    }
    std::fs::read(path).map_err(fail)
}

#[derive(Deserialize)]
struct LoadWasmPluginParams {
    path: PathBuf,
    #[serde(default)]
    limits: Option<LimitsParams>,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct LimitsParams {
    fuel: Option<u64>,
    memory_bytes: Option<u64>,
    timeout_ms: Option<u64>,
    max_output_bytes: Option<u64>,
    max_concurrent_calls: Option<u64>,
}

impl LimitsParams {
    fn over(self, defaults: &WasmLimits) -> WasmLimits {
        let size = |value: u64| usize::try_from(value).unwrap_or(usize::MAX);
        WasmLimits {
            fuel: self.fuel.unwrap_or(defaults.fuel),
            memory_bytes: self.memory_bytes.map_or(defaults.memory_bytes, size),
            timeout: self
                .timeout_ms
                .map_or(defaults.timeout, Duration::from_millis),
            max_output_bytes: self
                .max_output_bytes
                .map_or(defaults.max_output_bytes, size),
            max_concurrent_calls: self
                .max_concurrent_calls
                .map_or(defaults.max_concurrent_calls, size),
        }
    }
}

pub(crate) async fn handle_load_wasm_plugin(
    state: &DaemonState,
    params: Value,
) -> Result<Value, RpcError> {
    let p: LoadWasmPluginParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    let limits = p.limits.unwrap_or_default().over(&state.config.wasm_limits);
    state
        .wasm_plugins
        .load(&state.runtime, &p.path, limits)
        .await
}

impl DaemonConfig {
    /// Sets one WebAssembly plugin limit from a command-line flag and its value.
    ///
    /// The flags are `--wasm-fuel`, `--wasm-memory-mb`, `--wasm-timeout-ms`,
    /// `--wasm-max-output-bytes` and `--wasm-max-concurrency`. Bounds are checked by
    /// [`WasmLimits::validate`] once every flag is read.
    ///
    /// # Errors
    ///
    /// Returns a message when the flag is unknown or the value is not a whole number.
    pub fn set_wasm_limit(&mut self, flag: &str, value: &str) -> Result<(), String> {
        let number: u64 = value
            .parse()
            .map_err(|_| format!("{flag} requires a whole number, got '{value}'"))?;
        let size = usize::try_from(number).unwrap_or(usize::MAX);
        let limits = &mut self.wasm_limits;
        match flag {
            "--wasm-fuel" => limits.fuel = number,
            "--wasm-memory-mb" => {
                limits.memory_bytes = size.saturating_mul(1024 * 1024);
            }
            "--wasm-timeout-ms" => limits.timeout = Duration::from_millis(number),
            "--wasm-max-output-bytes" => limits.max_output_bytes = size,
            "--wasm-max-concurrency" => limits.max_concurrent_calls = size,
            other => return Err(format!("unknown WASM limit flag {other}")),
        }
        Ok(())
    }
}

impl DaemonState {
    /// Loads the WebAssembly plugins named in [`DaemonConfig::wasm_plugins`](crate::DaemonConfig).
    ///
    /// # Errors
    ///
    /// Returns the first module that cannot be read, compiled or registered.
    pub async fn load_configured_wasm_plugins(&self) -> std::io::Result<()> {
        for path in &self.config.wasm_plugins {
            self.wasm_plugins
                .load(&self.runtime, path, self.config.wasm_limits.clone())
                .await
                .map_err(|e| std::io::Error::other(format!("--plugin {}", e.message)))?;
        }
        Ok(())
    }
}
