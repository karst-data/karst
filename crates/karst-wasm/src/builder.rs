//! Spec-compliant WebAssembly 1.0 binary emitter (`WasmModuleBuilder`) and plugin helpers.

use crate::vm::{ExportKind, FuncType, ValType};

pub struct WasmModuleBuilder {
    types: Vec<FuncType>,
    funcs: Vec<(u32, Vec<ValType>, Vec<u8>)>,
    initial_memory_pages: Option<u32>,
    globals: Vec<(ValType, bool, i32)>,
    exports: Vec<(String, ExportKind, u32)>,
    data_segments: Vec<(u32, Vec<u8>)>,
}

impl Default for WasmModuleBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl WasmModuleBuilder {
    #[must_use]
    pub fn new() -> Self {
        Self {
            types: Vec::new(),
            funcs: Vec::new(),
            initial_memory_pages: None,
            globals: Vec::new(),
            exports: Vec::new(),
            data_segments: Vec::new(),
        }
    }

    pub fn set_memory(&mut self, initial_pages: u32, export_name: Option<&str>) {
        self.initial_memory_pages = Some(initial_pages);
        if let Some(name) = export_name {
            self.exports.push((name.to_string(), ExportKind::Memory, 0));
        }
    }

    pub fn add_i32_global(&mut self, mutable: bool, init: i32) -> u32 {
        let idx = self.globals.len() as u32;
        self.globals.push((ValType::I32, mutable, init));
        idx
    }

    pub fn add_data(&mut self, offset: u32, bytes: &[u8]) {
        self.data_segments.push((offset, bytes.to_vec()));
    }

    pub fn add_func(
        &mut self,
        params: Vec<ValType>,
        results: Vec<ValType>,
        locals: Vec<ValType>,
        body: Vec<u8>,
        export_name: Option<&str>,
    ) -> u32 {
        let type_idx = self.types.len() as u32;
        self.types.push(FuncType { params, results });
        let func_idx = self.funcs.len() as u32;
        self.funcs.push((type_idx, locals, body));
        if let Some(name) = export_name {
            self.exports
                .push((name.to_string(), ExportKind::Func, func_idx));
        }
        func_idx
    }

