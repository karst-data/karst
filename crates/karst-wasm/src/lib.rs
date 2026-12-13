//! Tier-2 sandboxed WebAssembly plugin runtime (`abi_version = 1`) with fuel metering.

pub mod abi;
pub mod builder;
pub mod cache;
pub mod error;
pub mod vm;

pub use abi::{
    GenerateRequest, GenerateResponse, GeneratedModel, LintDiagnostic, LintResponse, MacroRequest,
    MacroResponse, PluginManifest, WasmPlugin, WasmPluginSet, ABI_VERSION, DEFAULT_FUEL,
};
pub use builder::{
    build_infinite_loop_plugin, build_static_abi_v1_plugin, build_substr_lint_plugin,
    WasmModuleBuilder,
};
pub use cache::WasmPluginCache;
pub use error::WasmError;
pub use vm::{ExportKind, FuncType, Val, ValType, WasmInstance, WasmModule};
