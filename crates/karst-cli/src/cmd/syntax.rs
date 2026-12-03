use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process;

use karst_semantics::{
    classify_hint, extract_file_dependencies, parse_data_type, validate_type_for_storage, HintClass,
};
use karst_syntax::ast::{
    Expr, FileItem, Hint, ModelDef, Query, SetExpr, Statement, StorageSpec, TableWithJoins,
};
use karst_syntax::{format_sql, interpolate_template_vars, normalize_file, parse_file};

use crate::common::*;

pub(crate) fn cmd_parse(path: &str, source: &str, flags: &[String]) {
    let mut vars = BTreeMap::new();
    let mut i = 0;
    while i < flags.len() {
        match flags[i].as_str() {
            "--var" => {
                let Some(pair) = flags.get(i + 1) else {
                    eprintln!("error: `--var` requires `KEY=VAL`");
                    process::exit(2);
                };
                let Some((k, v)) = pair.split_once('=') else {
                    eprintln!("error: `--var` expects `KEY=VAL`, got `{pair}`");
                    process::exit(2);
                };
                if k.trim().is_empty() {
                    eprintln!("error: `--var` key must not be empty");
                    process::exit(2);
                }
                vars.insert(k.trim().to_string(), v.to_string());
                i += 2;
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }

    let rendered = interpolate_template_vars(source, &vars);
    let parsed = parse_file(&rendered);
    let has_errors = report_diagnostics(path, &rendered, &parsed.diagnostics);
    println!("Parsed {} item(s) from {path}:", parsed.value.len());
    for (idx, item) in parsed.value.iter().enumerate() {
        println!("  [{idx}] {item:#?}");
    }
    if has_errors {
        process::exit(1);
    }
}

pub(crate) fn cmd_fmt(target: &Path, flags: &[String]) {
    let mut check = false;
    let mut write = false;
    for flag in flags {
        match flag.as_str() {
            "--check" => check = true,
            "--write" | "-w" => write = true,
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }
    if check && write {
        eprintln!("error: `--check` and `--write` are mutually exclusive");
        process::exit(2);
    }

    if target.is_file() && !check && !write {
        let path_str = target.to_string_lossy();
        let source = fs::read_to_string(target).unwrap_or_else(|err| {
            eprintln!("error: failed to read `{path_str}`: {err}");
            process::exit(1);
        });
        let formatted = format_sql(&source);
        let has_errors = report_diagnostics(&path_str, &source, &formatted.diagnostics);
        print!("{}", formatted.value);
        if has_errors {
            process::exit(1);
        }
        return;
    }

    let files = if target.is_dir() {
        if !check && !write {
            eprintln!("error: formatting a directory requires `--check` or `--write`");
            process::exit(2);
        }
        let mut collected = Vec::new();
        collect_sql_files_recursive(target, &mut collected);
        collected
    } else if target.is_file() {
        vec![target.to_path_buf()]
    } else {
        eprintln!("error: `{}` does not exist", target.display());
        process::exit(1);
    };

    let mut parse_errors = 0usize;
    let mut changed = 0usize;
    for file in &files {
        let path_str = file.to_string_lossy();
        let src = match fs::read_to_string(file) {
            Ok(s) => s,
            Err(err) => {
                eprintln!("error: failed to read `{path_str}`: {err}");
                parse_errors += 1;
                continue;
            }
        };
        let formatted = format_sql(&src);
        if report_diagnostics(&path_str, &src, &formatted.diagnostics) {
            parse_errors += 1;
            continue;
        }
        if formatted.value != src {
            changed += 1;
            if check {
                eprintln!("Would reformat: {path_str}");
            } else if write {
                if let Err(err) = fs::write(file, &formatted.value) {
                    eprintln!("error writing `{path_str}`: {err}");
                    parse_errors += 1;
                } else {
                    println!("Formatted: {path_str}");
                }
            }
        }
    }

    if check {
        if parse_errors > 0 || changed > 0 {
            eprintln!(
                "Format check failed across {} file(s): {changed} need formatting, {parse_errors} parse error(s)",
                files.len()
            );
            process::exit(1);
        }
        println!("Format check passed ({} file(s))", files.len());
    } else if write {
        println!("Formatted {changed} of {} file(s)", files.len());
        if parse_errors > 0 {
            process::exit(1);
        }
    }
}

pub(crate) fn cmd_deps(path: &str, source: &str) {
    let parsed = parse_file(source);
    let has_errors = report_diagnostics(path, source, &parsed.diagnostics);
    let deps = extract_file_dependencies(&parsed.value);
    if deps.is_empty() {
        println!("(no external table dependencies)");
    } else {
        for dep in deps {
            println!("{}", dep.display_name());
        }
    }
    if has_errors {
        process::exit(1);
    }
}

pub(crate) fn cmd_check(path: &str, source: &str) {
    let parsed = parse_file(source);
    let has_errors = report_diagnostics(path, source, &parsed.diagnostics);

    let mut check_failed = has_errors;
    for item in &parsed.value {
        if let FileItem::Model(model) = item {
            check_model(model, &mut check_failed);
        } else if let FileItem::Statement(Statement::CreateTable(ct)) = item {
            if let Some(storage) = &ct.storage {
                let target = storage_target(storage);
                for col in &ct.columns {
                    if let Some(dt) = parse_data_type(&col.data_type) {
                        for msg in validate_type_for_storage(&dt, target) {
                            eprintln!(
                                "check error: column `{}` on `{}`: {msg}",
                                col.name.value,
                                ct.name.display_name()
                            );
                            check_failed = true;
                        }
                    }
                }
            }
        }
    }

    let normalized = normalize_file(&parsed.value);
    let digest = fnv1a_64_hex(normalized.as_bytes());
    let deps = extract_file_dependencies(&parsed.value);

    println!("ok: {path}");
    println!("  normalized_hash_preview (fnv1a64): {digest}");
    println!("  dependencies: {}", deps.len());

    if check_failed {
        process::exit(1);
    }
}

fn check_model(model: &ModelDef, check_failed: &mut bool) {
    let name = model.header.name.display_name();
    println!("model: {name}");
    if let Some(storage) = &model.header.storage {
        let target = storage_target(storage);
        println!("  storage_target: {target:?}");
        if let StorageSpec::HybridTiered(hyb) = storage {
            if hyb.offload_after.is_none() {
                eprintln!("  warning: HYBRID_TIERED model `{name}` has no `offload_after`");
            }
        }
    }
    if let Some(q) = &model.query {
        let mut hints = Vec::new();
        collect_query_hints(q, &mut hints);
        for hint in hints {
            let class = classify_hint(&hint);
            let label = match class {
                HintClass::ExecutionOnly => "execution_only",
                HintClass::Semantic => "semantic",
            };
            println!("  hint [{label}]: {hint:?}");
        }
        // Validate explicit CAST(...) target types against model storage target
        if let Some(storage) = &model.header.storage {
            let target = storage_target(storage);
            let mut casts = Vec::new();
            collect_query_casts(q, &mut casts);
            for raw_ty in casts {
                if let Some(dt) = parse_data_type(&raw_ty) {
                    for msg in validate_type_for_storage(&dt, target) {
                        eprintln!("check error: CAST AS {raw_ty} in `{name}`: {msg}");
                        *check_failed = true;
                    }
                }
            }
        }
    }
}

fn collect_query_hints(q: &Query, out: &mut Vec<Hint>) {
    for cte in &q.with {
        collect_query_hints(&cte.query, out);
    }
    collect_set_expr_hints(&q.body, out);
}

fn collect_set_expr_hints(body: &SetExpr, out: &mut Vec<Hint>) {
    match body {
        SetExpr::Select(sel) => {
            out.extend(sel.hints.iter().cloned());
            for twj in &sel.from {
                collect_twj_hints(twj, out);
            }
        }
        SetExpr::SetOp { left, right, .. } => {
            collect_set_expr_hints(left, out);
            collect_set_expr_hints(right, out);
        }
        SetExpr::Values(_) => {}
    }
}

fn collect_twj_hints(twj: &TableWithJoins, out: &mut Vec<Hint>) {
    for j in &twj.joins {
        out.extend(j.hints.iter().cloned());
    }
}

fn collect_query_casts(q: &Query, out: &mut Vec<String>) {
    for cte in &q.with {
        collect_query_casts(&cte.query, out);
    }
    if let SetExpr::Select(sel) = &q.body {
        for item in &sel.projection {
            if let karst_syntax::ast::SelectItem::Expr { expr, .. } = item {
                collect_expr_casts(expr, out);
            }
        }
    }
}

fn collect_expr_casts(expr: &Expr, out: &mut Vec<String>) {
    match expr {
        Expr::Cast {
            expr, data_type, ..
        } => {
            out.push(data_type.clone());
            collect_expr_casts(expr, out);
        }
        Expr::UnaryOp { expr, .. } => collect_expr_casts(expr, out),
        Expr::BinaryOp { left, right, .. } => {
            collect_expr_casts(left, out);
            collect_expr_casts(right, out);
        }
        Expr::Function { args, .. } | Expr::MacroCall { args, .. } => {
            for a in args {
                collect_expr_casts(a, out);
            }
        }
        _ => {}
    }
}