    #[must_use]
    pub fn finish(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(b"\0asm\x01\x00\x00\x00");

        // Section 1: Type
        if !self.types.is_empty() {
            let mut sec = Vec::new();
            push_leb_u32(&mut sec, self.types.len() as u32);
            for t in &self.types {
                sec.push(0x60);
                push_leb_u32(&mut sec, t.params.len() as u32);
                for p in &t.params {
                    sec.push(valtype_byte(*p));
                }
                push_leb_u32(&mut sec, t.results.len() as u32);
                for r in &t.results {
                    sec.push(valtype_byte(*r));
                }
            }
            push_section(&mut out, 1, &sec);
        }

        // Section 3: Function
        if !self.funcs.is_empty() {
            let mut sec = Vec::new();
            push_leb_u32(&mut sec, self.funcs.len() as u32);
            for (type_idx, _, _) in &self.funcs {
                push_leb_u32(&mut sec, *type_idx);
            }
            push_section(&mut out, 3, &sec);
        }

        // Section 5: Memory
        if let Some(pages) = self.initial_memory_pages {
            let mut sec = Vec::new();
            push_leb_u32(&mut sec, 1);
            sec.push(0x00); // min only
            push_leb_u32(&mut sec, pages);
            push_section(&mut out, 5, &sec);
        }

        // Section 6: Global
        if !self.globals.is_empty() {
            let mut sec = Vec::new();
            push_leb_u32(&mut sec, self.globals.len() as u32);
            for (vt, mutable, init) in &self.globals {
                sec.push(valtype_byte(*vt));
                sec.push(u8::from(*mutable));
                sec.push(0x41); // i32.const
                push_leb_i32(&mut sec, *init);
                sec.push(0x0b); // end
            }
            push_section(&mut out, 6, &sec);
        }

        // Section 7: Export
        if !self.exports.is_empty() {
            let mut sec = Vec::new();
            push_leb_u32(&mut sec, self.exports.len() as u32);
            for (name, kind, idx) in &self.exports {
                push_leb_u32(&mut sec, name.len() as u32);
                sec.extend_from_slice(name.as_bytes());
                sec.push(match kind {
                    ExportKind::Func => 0x00,
                    ExportKind::Table => 0x01,
                    ExportKind::Memory => 0x02,
                    ExportKind::Global => 0x03,
                });
                push_leb_u32(&mut sec, *idx);
            }
            push_section(&mut out, 7, &sec);
        }

        // Section 10: Code
        if !self.funcs.is_empty() {
            let mut sec = Vec::new();
            push_leb_u32(&mut sec, self.funcs.len() as u32);
            for (_, locals, body) in &self.funcs {
                let mut fn_buf = Vec::new();
                if locals.is_empty() {
                    push_leb_u32(&mut fn_buf, 0);
                } else {
                    push_leb_u32(&mut fn_buf, locals.len() as u32);
                    for l in locals {
                        push_leb_u32(&mut fn_buf, 1);
                        fn_buf.push(valtype_byte(*l));
                    }
                }
                fn_buf.extend_from_slice(body);
                if fn_buf.last() != Some(&0x0b) {
                    fn_buf.push(0x0b);
                }
                push_leb_u32(&mut sec, fn_buf.len() as u32);
                sec.extend_from_slice(&fn_buf);
            }
            push_section(&mut out, 10, &sec);
        }

        // Section 11: Data
        if !self.data_segments.is_empty() {
            let mut sec = Vec::new();
            push_leb_u32(&mut sec, self.data_segments.len() as u32);
            for (offset, bytes) in &self.data_segments {
                sec.push(0x00); // active memory 0
                sec.push(0x41); // i32.const
                push_leb_i32(&mut sec, *offset as i32);
                sec.push(0x0b);
                push_leb_u32(&mut sec, bytes.len() as u32);
                sec.extend_from_slice(bytes);
            }
            push_section(&mut out, 11, &sec);
        }

        out
    }
}

/// Build an ABI v1 plugin binary serving static JSON payloads for the requested hooks.
#[must_use]
pub fn build_static_abi_v1_plugin(
    abi_version: i32,
    eval_macro_json: Option<&str>,
    generate_models_json: Option<&str>,
    lint_plan_json: Option<&str>,
) -> Vec<u8> {
    let mut b = WasmModuleBuilder::new();
    b.set_memory(1, Some("memory"));
    let bump_global = b.add_i32_global(true, 4096);

    // karst_abi_version() -> i32
    let mut ver_body = vec![0x41];
    push_leb_i32(&mut ver_body, abi_version);
    ver_body.push(0x0b);
    b.add_func(
        Vec::new(),
        vec![ValType::I32],
        Vec::new(),
        ver_body,
        Some("karst_abi_version"),
    );

    // karst_alloc(len: i32) -> i32  (old = heap; heap += len; return old)
    let alloc_body = vec![
        0x23,
        bump_global as u8, // global.get 0
        0x22,
        0x01, // local.tee 1 (save old)
        0x20,
        0x00, // local.get 0 (len)
        0x6a, // i32.add
        0x24,
        bump_global as u8, // global.set 0
        0x20,
        0x01, // local.get 1
        0x0b,
    ];
    b.add_func(
        vec![ValType::I32],
        vec![ValType::I32],
        vec![ValType::I32],
        alloc_body,
        Some("karst_alloc"),
    );

    let mut next_data_offset = 64u32;
    let mut add_static_hook = |hook_name: &str, json: &str| {
        let bytes = json.as_bytes();
        let ptr = next_data_offset;
        let len = bytes.len() as u32;
        b.add_data(ptr, bytes);
        next_data_offset = (ptr + len + 15) & !7;

        let packed = (i64::from(ptr) << 32) | i64::from(len);
        let mut body = vec![0x42]; // i64.const
        push_leb_i64(&mut body, packed);
        body.push(0x0b);
        b.add_func(
            vec![ValType::I32, ValType::I32],
            vec![ValType::I64],
            Vec::new(),
            body,
            Some(hook_name),
        );
    };

    if let Some(j) = eval_macro_json {
        add_static_hook("eval_macro", j);
    }
    if let Some(j) = generate_models_json {
        add_static_hook("generate_models", j);
    }
    if let Some(j) = lint_plan_json {
        add_static_hook("lint_plan", j);
    }

    b.finish()
}

