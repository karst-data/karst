//! Error types for the `karst-wasm` sandboxed plugin runtime.

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WasmError {
    InvalidBinary(String),
    AbiMismatch { expected: i32, found: i32 },
    MissingExport(String),
    OutOfFuel,
    MemoryOutOfBounds { addr: u32, len: u32 },
    Trap(String),
    InvalidOutput(String),
}

impl fmt::Display for WasmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidBinary(msg) => write!(f, "invalid WASM binary: {msg}"),
            Self::AbiMismatch { expected, found } => write!(
                f,
                "WASM plugin ABI mismatch: expected version {expected}, found {found}"
            ),
            Self::MissingExport(name) => write!(f, "WASM plugin missing required export `{name}`"),
            Self::OutOfFuel => write!(f, "WASM plugin exceeded execution fuel budget"),
            Self::MemoryOutOfBounds { addr, len } => write!(
                f,
                "WASM memory access out of bounds (addr={addr}, len={len})"
            ),
            Self::Trap(msg) => write!(f, "WASM execution trap: {msg}"),
            Self::InvalidOutput(msg) => write!(f, "WASM plugin returned invalid output: {msg}"),
        }
    }
}

impl std::error::Error for WasmError {}
