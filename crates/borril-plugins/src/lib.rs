#![doc = include_str!("../README.md")]

pub mod sandbox;
#[cfg(feature = "wasm")]
pub mod wasm;

pub use sandbox::{SandboxLimits, SandboxPlugin, SweepReport, WorkspaceLease};
#[cfg(feature = "wasm")]
pub use wasm::{
    WASM_ABI_VERSION, WasmLimits, WasmManifest, WasmPlugin, WasmPluginError, WasmToolInfo,
};