/// Build an ABI v1 plugin whose `lint_plan(ptr, len)` loops through guest linear memory,
/// checking whether `needle` appears anywhere in the input JSON buffer.
#[must_use]
pub fn build_substr_lint_plugin(needle: &str, matched_json: &str, ok_json: &str) -> Vec<u8> {
    let mut b = WasmModuleBuilder::new();
    b.set_memory(1, Some("memory"));
    let bump_global = b.add_i32_global(true, 4096);

    let diag_ptr = 64u32;
    let diag_len = matched_json.len() as u32;
    b.add_data(diag_ptr, matched_json.as_bytes());
    let ok_ptr = (diag_ptr + diag_len + 15) & !7;
    let ok_len = ok_json.len() as u32;
    b.add_data(ok_ptr, ok_json.as_bytes());

    let diag_packed = (i64::from(diag_ptr) << 32) | i64::from(diag_len);
    let ok_packed = (i64::from(ok_ptr) << 32) | i64::from(ok_len);

    // karst_abi_version() -> 1
    let mut ver_body = vec![0x41];
    push_leb_i32(&mut ver_body, 1);
    ver_body.push(0x0b);
    b.add_func(
        Vec::new(),
        vec![ValType::I32],
        Vec::new(),
        ver_body,
        Some("karst_abi_version"),
    );

    // karst_alloc(len)
    let alloc_body = vec![
        0x23,
        bump_global as u8,
        0x22,
        0x01,
        0x20,
        0x00,
        0x6a,
        0x24,
        bump_global as u8,
        0x20,
        0x01,
        0x0b,
    ];
    b.add_func(
        vec![ValType::I32],
        vec![ValType::I32],
        vec![ValType::I32],
        alloc_body,
        Some("karst_alloc"),
    );

    // lint_plan(ptr: i32, len: i32) -> i64
    let needle_bytes = needle.as_bytes();
    let m = needle_bytes.len() as i32;
    let mut body = Vec::new();
    if m == 0 {
        body.push(0x42);
        push_leb_i64(&mut body, diag_packed);
        body.push(0x0b);
    } else {
        // block $done (0x02 0x40)
        body.extend_from_slice(&[0x02, 0x40]);
        // if len < M => br $done (0)
        body.extend_from_slice(&[0x20, 0x01, 0x41]);
        push_leb_i32(&mut body, m);
        body.extend_from_slice(&[0x48, 0x0d, 0x00]); // i32.lt_s; br_if 0
                                                     // idx = 0
        body.extend_from_slice(&[0x41, 0x00, 0x21, 0x02]);
        // loop $outer (0x03 0x40)
        body.extend_from_slice(&[0x03, 0x40]);
        // block $mismatch (0x02 0x40)
        body.extend_from_slice(&[0x02, 0x40]);
        for (k, &byte) in needle_bytes.iter().enumerate() {
            // mem[ptr + idx + k] != byte => br $mismatch (0)
            body.extend_from_slice(&[0x20, 0x00, 0x20, 0x02, 0x6a, 0x41]);
            push_leb_i32(&mut body, k as i32);
            body.extend_from_slice(&[0x6a, 0x2d, 0x00, 0x00, 0x41]); // i32.load8_u align=0 off=0
            push_leb_i32(&mut body, i32::from(byte));
            body.extend_from_slice(&[0x47, 0x0d, 0x00]); // i32.ne; br_if 0
        }
        // matched! return diag_packed
        body.push(0x42);
        push_leb_i64(&mut body, diag_packed);
        body.push(0x0f); // return
        body.push(0x0b); // end $mismatch
                         // idx = idx + 1; if idx + M <= len => br $outer (0)
        body.extend_from_slice(&[0x20, 0x02, 0x41, 0x01, 0x6a, 0x22, 0x02, 0x41]);
        push_leb_i32(&mut body, m);
        body.extend_from_slice(&[0x6a, 0x20, 0x01, 0x4c, 0x0d, 0x00]); // i32.add; local.get 1; i32.le_s; br_if 0
        body.push(0x0b); // end $outer
        body.push(0x0b); // end $done
        body.push(0x42);
        push_leb_i64(&mut body, ok_packed);
        body.push(0x0b); // end fn
    }

    b.add_func(
        vec![ValType::I32, ValType::I32],
        vec![ValType::I64],
        vec![ValType::I32],
        body,
        Some("lint_plan"),
    );

    b.finish()
}

