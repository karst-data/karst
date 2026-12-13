//! `wasmi`-backed WebAssembly sandbox with deterministic fuel metering and zero host imports.

use std::collections::BTreeMap;
use std::fmt;

use wasmi::core::{TrapCode, ValType as WasmiValType};
use wasmi::{
    Config, Engine, ExternType, Instance, Linker, Module, Store, StoreLimits, StoreLimitsBuilder,
};

use crate::error::WasmError;

pub const WASM_PAGE_SIZE: usize = 65_536;
pub const MAX_MEMORY_PAGES: u32 = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValType {
    I32,
    I64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Val {
    I32(i32),
    I64(i64),
}

impl Val {
    #[must_use]
    pub const fn as_i32(self) -> Option<i32> {
        match self {
            Self::I32(v) => Some(v),
            Self::I64(_) => None,
        }
    }

    #[must_use]
    pub const fn as_i64(self) -> Option<i64> {
        match self {
            Self::I64(v) => Some(v),
            Self::I32(_) => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FuncType {
    pub params: Vec<ValType>,
    pub results: Vec<ValType>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportKind {
    Func,
    Table,
    Memory,
    Global,
}

#[derive(Clone)]
pub struct WasmModule {
    engine: Engine,
    module: Module,
    pub exports: BTreeMap<String, (ExportKind, u32)>,
    pub initial_memory_pages: u32,
}

impl fmt::Debug for WasmModule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WasmModule")
            .field("exports", &self.exports)
            .field("initial_memory_pages", &self.initial_memory_pages)
            .finish()
    }
}

impl WasmModule {
    pub fn decode(bytes: &[u8]) -> Result<Self, WasmError> {
        let mut config = Config::default();
        config.consume_fuel(true);
        let engine = Engine::new(&config);
        let module = Module::new(&engine, bytes)
            .map_err(|e| WasmError::InvalidBinary(format!("invalid WASM module: {e}")))?;

        let mut exports = BTreeMap::new();
        let mut initial_memory_pages = 0u32;
        for (idx, export) in module.exports().enumerate() {
            let kind = match export.ty() {
                ExternType::Func(_) => ExportKind::Func,
                ExternType::Table(_) => ExportKind::Table,
                ExternType::Memory(mem_ty) => {
                    let pages = u32::from(mem_ty.initial_pages());
                    if pages > MAX_MEMORY_PAGES {
                        return Err(WasmError::InvalidBinary(format!(
                            "initial memory {pages} pages exceeds limit {MAX_MEMORY_PAGES}"
                        )));
                    }
                    initial_memory_pages = initial_memory_pages.max(pages);
                    ExportKind::Memory
                }
                ExternType::Global(_) => ExportKind::Global,
            };
            exports.insert(export.name().to_string(), (kind, idx as u32));
        }

        Ok(Self {
            engine,
            module,
            exports,
            initial_memory_pages,
        })
    }
}

pub struct WasmInstance {
    store: Store<StoreLimits>,
    instance: Instance,
}

impl WasmInstance {
    pub fn instantiate(module: WasmModule, fuel: u64) -> Result<Self, WasmError> {
        let limits = StoreLimitsBuilder::new()
            .memory_size((MAX_MEMORY_PAGES as usize) * WASM_PAGE_SIZE)
            .instances(1)
            .memories(1)
            .tables(2)
            .build();
        let mut store = Store::new(&module.engine, limits);
        store.limiter(|lim| lim);
        store
            .set_fuel(fuel)
            .map_err(|e| WasmError::Trap(format!("failed to set WASM fuel: {e}")))?;

        // Strict zero-host-import sandbox
        let linker = Linker::new(&module.engine);
        let pre = linker
            .instantiate(&mut store, &module.module)
            .map_err(|e| map_wasmi_error(&e, true))?;
        let instance = pre
            .start(&mut store)
            .map_err(|e| map_wasmi_error(&e, false))?;

        Ok(Self { store, instance })
    }

    pub fn call(&mut self, export_name: &str, args: &[Val]) -> Result<Vec<Val>, WasmError> {
        let func = self
            .instance
            .get_func(&self.store, export_name)
            .ok_or_else(|| WasmError::MissingExport(export_name.to_string()))?;

        let ty = func.ty(&self.store);
        let wargs: Vec<wasmi::Val> = args
            .iter()
            .map(|v| match v {
                Val::I32(x) => wasmi::Val::I32(*x),
                Val::I64(x) => wasmi::Val::I64(*x),
            })
            .collect();
        let mut wresults: Vec<wasmi::Val> = ty
            .results()
            .iter()
            .map(|rt| match rt {
                WasmiValType::I32 => wasmi::Val::I32(0),
                WasmiValType::I64 => wasmi::Val::I64(0),
                WasmiValType::F32 => wasmi::Val::F32(0.0f32.into()),
                WasmiValType::F64 => wasmi::Val::F64(0.0f64.into()),
                _ => wasmi::Val::I32(0),
            })
            .collect();

        func.call(&mut self.store, &wargs, &mut wresults)
            .map_err(|e| map_wasmi_error(&e, false))?;

        let mut out = Vec::with_capacity(wresults.len());
        for rv in wresults {
            match rv {
                wasmi::Val::I32(x) => out.push(Val::I32(x)),
                wasmi::Val::I64(x) => out.push(Val::I64(x)),
                other => {
                    return Err(WasmError::InvalidOutput(format!(
                        "unsupported WASM return value `{other:?}`"
                    )));
                }
            }
        }
        Ok(out)
    }

    pub fn write_bytes(&mut self, addr: u32, bytes: &[u8]) -> Result<(), WasmError> {
        let mem = self
            .instance
            .get_memory(&self.store, "memory")
            .ok_or_else(|| WasmError::MissingExport("memory".to_string()))?;
        let data = mem.data_mut(&mut self.store);
        let start = addr as usize;
        let end = start
            .checked_add(bytes.len())
            .ok_or(WasmError::MemoryOutOfBounds {
                addr,
                len: bytes.len() as u32,
            })?;
        if end > data.len() {
            return Err(WasmError::MemoryOutOfBounds {
                addr,
                len: bytes.len() as u32,
            });
        }
        data[start..end].copy_from_slice(bytes);
        Ok(())
    }

    pub fn read_bytes(&self, addr: u32, len: u32) -> Result<&[u8], WasmError> {
        let mem = self
            .instance
            .get_memory(&self.store, "memory")
            .ok_or_else(|| WasmError::MissingExport("memory".to_string()))?;
        let data = mem.data(&self.store);
        let start = addr as usize;
        let end = start
            .checked_add(len as usize)
            .ok_or(WasmError::MemoryOutOfBounds { addr, len })?;
        if end > data.len() {
            return Err(WasmError::MemoryOutOfBounds { addr, len });
        }
        Ok(&data[start..end])
    }

    #[must_use]
    pub fn remaining_fuel(&self) -> u64 {
        self.store.get_fuel().unwrap_or(0)
    }
}

fn map_wasmi_error(err: &wasmi::Error, instantiation: bool) -> WasmError {
    if matches!(err.as_trap_code(), Some(TrapCode::OutOfFuel))
        || err.to_string().contains("all fuel consumed")
    {
        return WasmError::OutOfFuel;
    }
    if instantiation {
        return WasmError::InvalidBinary(err.to_string());
    }
    WasmError::Trap(err.to_string())
}
