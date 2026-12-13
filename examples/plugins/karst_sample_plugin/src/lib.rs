#![allow(clippy::missing_safety_doc)]

//! Reference Rust (`wasm32-unknown-unknown`) plugin implementing the Karst Tier-2 ABI v1
//! contract (`karst_abi_version`, `karst_alloc`, `eval_macro`, `generate_models`, `lint_plan`)
//! with zero external crate dependencies and zero host imports.

fn leak_bytes(bytes: Vec<u8>) -> i64 {
    let len = bytes.len() as u32;
    let mut boxed = bytes.into_boxed_slice();
    let ptr = boxed.as_mut_ptr() as u32;
    core::mem::forget(boxed);
    ((i64::from(ptr)) << 32) | i64::from(len)
}

unsafe fn read_input<'a>(ptr: i32, len: i32) -> &'a str {
    if ptr == 0 || len <= 0 {
        return "";
    }
    let slice = core::slice::from_raw_parts(ptr as u32 as *const u8, len as usize);
    core::str::from_utf8(slice).unwrap_or("")
}

fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}

fn extract_json_string(json: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let pos = json.find(&needle)?;
    let rest = &json[pos + needle.len()..];
    let colon = rest.find(':')?;
    let after = rest[colon + 1..].trim_start();
    if !after.starts_with('"') {
        return None;
    }
    let mut out = String::new();
    let mut chars = after[1..].chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(esc) = chars.next() {
                match esc {
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    other => out.push(other),
                }
            }
        } else if c == '"' {
            return Some(out);
        } else {
            out.push(c);
        }
    }
    None
}

fn extract_json_string_array(json: &str, key: &str) -> Vec<String> {
    let needle = format!("\"{key}\"");
    let Some(pos) = json.find(&needle) else {
        return Vec::new();
    };
    let rest = &json[pos + needle.len()..];
    let Some(colon) = rest.find(':') else {
        return Vec::new();
    };
    let after = rest[colon + 1..].trim_start();
    if !after.starts_with('[') {
        return Vec::new();
    }
    let mut items = Vec::new();
    let mut chars = after[1..].chars();
    let mut in_str = false;
    let mut cur = String::new();
    while let Some(c) = chars.next() {
        if in_str {
            if c == '\\' {
                if let Some(esc) = chars.next() {
                    cur.push(esc);
                }
            } else if c == '"' {
                in_str = false;
                items.push(cur.clone());
                cur.clear();
            } else {
                cur.push(c);
            }
        } else if c == '"' {
            in_str = true;
        } else if c == ']' {
            break;
        }
    }
    items
}

#[no_mangle]
pub extern "C" fn karst_abi_version() -> i32 {
    1
}

#[no_mangle]
pub extern "C" fn karst_alloc(len: i32) -> i32 {
    let size = usize::try_from(len.max(1)).unwrap_or(1);
    let mut buf = vec![0u8; size];
    let ptr = buf.as_mut_ptr() as i32;
    core::mem::forget(buf);
    ptr
}

#[no_mangle]
pub extern "C" fn eval_macro(ptr: i32, len: i32) -> i64 {
    let input = unsafe { read_input(ptr, len) };
    let macro_name = extract_json_string(input, "macro_name").unwrap_or_default();
    let args = extract_json_string_array(input, "args");
    let scale = 100.0_f64;

    let sql_fragment = if macro_name == "safe_pct" && args.len() >= 2 {
        let num = &args[0];
        let denom = &args[1];
        format!(
            "CASE WHEN ({denom}) = 0 THEN 0.0 ELSE (CAST({num} AS DOUBLE) / CAST({denom} AS DOUBLE)) * {scale:.1} END"
        )
    } else if let Some(first) = args.first() {
        format!("COALESCE({first}, 0.0)")
    } else {
        "0.0".to_string()
    };

    let out = format!("{{\"sql_fragment\":\"{}\"}}", json_escape(&sql_fragment));
    leak_bytes(out.into_bytes())
}

#[no_mangle]
pub extern "C" fn generate_models(ptr: i32, len: i32) -> i64 {
    let input = unsafe { read_input(ptr, len) };
    let project = extract_json_string(input, "project").unwrap_or_else(|| "lakehouse".to_string());
    let env = extract_json_string(input, "env").unwrap_or_else(|| "dev".to_string());
    let env_sanitized: String = env
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();

    let sql = format!(
        "MODEL (name lakehouse.gold.plugin_health_{env_sanitized}, kind FULL);\n\
         SELECT '{}' AS project_name, '{}' AS env_name, 1.0 AS health_score;",
        project.replace('\'', "''"),
        env.replace('\'', "''")
    );
    let vpath = format!("virtual/plugin_health_{env_sanitized}.sql");
    let out = format!(
        "{{\"models\":[{{\"virtual_path\":\"{}\",\"sql\":\"{}\"}}]}}",
        json_escape(&vpath),
        json_escape(&sql)
    );
    leak_bytes(out.into_bytes())
}

#[no_mangle]
pub extern "C" fn lint_plan(ptr: i32, len: i32) -> i64 {
    let input = unsafe { read_input(ptr, len) };
    let out = if input.contains("orders_daily_mv") {
        r#"{"diagnostics":[{"severity":"warning","model":"orders_daily_mv","message":"real wasm32 plugin checked orders_daily_mv"}]}"#
            .to_string()
    } else {
        r#"{"diagnostics":[]}"#.to_string()
    };
    leak_bytes(out.into_bytes())
}