/// Build an ABI v1 plugin whose `lint_plan` loops forever so fuel exhaustion can be verified.
#[must_use]
pub fn build_infinite_loop_plugin() -> Vec<u8> {
    let mut b = WasmModuleBuilder::new();
    b.set_memory(1, Some("memory"));
    let bump = b.add_i32_global(true, 4096);

    b.add_func(
        Vec::new(),
        vec![ValType::I32],
        Vec::new(),
        vec![0x41, 0x01, 0x0b],
        Some("karst_abi_version"),
    );
    b.add_func(
        vec![ValType::I32],
        vec![ValType::I32],
        vec![ValType::I32],
        vec![
            0x23, bump as u8, 0x22, 0x01, 0x20, 0x00, 0x6a, 0x24, bump as u8, 0x20, 0x01, 0x0b,
        ],
        Some("karst_alloc"),
    );
    // loop { br 0 }
    b.add_func(
        vec![ValType::I32, ValType::I32],
        vec![ValType::I64],
        Vec::new(),
        vec![0x03, 0x40, 0x0c, 0x00, 0x0b, 0x42, 0x00, 0x0b],
        Some("lint_plan"),
    );
    b.finish()
}

fn push_section(out: &mut Vec<u8>, id: u8, payload: &[u8]) {
    out.push(id);
    push_leb_u32(out, payload.len() as u32);
    out.extend_from_slice(payload);
}

const fn valtype_byte(vt: ValType) -> u8 {
    match vt {
        ValType::I32 => 0x7f,
        ValType::I64 => 0x7e,
    }
}

pub fn push_leb_u32(out: &mut Vec<u8>, mut val: u32) {
    loop {
        let mut b = (val & 0x7f) as u8;
        val >>= 7;
        if val != 0 {
            b |= 0x80;
        }
        out.push(b);
        if val == 0 {
            break;
        }
    }
}

pub fn push_leb_i32(out: &mut Vec<u8>, mut val: i32) {
    loop {
        let b = (val & 0x7f) as u8;
        val >>= 7;
        let done = (val == 0 && (b & 0x40) == 0) || (val == -1 && (b & 0x40) != 0);
        out.push(if done { b } else { b | 0x80 });
        if done {
            break;
        }
    }
}

pub fn push_leb_i64(out: &mut Vec<u8>, mut val: i64) {
    loop {
        let b = (val & 0x7f) as u8;
        val >>= 7;
        let done = (val == 0 && (b & 0x40) == 0) || (val == -1 && (b & 0x40) != 0);
        out.push(if done { b } else { b | 0x80 });
        if done {
            break;
        }
    }
}
