//! Pure-Rust WebAssembly 1.0 MVP binary decoder and fuel-metered stack-machine interpreter.

use std::collections::BTreeMap;

use crate::error::WasmError;

pub const WASM_PAGE_SIZE: usize = 65_536;
pub const MAX_MEMORY_PAGES: u32 = 64;
pub const MAX_CALL_DEPTH: usize = 128;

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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlobalDef {
    pub val_type: ValType,
    pub mutable: bool,
    pub init: Val,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataSegment {
    pub offset: u32,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedFunc {
    pub type_idx: u32,
    pub locals: Vec<ValType>,
    pub instrs: Vec<Instr>,
    pub end_targets: BTreeMap<usize, usize>,
    pub else_targets: BTreeMap<usize, usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Instr {
    Unreachable,
    Nop,
    Block(usize),
    Loop(usize),
    If(usize),
    Else,
    End,
    Br(u32),
    BrIf(u32),
    Return,
    Call(u32),
    Drop,
    Select,
    LocalGet(u32),
    LocalSet(u32),
    LocalTee(u32),
    GlobalGet(u32),
    GlobalSet(u32),
    I32Load(u32),
    I32Load8S(u32),
    I32Load8U(u32),
    I32Store(u32),
    I32Store8(u32),
    MemorySize,
    MemoryGrow,
    I32Const(i32),
    I64Const(i64),
    I32Eqz,
    I32Eq,
    I32Ne,
    I32LtS,
    I32LtU,
    I32GtS,
    I32GtU,
    I32LeS,
    I32LeU,
    I32GeS,
    I32GeU,
    I32Add,
    I32Sub,
    I32Mul,
    I32DivS,
    I32DivU,
    I32RemS,
    I32RemU,
    I32And,
    I32Or,
    I32Xor,
    I32Shl,
    I32ShrS,
    I32ShrU,
    I64ExtendI32S,
    I64ExtendI32U,
    I32WrapI64,
    I64Add,
    I64And,
    I64Or,
    I64Shl,
    I64ShrU,
}

#[derive(Debug, Clone)]
pub struct WasmModule {
    pub types: Vec<FuncType>,
    pub func_types: Vec<u32>,
    pub initial_memory_pages: u32,
    pub max_memory_pages: u32,
    pub globals: Vec<GlobalDef>,
    pub exports: BTreeMap<String, (ExportKind, u32)>,
    pub funcs: Vec<DecodedFunc>,
    pub data_segments: Vec<DataSegment>,
}

impl WasmModule {
    pub fn decode(bytes: &[u8]) -> Result<Self, WasmError> {
        if bytes.len() < 8 || &bytes[0..4] != b"\0asm" || &bytes[4..8] != b"\x01\x00\x00\x00" {
            return Err(WasmError::InvalidBinary(
                "missing WebAssembly 1.0 magic/version header".to_string(),
            ));
        }

        let mut reader = BinReader { bytes, pos: 8 };
        let mut types = Vec::new();
        let mut func_types = Vec::new();
        let mut initial_memory_pages = 0u32;
        let mut max_memory_pages = MAX_MEMORY_PAGES;
        let mut globals = Vec::new();
        let mut exports = BTreeMap::new();
        let mut raw_bodies = Vec::new();
        let mut data_segments = Vec::new();

        while !reader.at_eof() {
            let sec_id = reader.read_u8()?;
            let sec_len = reader.read_leb_u32()? as usize;
            let end_pos = reader
                .pos
                .checked_add(sec_len)
                .filter(|&e| e <= reader.bytes.len())
                .ok_or_else(|| WasmError::InvalidBinary("truncated section".to_string()))?;
            let mut sec = BinReader {
                bytes: &reader.bytes[..end_pos],
                pos: reader.pos,
            };

            match sec_id {
                0 => {} // Custom section
                1 => {
                    let count = sec.read_leb_u32()?;
                    for _ in 0..count {
                        let tag = sec.read_u8()?;
                        if tag != 0x60 {
                            return Err(WasmError::InvalidBinary(format!(
                                "expected func type tag 0x60, got 0x{tag:02x}"
                            )));
                        }
                        let p_cnt = sec.read_leb_u32()?;
                        let mut params = Vec::with_capacity(p_cnt as usize);
                        for _ in 0..p_cnt {
                            params.push(sec.read_valtype()?);
                        }
                        let r_cnt = sec.read_leb_u32()?;
                        let mut results = Vec::with_capacity(r_cnt as usize);
                        for _ in 0..r_cnt {
                            results.push(sec.read_valtype()?);
                        }
                        types.push(FuncType { params, results });
                    }
                }
                3 => {
                    let count = sec.read_leb_u32()?;
                    for _ in 0..count {
                        func_types.push(sec.read_leb_u32()?);
                    }
                }
                5 => {
                    let count = sec.read_leb_u32()?;
                    if count > 0 {
                        let flags = sec.read_u8()?;
                        let min = sec.read_leb_u32()?;
                        let max = if flags == 1 {
                            sec.read_leb_u32()?.min(MAX_MEMORY_PAGES)
                        } else {
                            MAX_MEMORY_PAGES
                        };
                        if min > MAX_MEMORY_PAGES {
                            return Err(WasmError::InvalidBinary(format!(
                                "initial memory pages {min} exceeds limit {MAX_MEMORY_PAGES}"
                            )));
                        }
                        initial_memory_pages = min;
                        max_memory_pages = max;
                    }
                }
                6 => {
                    let count = sec.read_leb_u32()?;
                    for _ in 0..count {
                        let val_type = sec.read_valtype()?;
                        let mutable = sec.read_u8()? == 1;
                        let init = sec.read_init_const_expr()?;
                        globals.push(GlobalDef {
                            val_type,
                            mutable,
                            init,
                        });
                    }
                }
                7 => {
                    let count = sec.read_leb_u32()?;
                    for _ in 0..count {
                        let name = sec.read_name()?;
                        let kind = match sec.read_u8()? {
                            0 => ExportKind::Func,
                            1 => ExportKind::Table,
                            2 => ExportKind::Memory,
                            3 => ExportKind::Global,
                            other => {
                                return Err(WasmError::InvalidBinary(format!(
                                    "unknown export kind {other}"
                                )))
                            }
                        };
                        let idx = sec.read_leb_u32()?;
                        exports.insert(name, (kind, idx));
                    }
                }
                10 => {
                    let count = sec.read_leb_u32()?;
                    for _ in 0..count {
                        let body_len = sec.read_leb_u32()? as usize;
                        let body_end = sec
                            .pos
                            .checked_add(body_len)
                            .filter(|&e| e <= sec.bytes.len())
                            .ok_or_else(|| {
                                WasmError::InvalidBinary("truncated code body".to_string())
                            })?;
                        raw_bodies.push(sec.bytes[sec.pos..body_end].to_vec());
                        sec.pos = body_end;
                    }
                }
                11 => {
                    let count = sec.read_leb_u32()?;
                    for _ in 0..count {
                        let flags = sec.read_leb_u32()?;
                        if flags != 0 {
                            return Err(WasmError::InvalidBinary(
                                "only active memory-0 data segments are supported".to_string(),
                            ));
                        }
                        let offset_val = sec.read_init_const_expr()?;
                        let offset = u32::try_from(offset_val.as_i32().unwrap_or(0))
                            .map_err(|_| WasmError::InvalidBinary("negative data offset".into()))?;
                        let len = sec.read_leb_u32()? as usize;
                        let end = sec
                            .pos
                            .checked_add(len)
                            .filter(|&e| e <= sec.bytes.len())
                            .ok_or_else(|| {
                                WasmError::InvalidBinary("truncated data segment".to_string())
                            })?;
                        data_segments.push(DataSegment {
                            offset,
                            bytes: sec.bytes[sec.pos..end].to_vec(),
                        });
                        sec.pos = end;
                    }
                }
                _ => {} // Ignore unsupported non-essential sections cleanly
            }

            reader.pos = end_pos;
        }

        if raw_bodies.len() != func_types.len() {
            return Err(WasmError::InvalidBinary(
                "function count mismatch between type and code sections".to_string(),
            ));
        }

        let mut funcs = Vec::with_capacity(raw_bodies.len());
        for (idx, raw_body) in raw_bodies.iter().enumerate() {
            let decoded = decode_func_body(func_types[idx], raw_body, &types)?;
            funcs.push(decoded);
        }

        Ok(Self {
            types,
            func_types,
            initial_memory_pages,
            max_memory_pages,
            globals,
            exports,
            funcs,
            data_segments,
        })
    }
}

pub struct WasmInstance {
    module: WasmModule,
    memory: Vec<u8>,
    globals: Vec<Val>,
    fuel_remaining: u64,
}

impl WasmInstance {
    pub fn instantiate(module: WasmModule, fuel: u64) -> Result<Self, WasmError> {
        let mut memory = vec![0u8; module.initial_memory_pages as usize * WASM_PAGE_SIZE];
        for seg in &module.data_segments {
            let start = seg.offset as usize;
            let end = start
                .checked_add(seg.bytes.len())
                .ok_or(WasmError::MemoryOutOfBounds {
                    addr: seg.offset,
                    len: seg.bytes.len() as u32,
                })?;
            if end > memory.len() {
                return Err(WasmError::MemoryOutOfBounds {
                    addr: seg.offset,
                    len: seg.bytes.len() as u32,
                });
            }
            memory[start..end].copy_from_slice(&seg.bytes);
        }
        let globals = module.globals.iter().map(|g| g.init).collect();
        Ok(Self {
            module,
            memory,
            globals,
            fuel_remaining: fuel,
        })
    }

    #[must_use]
    pub const fn fuel_remaining(&self) -> u64 {
        self.fuel_remaining
    }

    pub fn read_bytes(&self, ptr: u32, len: u32) -> Result<&[u8], WasmError> {
        let start = ptr as usize;
        let end = start
            .checked_add(len as usize)
            .ok_or(WasmError::MemoryOutOfBounds { addr: ptr, len })?;
        self.memory
            .get(start..end)
            .ok_or(WasmError::MemoryOutOfBounds { addr: ptr, len })
    }

    pub fn write_bytes(&mut self, ptr: u32, data: &[u8]) -> Result<(), WasmError> {
        let start = ptr as usize;
        let end = start
            .checked_add(data.len())
            .ok_or(WasmError::MemoryOutOfBounds {
                addr: ptr,
                len: data.len() as u32,
            })?;
        let slice = self
            .memory
            .get_mut(start..end)
            .ok_or(WasmError::MemoryOutOfBounds {
                addr: ptr,
                len: data.len() as u32,
            })?;
        slice.copy_from_slice(data);
        Ok(())
    }

    pub fn call(&mut self, export_name: &str, args: &[Val]) -> Result<Vec<Val>, WasmError> {
        let (kind, func_idx) = self
            .module
            .exports
            .get(export_name)
            .copied()
            .ok_or_else(|| WasmError::MissingExport(export_name.to_string()))?;
        if kind != ExportKind::Func {
            return Err(WasmError::MissingExport(export_name.to_string()));
        }
        self.exec_func(func_idx, args, 0)
    }

    fn consume_fuel(&mut self) -> Result<(), WasmError> {
        if self.fuel_remaining == 0 {
            return Err(WasmError::OutOfFuel);
        }
        self.fuel_remaining -= 1;
        Ok(())
    }

    fn exec_func(
        &mut self,
        func_idx: u32,
        args: &[Val],
        depth: usize,
    ) -> Result<Vec<Val>, WasmError> {
        if depth >= MAX_CALL_DEPTH {
            return Err(WasmError::Trap("call stack overflow".to_string()));
        }
        let func = self
            .module
            .funcs
            .get(func_idx as usize)
            .cloned()
            .ok_or_else(|| WasmError::Trap(format!("invalid function index {func_idx}")))?;
        let ftype = self
            .module
            .types
            .get(func.type_idx as usize)
            .cloned()
            .ok_or_else(|| WasmError::Trap("invalid function type index".to_string()))?;

        if args.len() != ftype.params.len() {
            return Err(WasmError::Trap(format!(
                "function arg count mismatch: expected {}, got {}",
                ftype.params.len(),
                args.len()
            )));
        }

        let mut locals = Vec::with_capacity(args.len() + func.locals.len());
        locals.extend_from_slice(args);
        for ty in &func.locals {
            locals.push(match ty {
                ValType::I32 => Val::I32(0),
                ValType::I64 => Val::I64(0),
            });
        }

        let mut stack: Vec<Val> = Vec::new();
        let func_end = func.instrs.len().saturating_sub(1);
        let mut labels = vec![LabelFrame {
            kind: LabelKind::Func,
            arity: ftype.results.len(),
            stack_height: 0,
            start_pc: 0,
            end_pc: func_end,
        }];
        let mut pc = 0usize;

        while pc < func.instrs.len() {
            self.consume_fuel()?;
            match &func.instrs[pc] {
                Instr::Unreachable => return Err(WasmError::Trap("unreachable executed".into())),
                Instr::Nop => pc += 1,
                Instr::Block(arity) => {
                    let end_pc = *func.end_targets.get(&pc).unwrap_or(&func_end);
                    labels.push(LabelFrame {
                        kind: LabelKind::Block,
                        arity: *arity,
                        stack_height: stack.len(),
                        start_pc: pc,
                        end_pc,
                    });
                    pc += 1;
                }
                Instr::Loop(arity) => {
                    let end_pc = *func.end_targets.get(&pc).unwrap_or(&func_end);
                    labels.push(LabelFrame {
                        kind: LabelKind::Loop,
                        arity: *arity,
                        stack_height: stack.len(),
                        start_pc: pc,
                        end_pc,
                    });
                    pc += 1;
                }
                Instr::If(arity) => {
                    let cond = pop_i32(&mut stack)?;
                    let end_pc = *func.end_targets.get(&pc).unwrap_or(&func_end);
                    if cond != 0 {
                        labels.push(LabelFrame {
                            kind: LabelKind::If,
                            arity: *arity,
                            stack_height: stack.len(),
                            start_pc: pc,
                            end_pc,
                        });
                        pc += 1;
                    } else if let Some(&else_pc) = func.else_targets.get(&pc) {
                        labels.push(LabelFrame {
                            kind: LabelKind::If,
                            arity: *arity,
                            stack_height: stack.len(),
                            start_pc: pc,
                            end_pc,
                        });
                        pc = else_pc + 1;
                    } else {
                        pc = end_pc + 1;
                    }
                }
                Instr::Else => {
                    let frame = labels
                        .pop()
                        .ok_or_else(|| WasmError::Trap("missing label for else".into()))?;
                    pc = frame.end_pc + 1;
                }
                Instr::End => {
                    let frame = labels
                        .pop()
                        .ok_or_else(|| WasmError::Trap("missing label for end".into()))?;
                    if frame.kind == LabelKind::Func {
                        break;
                    }
                    pc += 1;
                }
                Instr::Br(label_idx) => {
                    pc = self.branch_to(*label_idx, &mut labels, &mut stack)?;
                    if labels.is_empty() {
                        break;
                    }
                }
                Instr::BrIf(label_idx) => {
                    let cond = pop_i32(&mut stack)?;
                    if cond != 0 {
                        pc = self.branch_to(*label_idx, &mut labels, &mut stack)?;
                        if labels.is_empty() {
                            break;
                        }
                    } else {
                        pc += 1;
                    }
                }
                Instr::Return => {
                    let res_cnt = ftype.results.len();
                    let start = stack.len().saturating_sub(res_cnt);
                    return Ok(stack.drain(start..).collect());
                }
                Instr::Call(callee_idx) => {
                    let callee = self
                        .module
                        .funcs
                        .get(*callee_idx as usize)
                        .ok_or_else(|| WasmError::Trap("invalid callee".into()))?;
                    let ctype = self
                        .module
                        .types
                        .get(callee.type_idx as usize)
                        .ok_or_else(|| WasmError::Trap("invalid callee type".into()))?;
                    let n_params = ctype.params.len();
                    if stack.len() < n_params {
                        return Err(WasmError::Trap("stack underflow on call".into()));
                    }
                    let call_args: Vec<Val> = stack.drain(stack.len() - n_params..).collect();
                    let res = self.exec_func(*callee_idx, &call_args, depth + 1)?;
                    stack.extend(res);
                    pc += 1;
                }
                Instr::Drop => {
                    stack
                        .pop()
                        .ok_or_else(|| WasmError::Trap("stack underflow on drop".into()))?;
                    pc += 1;
                }
                Instr::Select => {
                    let c = pop_i32(&mut stack)?;
                    let v2 = stack
                        .pop()
                        .ok_or_else(|| WasmError::Trap("stack underflow on select".into()))?;
                    let v1 = stack
                        .pop()
                        .ok_or_else(|| WasmError::Trap("stack underflow on select".into()))?;
                    stack.push(if c != 0 { v1 } else { v2 });
                    pc += 1;
                }
                Instr::LocalGet(idx) => {
                    let val = *locals
                        .get(*idx as usize)
                        .ok_or_else(|| WasmError::Trap("invalid local.get".into()))?;
                    stack.push(val);
                    pc += 1;
                }
                Instr::LocalSet(idx) => {
                    let val = stack
                        .pop()
                        .ok_or_else(|| WasmError::Trap("stack underflow on local.set".into()))?;
                    let slot = locals
                        .get_mut(*idx as usize)
                        .ok_or_else(|| WasmError::Trap("invalid local.set".into()))?;
                    *slot = val;
                    pc += 1;
                }
                Instr::LocalTee(idx) => {
                    let val = *stack
                        .last()
                        .ok_or_else(|| WasmError::Trap("stack underflow on local.tee".into()))?;
                    let slot = locals
                        .get_mut(*idx as usize)
                        .ok_or_else(|| WasmError::Trap("invalid local.tee".into()))?;
                    *slot = val;
                    pc += 1;
                }
                Instr::GlobalGet(idx) => {
                    let val = *self
                        .globals
                        .get(*idx as usize)
                        .ok_or_else(|| WasmError::Trap("invalid global.get".into()))?;
                    stack.push(val);
                    pc += 1;
                }
                Instr::GlobalSet(idx) => {
                    let val = stack
                        .pop()
                        .ok_or_else(|| WasmError::Trap("stack underflow on global.set".into()))?;
                    let slot = self
                        .globals
                        .get_mut(*idx as usize)
                        .ok_or_else(|| WasmError::Trap("invalid global.set".into()))?;
                    *slot = val;
                    pc += 1;
                }
                Instr::I32Load(offset) => {
                    let base = pop_i32(&mut stack)? as u32;
                    let addr = base.wrapping_add(*offset);
                    let slice = self.read_bytes(addr, 4)?;
                    let v = i32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]);
                    stack.push(Val::I32(v));
                    pc += 1;
                }
                Instr::I32Load8S(offset) => {
                    let base = pop_i32(&mut stack)? as u32;
                    let addr = base.wrapping_add(*offset);
                    let b = self.read_bytes(addr, 1)?[0];
                    stack.push(Val::I32(i32::from(b as i8)));
                    pc += 1;
                }
                Instr::I32Load8U(offset) => {
                    let base = pop_i32(&mut stack)? as u32;
                    let addr = base.wrapping_add(*offset);
                    let b = self.read_bytes(addr, 1)?[0];
                    stack.push(Val::I32(i32::from(b)));
                    pc += 1;
                }
                Instr::I32Store(offset) => {
                    let val = pop_i32(&mut stack)?;
                    let base = pop_i32(&mut stack)? as u32;
                    let addr = base.wrapping_add(*offset);
                    self.write_bytes(addr, &val.to_le_bytes())?;
                    pc += 1;
                }
                Instr::I32Store8(offset) => {
                    let val = pop_i32(&mut stack)?;
                    let base = pop_i32(&mut stack)? as u32;
                    let addr = base.wrapping_add(*offset);
                    self.write_bytes(addr, &[val as u8])?;
                    pc += 1;
                }
                Instr::MemorySize => {
                    stack.push(Val::I32((self.memory.len() / WASM_PAGE_SIZE) as i32));
                    pc += 1;
                }
                Instr::MemoryGrow => {
                    let delta = pop_i32(&mut stack)? as u32;
                    let cur_pages = (self.memory.len() / WASM_PAGE_SIZE) as u32;
                    let new_pages = cur_pages.saturating_add(delta);
                    if new_pages > self.module.max_memory_pages {
                        stack.push(Val::I32(-1));
                    } else {
                        self.memory.resize(new_pages as usize * WASM_PAGE_SIZE, 0);
                        stack.push(Val::I32(cur_pages as i32));
                    }
                    pc += 1;
                }
                Instr::I32Const(v) => {
                    stack.push(Val::I32(*v));
                    pc += 1;
                }
                Instr::I64Const(v) => {
                    stack.push(Val::I64(*v));
                    pc += 1;
                }
                Instr::I32Eqz => {
                    let a = pop_i32(&mut stack)?;
                    stack.push(Val::I32(i32::from(a == 0)));
                    pc += 1;
                }
                Instr::I32Eq => binop_i32(&mut stack, &mut pc, |a, b| i32::from(a == b))?,
                Instr::I32Ne => binop_i32(&mut stack, &mut pc, |a, b| i32::from(a != b))?,
                Instr::I32LtS => binop_i32(&mut stack, &mut pc, |a, b| i32::from(a < b))?,
                Instr::I32LtU => binop_i32(&mut stack, &mut pc, |a, b| {
                    i32::from((a as u32) < (b as u32))
                })?,
                Instr::I32GtS => binop_i32(&mut stack, &mut pc, |a, b| i32::from(a > b))?,
                Instr::I32GtU => binop_i32(&mut stack, &mut pc, |a, b| {
                    i32::from((a as u32) > (b as u32))
                })?,
                Instr::I32LeS => binop_i32(&mut stack, &mut pc, |a, b| i32::from(a <= b))?,
                Instr::I32LeU => binop_i32(&mut stack, &mut pc, |a, b| {
                    i32::from((a as u32) <= (b as u32))
                })?,
                Instr::I32GeS => binop_i32(&mut stack, &mut pc, |a, b| i32::from(a >= b))?,
                Instr::I32GeU => binop_i32(&mut stack, &mut pc, |a, b| {
                    i32::from((a as u32) >= (b as u32))
                })?,
                Instr::I32Add => binop_i32(&mut stack, &mut pc, i32::wrapping_add)?,
                Instr::I32Sub => binop_i32(&mut stack, &mut pc, i32::wrapping_sub)?,
                Instr::I32Mul => binop_i32(&mut stack, &mut pc, i32::wrapping_mul)?,
                Instr::I32DivS => {
                    let b = pop_i32(&mut stack)?;
                    let a = pop_i32(&mut stack)?;
                    if b == 0 || (a == i32::MIN && b == -1) {
                        return Err(WasmError::Trap("integer division trap".into()));
                    }
                    stack.push(Val::I32(a.wrapping_div(b)));
                    pc += 1;
                }
                Instr::I32DivU => {
                    let b = pop_i32(&mut stack)? as u32;
                    let a = pop_i32(&mut stack)? as u32;
                    if b == 0 {
                        return Err(WasmError::Trap("integer divide by zero".into()));
                    }
                    stack.push(Val::I32((a / b) as i32));
                    pc += 1;
                }
                Instr::I32RemS => {
                    let b = pop_i32(&mut stack)?;
                    let a = pop_i32(&mut stack)?;
                    if b == 0 {
                        return Err(WasmError::Trap("integer remainder by zero".into()));
                    }
                    stack.push(Val::I32(a.wrapping_rem(b)));
                    pc += 1;
                }
                Instr::I32RemU => {
                    let b = pop_i32(&mut stack)? as u32;
                    let a = pop_i32(&mut stack)? as u32;
                    if b == 0 {
                        return Err(WasmError::Trap("integer remainder by zero".into()));
                    }
                    stack.push(Val::I32((a % b) as i32));
                    pc += 1;
                }
                Instr::I32And => binop_i32(&mut stack, &mut pc, |a, b| a & b)?,
                Instr::I32Or => binop_i32(&mut stack, &mut pc, |a, b| a | b)?,
                Instr::I32Xor => binop_i32(&mut stack, &mut pc, |a, b| a ^ b)?,
                Instr::I32Shl => binop_i32(&mut stack, &mut pc, |a, b| a.wrapping_shl(b as u32))?,
                Instr::I32ShrS => binop_i32(&mut stack, &mut pc, |a, b| a.wrapping_shr(b as u32))?,
                Instr::I32ShrU => binop_i32(&mut stack, &mut pc, |a, b| {
                    ((a as u32).wrapping_shr(b as u32)) as i32
                })?,
                Instr::I64ExtendI32S => {
                    let a = pop_i32(&mut stack)?;
                    stack.push(Val::I64(i64::from(a)));
                    pc += 1;
                }
                Instr::I64ExtendI32U => {
                    let a = pop_i32(&mut stack)? as u32;
                    stack.push(Val::I64(i64::from(a)));
                    pc += 1;
                }
                Instr::I32WrapI64 => {
                    let a = pop_i64(&mut stack)?;
                    stack.push(Val::I32(a as i32));
                    pc += 1;
                }
                Instr::I64Add => binop_i64(&mut stack, &mut pc, i64::wrapping_add)?,
                Instr::I64And => binop_i64(&mut stack, &mut pc, |a, b| a & b)?,
                Instr::I64Or => binop_i64(&mut stack, &mut pc, |a, b| a | b)?,
                Instr::I64Shl => binop_i64(&mut stack, &mut pc, |a, b| a.wrapping_shl(b as u32))?,
                Instr::I64ShrU => binop_i64(&mut stack, &mut pc, |a, b| {
                    ((a as u64).wrapping_shr(b as u32)) as i64
                })?,
            }
        }

        let res_cnt = ftype.results.len();
        if stack.len() < res_cnt {
            return Err(WasmError::Trap("missing return value on stack".into()));
        }
        let start = stack.len() - res_cnt;
        Ok(stack.drain(start..).collect())
    }

    fn branch_to(
        &self,
        depth: u32,
        labels: &mut Vec<LabelFrame>,
        stack: &mut Vec<Val>,
    ) -> Result<usize, WasmError> {
        let d = depth as usize;
        if d >= labels.len() {
            return Err(WasmError::Trap(format!(
                "branch label {depth} out of bounds"
            )));
        }
        let target_idx = labels.len() - 1 - d;
        let frame = labels[target_idx].clone();
        let keep_arity = if frame.kind == LabelKind::Loop {
            0
        } else {
            frame.arity
        };

        let mut kept = if keep_arity > 0 {
            let start = stack.len().saturating_sub(keep_arity);
            stack.drain(start..).collect()
        } else {
            Vec::new()
        };
        stack.truncate(frame.stack_height);
        stack.append(&mut kept);

        match frame.kind {
            LabelKind::Loop => {
                labels.truncate(target_idx + 1);
                Ok(frame.start_pc + 1)
            }
            LabelKind::Block | LabelKind::If => {
                labels.truncate(target_idx);
                Ok(frame.end_pc + 1)
            }
            LabelKind::Func => {
                labels.clear();
                Ok(frame.end_pc)
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LabelKind {
    Func,
    Block,
    Loop,
    If,
}

#[derive(Debug, Clone)]
struct LabelFrame {
    kind: LabelKind,
    arity: usize,
    stack_height: usize,
    start_pc: usize,
    end_pc: usize,
}

fn pop_i32(stack: &mut Vec<Val>) -> Result<i32, WasmError> {
    match stack.pop() {
        Some(Val::I32(v)) => Ok(v),
        Some(Val::I64(_)) => Err(WasmError::Trap("expected i32 on stack, found i64".into())),
        None => Err(WasmError::Trap("stack underflow (expected i32)".into())),
    }
}

fn pop_i64(stack: &mut Vec<Val>) -> Result<i64, WasmError> {
    match stack.pop() {
        Some(Val::I64(v)) => Ok(v),
        Some(Val::I32(_)) => Err(WasmError::Trap("expected i64 on stack, found i32".into())),
        None => Err(WasmError::Trap("stack underflow (expected i64)".into())),
    }
}

fn binop_i32<F>(stack: &mut Vec<Val>, pc: &mut usize, f: F) -> Result<(), WasmError>
where
    F: FnOnce(i32, i32) -> i32,
{
    let b = pop_i32(stack)?;
    let a = pop_i32(stack)?;
    stack.push(Val::I32(f(a, b)));
    *pc += 1;
    Ok(())
}

fn binop_i64<F>(stack: &mut Vec<Val>, pc: &mut usize, f: F) -> Result<(), WasmError>
where
    F: FnOnce(i64, i64) -> i64,
{
    let b = pop_i64(stack)?;
    let a = pop_i64(stack)?;
    stack.push(Val::I64(f(a, b)));
    *pc += 1;
    Ok(())
}

fn decode_func_body(
    type_idx: u32,
    raw: &[u8],
    types: &[FuncType],
) -> Result<DecodedFunc, WasmError> {
    let mut r = BinReader { bytes: raw, pos: 0 };
    let local_groups = r.read_leb_u32()?;
    let mut locals = Vec::new();
    for _ in 0..local_groups {
        let count = r.read_leb_u32()?;
        let vt = r.read_valtype()?;
        for _ in 0..count {
            locals.push(vt);
        }
    }

    let mut instrs = Vec::new();
    let mut end_targets = BTreeMap::new();
    let mut else_targets = BTreeMap::new();
    let mut ctrl_stack: Vec<(bool, Option<usize>)> = vec![(false, None)];

    while !r.at_eof() {
        let op = r.read_u8()?;
        let pc = instrs.len();
        let instr = match op {
            0x00 => Instr::Unreachable,
            0x01 => Instr::Nop,
            0x02 => {
                let arity = r.read_blocktype(types)?;
                ctrl_stack.push((false, Some(pc)));
                Instr::Block(arity)
            }
            0x03 => {
                let arity = r.read_blocktype(types)?;
                ctrl_stack.push((false, Some(pc)));
                Instr::Loop(arity)
            }
            0x04 => {
                let arity = r.read_blocktype(types)?;
                ctrl_stack.push((true, Some(pc)));
                Instr::If(arity)
            }
            0x05 => {
                if let Some((true, Some(if_pc))) = ctrl_stack.last().copied() {
                    else_targets.insert(if_pc, pc);
                }
                Instr::Else
            }
            0x0b => {
                if let Some((_, Some(start_pc))) = ctrl_stack.pop() {
                    end_targets.insert(start_pc, pc);
                }
                Instr::End
            }
            0x0c => Instr::Br(r.read_leb_u32()?),
            0x0d => Instr::BrIf(r.read_leb_u32()?),
            0x0f => Instr::Return,
            0x10 => Instr::Call(r.read_leb_u32()?),
            0x1a => Instr::Drop,
            0x1b => Instr::Select,
            0x20 => Instr::LocalGet(r.read_leb_u32()?),
            0x21 => Instr::LocalSet(r.read_leb_u32()?),
            0x22 => Instr::LocalTee(r.read_leb_u32()?),
            0x23 => Instr::GlobalGet(r.read_leb_u32()?),
            0x24 => Instr::GlobalSet(r.read_leb_u32()?),
            0x28 => {
                let _align = r.read_leb_u32()?;
                Instr::I32Load(r.read_leb_u32()?)
            }
            0x2c => {
                let _align = r.read_leb_u32()?;
                Instr::I32Load8S(r.read_leb_u32()?)
            }
            0x2d => {
                let _align = r.read_leb_u32()?;
                Instr::I32Load8U(r.read_leb_u32()?)
            }
            0x36 => {
                let _align = r.read_leb_u32()?;
                Instr::I32Store(r.read_leb_u32()?)
            }
            0x3a => {
                let _align = r.read_leb_u32()?;
                Instr::I32Store8(r.read_leb_u32()?)
            }
            0x3f => {
                let _mem_idx = r.read_u8()?;
                Instr::MemorySize
            }
            0x40 => {
                let _mem_idx = r.read_u8()?;
                Instr::MemoryGrow
            }
            0x41 => Instr::I32Const(r.read_leb_i32()?),
            0x42 => Instr::I64Const(r.read_leb_i64()?),
            0x45 => Instr::I32Eqz,
            0x46 => Instr::I32Eq,
            0x47 => Instr::I32Ne,
            0x48 => Instr::I32LtS,
            0x49 => Instr::I32LtU,
            0x4a => Instr::I32GtS,
            0x4b => Instr::I32GtU,
            0x4c => Instr::I32LeS,
            0x4d => Instr::I32LeU,
            0x4e => Instr::I32GeS,
            0x4f => Instr::I32GeU,
            0x6a => Instr::I32Add,
            0x6b => Instr::I32Sub,
            0x6c => Instr::I32Mul,
            0x6d => Instr::I32DivS,
            0x6e => Instr::I32DivU,
            0x6f => Instr::I32RemS,
            0x70 => Instr::I32RemU,
            0x71 => Instr::I32And,
            0x72 => Instr::I32Or,
            0x73 => Instr::I32Xor,
            0x74 => Instr::I32Shl,
            0x75 => Instr::I32ShrS,
            0x76 => Instr::I32ShrU,
            0xac => Instr::I64ExtendI32S,
            0xad => Instr::I64ExtendI32U,
            0xa7 => Instr::I32WrapI64,
            0x7c => Instr::I64Add,
            0x83 => Instr::I64And,
            0x84 => Instr::I64Or,
            0x86 => Instr::I64Shl,
            0x88 => Instr::I64ShrU,
            other => {
                return Err(WasmError::InvalidBinary(format!(
                    "unsupported WASM opcode 0x{other:02x}"
                )))
            }
        };
        instrs.push(instr);
    }

    Ok(DecodedFunc {
        type_idx,
        locals,
        instrs,
        end_targets,
        else_targets,
    })
}

struct BinReader<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> BinReader<'a> {
    const fn at_eof(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    fn read_u8(&mut self) -> Result<u8, WasmError> {
        let b = *self
            .bytes
            .get(self.pos)
            .ok_or_else(|| WasmError::InvalidBinary("unexpected EOF".into()))?;
        self.pos += 1;
        Ok(b)
    }

    fn read_leb_u32(&mut self) -> Result<u32, WasmError> {
        let mut result = 0u32;
        let mut shift = 0u32;
        loop {
            let b = self.read_u8()?;
            result |= u32::from(b & 0x7f) << shift;
            if b & 0x80 == 0 {
                return Ok(result);
            }
            shift += 7;
            if shift >= 35 {
                return Err(WasmError::InvalidBinary("LEB128 u32 overflow".into()));
            }
        }
    }

    fn read_leb_i32(&mut self) -> Result<i32, WasmError> {
        let mut result = 0i32;
        let mut shift = 0u32;
        let mut b;
        loop {
            b = self.read_u8()?;
            result |= i32::from(b & 0x7f).wrapping_shl(shift);
            shift += 7;
            if b & 0x80 == 0 {
                break;
            }
            if shift >= 35 {
                return Err(WasmError::InvalidBinary("LEB128 i32 overflow".into()));
            }
        }
        if shift < 32 && (b & 0x40) != 0 {
            result |= !0i32 << shift;
        }
        Ok(result)
    }

    fn read_leb_i64(&mut self) -> Result<i64, WasmError> {
        let mut result = 0i64;
        let mut shift = 0u32;
        let mut b;
        loop {
            b = self.read_u8()?;
            result |= i64::from(b & 0x7f).wrapping_shl(shift);
            shift += 7;
            if b & 0x80 == 0 {
                break;
            }
            if shift >= 70 {
                return Err(WasmError::InvalidBinary("LEB128 i64 overflow".into()));
            }
        }
        if shift < 64 && (b & 0x40) != 0 {
            result |= !0i64 << shift;
        }
        Ok(result)
    }

    fn read_valtype(&mut self) -> Result<ValType, WasmError> {
        match self.read_u8()? {
            0x7f => Ok(ValType::I32),
            0x7e => Ok(ValType::I64),
            other => Err(WasmError::InvalidBinary(format!(
                "unsupported valtype 0x{other:02x}"
            ))),
        }
    }

    fn read_blocktype(&mut self, types: &[FuncType]) -> Result<usize, WasmError> {
        let v = self.read_leb_i32()?;
        match v {
            -64 => Ok(0),     // 0x40 empty block
            -1 | -2 => Ok(1), // i32 | i64 single result
            idx if idx >= 0 => types
                .get(idx as usize)
                .map(|t| t.results.len())
                .ok_or_else(|| WasmError::InvalidBinary("invalid block type index".into())),
            other => Err(WasmError::InvalidBinary(format!(
                "unsupported blocktype {other}"
            ))),
        }
    }

    fn read_name(&mut self) -> Result<String, WasmError> {
        let len = self.read_leb_u32()? as usize;
        let end = self
            .pos
            .checked_add(len)
            .filter(|&e| e <= self.bytes.len())
            .ok_or_else(|| WasmError::InvalidBinary("truncated UTF-8 export name".into()))?;
        let s = std::str::from_utf8(&self.bytes[self.pos..end])
            .map_err(|_| WasmError::InvalidBinary("invalid UTF-8 export name".into()))?
            .to_string();
        self.pos = end;
        Ok(s)
    }

    fn read_init_const_expr(&mut self) -> Result<Val, WasmError> {
        let val = match self.read_u8()? {
            0x41 => Val::I32(self.read_leb_i32()?),
            0x42 => Val::I64(self.read_leb_i64()?),
            other => {
                return Err(WasmError::InvalidBinary(format!(
                    "unsupported init_expr opcode 0x{other:02x}"
                )))
            }
        };
        if self.read_u8()? != 0x0b {
            return Err(WasmError::InvalidBinary(
                "expected 0x0b end opcode after init_expr".into(),
            ));
        }
        Ok(val)
    }
}
