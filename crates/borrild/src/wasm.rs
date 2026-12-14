use crate::server::DaemonState;
use crate::wire::RpcError;
use borril_plugins::WasmPlugin;
use borril_runtime::BorrilRuntime;
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tokio::sync::Mutex;

const MAX_MODULE_BYTES: u64 = 64 * 1024 * 1024;

struct LoadedWasm {
    digest: String,
    info: Value,
}

#[derive(Default)]
pub(crate) struct WasmPluginRegistry {
    loaded: Mutex<HashMap<String, LoadedWasm>>,
}

impl WasmPluginRegistry {
    pub(crate) async fn names(&self) -> Vec<String> {
        self.loaded.lock().await.keys().cloned().collect()
    }

    async fn load(&self, runtime: &BorrilRuntime, path: &Path) -> Result<Value, RpcError> {
        let source = path.to_path_buf();
        let bytes = tokio::task::spawn_blocking(move || read_module(&source))
            .await
            .map_err(|e| RpcError::internal(e.to_string()))??;
        let digest = hex_sha256(&bytes);
        if let Some(info) = self
            .loaded
            .lock()
            .await
            .values()
            .find(|loaded| loaded.digest == digest)
            .map(|loaded| loaded.info.clone())
        {
            return Ok(with_loaded(info, false));
        }
        let plugin = tokio::task::spawn_blocking(move || WasmPlugin::from_bytes(&bytes))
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
        });
        let mut loaded = self.loaded.lock().await;
        if let Some(existing) = loaded.get(&name) {
            if existing.digest == digest {
                return Ok(with_loaded(existing.info.clone(), false));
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
                info: info.clone(),
            },
        );
        Ok(with_loaded(info, true))
    }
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
}

pub(crate) async fn handle_load_wasm_plugin(
    state: &DaemonState,
    params: Value,
) -> Result<Value, RpcError> {
    let p: LoadWasmPluginParams =
        serde_json::from_value(params).map_err(|e| RpcError::invalid_params(e.to_string()))?;
    state.wasm_plugins.load(&state.runtime, &p.path).await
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
                .load(&self.runtime, path)
                .await
                .map_err(|e| std::io::Error::other(format!("--plugin {}", e.message)))?;
        }
        Ok(())
    }
}
