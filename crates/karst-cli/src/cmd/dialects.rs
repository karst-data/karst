use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process;

use karst_catalog_gravitino::JsonValue;
use karst_core::{build_dry_run_plan, load_project_with_vars, MacroContext};
use karst_dialects::{transpile_sql, SourceDialect};
use karst_wasm::{build_static_abi_v1_plugin, MacroRequest, WasmPlugin, ABI_VERSION, DEFAULT_FUEL};

use crate::common::*;

pub(crate) fn cmd_plugin(args: &[String]) {
    let Some(action) = args.first().map(String::as_str) else {
        eprintln!("error: `plugin` requires an action: inspect | lint | eval-macro | init-sample");
        process::exit(2);
    };

    match action {
        "init-sample" => {
            let mut out_path: Option<String> = None;
            let mut i = 1usize;
            while i < args.len() {
                match args[i].as_str() {
                    "--out" => {
                        out_path = args.get(i + 1).cloned();
                        i += 2;
                    }
                    other => {
                        eprintln!("error: unknown flag `{other}`");
                        process::exit(2);
                    }
                }
            }
            let Some(out) = out_path else {
                eprintln!("error: `plugin init-sample` requires `--out <file.wasm>`");
                process::exit(2);
            };
            let bytes = build_static_abi_v1_plugin(
                ABI_VERSION,
                Some(r#"{"sql_fragment": "COALESCE(amount, 0)"}"#),
                None,
                Some(
                    r#"{"diagnostics":[{"severity":"warning","model":"orders_daily_mv","message":"sample WASM lint advisory"}]}"#,
                ),
            );
            fs::write(&out, &bytes).unwrap_or_else(|e| {
                eprintln!("error writing `{out}`: {e}");
                process::exit(1);
            });
            println!(
                "Wrote sample ABI v1 plugin ({} bytes) to {out}",
                bytes.len()
            );
        }
        "inspect" => {
            let Some(wasm_path) = args.get(1) else {
                eprintln!("error: `plugin inspect` requires `<file.wasm>`");
                process::exit(2);
            };
            let plugin = WasmPlugin::from_file(Path::new(wasm_path)).unwrap_or_else(|e| {
                eprintln!("plugin error: {e}");
                process::exit(1);
            });
            let m = plugin.manifest();
            println!(
                "WASM Plugin `{wasm_path}`\n  abi_version: {}\n  sha256:      {}\n  hooks:       {}\n  memory:      {} page(s)",
                m.abi_version,
                m.sha256,
                if m.hooks.is_empty() {
                    "(none)".to_string()
                } else {
                    m.hooks.join(", ")
                },
                m.initial_memory_pages
            );
        }
        "eval-macro" => {
            let Some(wasm_path) = args.get(1) else {
                eprintln!("error: `plugin eval-macro` requires `<file.wasm>`");
                process::exit(2);
            };
            let mut macro_name: Option<String> = None;
            let mut macro_args = Vec::new();
            let mut env_name = "dev".to_string();
            let mut fuel = DEFAULT_FUEL;
            let mut i = 2usize;
            while i < args.len() {
                match args[i].as_str() {
                    "--macro" => {
                        macro_name = args.get(i + 1).cloned();
                        i += 2;
                    }
                    "--arg" => {
                        if let Some(v) = args.get(i + 1) {
                            macro_args.push(v.clone());
                        }
                        i += 2;
                    }
                    "--env" => {
                        if let Some(v) = args.get(i + 1) {
                            env_name = v.clone();
                        }
                        i += 2;
                    }
                    "--fuel" => {
                        if let Some(v) = args.get(i + 1).and_then(|s| s.parse().ok()) {
                            fuel = v;
                        }
                        i += 2;
                    }
                    other => {
                        eprintln!("error: unknown flag `{other}`");
                        process::exit(2);
                    }
                }
            }
            let Some(name) = macro_name else {
                eprintln!("error: `plugin eval-macro` requires `--macro <name>`");
                process::exit(2);
            };
            let plugin = WasmPlugin::from_file(Path::new(wasm_path)).unwrap_or_else(|e| {
                eprintln!("plugin error: {e}");
                process::exit(1);
            });
            let resp = plugin
                .eval_macro(
                    &MacroRequest {
                        macro_name: name,
                        args: macro_args,
                        env: env_name,
                    },
                    fuel,
                )
                .unwrap_or_else(|e| {
                    eprintln!("eval-macro error: {e}");
                    process::exit(1);
                });
            println!("{}", resp.sql_fragment);
        }
        "lint" => {
            let Some(proj_dir) = args.get(1) else {
                eprintln!("error: `plugin lint` requires `<project_dir>`");
                process::exit(2);
            };
            let mut wasm_path: Option<String> = None;
            let mut env_name: Option<String> = None;
            let mut vars: BTreeMap<String, String> = BTreeMap::new();
            let mut fuel = DEFAULT_FUEL;
            let mut i = 2usize;
            while i < args.len() {
                match args[i].as_str() {
                    "--wasm" => {
                        wasm_path = args.get(i + 1).cloned();
                        i += 2;
                    }
                    "--env" => {
                        env_name = args.get(i + 1).cloned();
                        i += 2;
                    }
                    "--var" => {
                        if let Some(pair) = args.get(i + 1) {
                            parse_var_arg(pair, &mut vars);
                            i += 2;
                        } else {
                            eprintln!("error: `--var` requires `KEY=VAL`");
                            process::exit(2);
                        }
                    }
                    "--fuel" => {
                        if let Some(v) = args.get(i + 1).and_then(|s| s.parse().ok()) {
                            fuel = v;
                        }
                        i += 2;
                    }
                    other => {
                        eprintln!("error: unknown flag `{other}`");
                        process::exit(2);
                    }
                }
            }
            let Some(wasm) = wasm_path else {
                eprintln!("error: `plugin lint` requires `--wasm <file.wasm>`");
                process::exit(2);
            };
            let project = load_project_with_vars(Path::new(proj_dir), env_name.as_deref(), &vars)
                .unwrap_or_else(|errs| {
                    for e in errs {
                        eprintln!("{e}");
                    }
                    process::exit(1);
                });
            let env = env_name.unwrap_or_else(|| project.config.default_env.clone());
            let ctx = MacroContext::default_for_env(&env, "");
            let plan = build_dry_run_plan(&project, &env, &ctx).unwrap_or_else(|errs| {
                for e in errs {
                    eprintln!("plan error: {e}");
                }
                process::exit(1);
            });
            let plugin = WasmPlugin::from_file(Path::new(&wasm)).unwrap_or_else(|e| {
                eprintln!("plugin error: {e}");
                process::exit(1);
            });
            let resp = plugin.lint_plan(&plan, fuel).unwrap_or_else(|e| {
                eprintln!("lint error: {e}");
                process::exit(1);
            });
            let mut has_error = false;
            if resp.diagnostics.is_empty() {
                println!("WASM lint `{wasm}`: 0 diagnostic(s)");
            } else {
                for d in &resp.diagnostics {
                    if d.severity.eq_ignore_ascii_case("error") {
                        has_error = true;
                    }
                    println!(
                        "[{}] {}: {}",
                        d.severity.to_uppercase(),
                        d.model.as_deref().unwrap_or("<plan>"),
                        d.message
                    );
                }
            }
            if has_error {
                process::exit(1);
            }
        }
        other => {
            eprintln!("error: unknown `plugin` action `{other}`");
            process::exit(2);
        }
    }
}

pub(crate) fn cmd_transpile(_path: &str, source: &str, flags: &[String]) {
    let mut from_raw: Option<String> = None;
    let mut explain = false;
    let mut out_path: Option<String> = None;

    let mut i = 0;
    while i < flags.len() {
        match flags[i].as_str() {
            "--from" => {
                if let Some(v) = flags.get(i + 1) {
                    from_raw = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--from` requires a value");
                    process::exit(2);
                }
            }
            "--explain" => {
                explain = true;
                i += 1;
            }
            "--out" => {
                if let Some(v) = flags.get(i + 1) {
                    out_path = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--out` requires a value");
                    process::exit(2);
                }
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }

    let Some(dialect_str) = from_raw else {
        eprintln!("error: `transpile` requires `--from <spark|hive|postgres|trino|doris>`");
        process::exit(2);
    };
    let source_dialect = SourceDialect::parse(&dialect_str).unwrap_or_else(|e| {
        eprintln!("error: {e}");
        process::exit(2);
    });

    let res = transpile_sql(source, source_dialect).unwrap_or_else(|errs| {
        for e in errs {
            eprintln!("{e}");
        }
        process::exit(1);
    });

    if let Some(out) = &out_path {
        fs::write(out, &res.sql).unwrap_or_else(|e| {
            eprintln!("error writing `{out}`: {e}");
            process::exit(1);
        });
        println!("Transpiled ({}) -> {out}", res.source_dialect.as_str());
    } else {
        print!("{}", res.sql);
    }

    if explain {
        eprintln!(
            "-- Rewrite notes ({}, {} -> doris):",
            res.notes.len(),
            res.source_dialect.as_str()
        );
        for note in &res.notes {
            eprintln!("--   [{}] {}", note.rule, note.message);
        }
        for w in &res.warnings {
            eprintln!("--   [warning] {w}");
        }
    }
}

pub(crate) fn cmd_migrate(input_dir: &Path, flags: &[String]) {
    let mut from_dialect: Option<String> = None;
    let mut out_dir: Option<PathBuf> = None;
    let mut dry_run = false;
    let mut json_output = false;

    let mut i = 0;
    while i < flags.len() {
        match flags[i].as_str() {
            "--from" => {
                if let Some(v) = flags.get(i + 1) {
                    from_dialect = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--from` requires a dialect name");
                    process::exit(2);
                }
            }
            "--out" => {
                if let Some(v) = flags.get(i + 1) {
                    out_dir = Some(PathBuf::from(v));
                    i += 2;
                } else {
                    eprintln!("error: `--out` requires a directory path");
                    process::exit(2);
                }
            }
            "--dry-run" => {
                dry_run = true;
                i += 1;
            }
            "--json" => {
                json_output = true;
                i += 1;
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }

    let Some(raw_dialect) = from_dialect else {
        eprintln!("error: `migrate` requires `--from <dialect>`");
        process::exit(2);
    };
    let dialect = SourceDialect::parse(&raw_dialect).unwrap_or_else(|e| {
        eprintln!("error: {e}");
        process::exit(2);
    });
    if !dry_run && out_dir.is_none() {
        eprintln!("error: `migrate` requires `--out <dir>` or `--dry-run`");
        process::exit(2);
    }
    if !input_dir.is_dir() {
        eprintln!("error: `{}` is not a directory", input_dir.display());
        process::exit(1);
    }

    let mut sql_files = Vec::new();
    collect_sql_files_recursive(input_dir, &mut sql_files);

    let mut succeeded: usize = 0;
    let mut failed: usize = 0;
    let mut file_objs = Vec::with_capacity(sql_files.len());
    let mut human_lines = Vec::with_capacity(sql_files.len());

    for file in &sql_files {
        let rel = file.strip_prefix(input_dir).unwrap_or(file.as_path());
        let rel_str = rel.to_string_lossy().to_string();
        let src = match fs::read_to_string(file) {
            Ok(s) => s,
            Err(e) => {
                failed += 1;
                let msg = format!("read error: {e}");
                human_lines.push(format!("  ERR  {rel_str}: {msg}"));
                let mut fobj = BTreeMap::new();
                fobj.insert("file".to_string(), JsonValue::String(rel_str));
                fobj.insert("status".to_string(), JsonValue::String("error".to_string()));
                fobj.insert("rewrites".to_string(), JsonValue::Int(0));
                fobj.insert(
                    "errors".to_string(),
                    JsonValue::Array(vec![JsonValue::String(msg)]),
                );
                file_objs.push(JsonValue::Object(fobj));
                continue;
            }
        };

        match transpile_sql(&src, dialect) {
            Ok(res) => {
                if !dry_run {
                    if let Some(ref base_out) = out_dir {
                        let dest = base_out.join(rel);
                        if let Some(parent) = dest.parent() {
                            if let Err(e) = fs::create_dir_all(parent) {
                                failed += 1;
                                let msg = format!("mkdir error: {e}");
                                human_lines.push(format!("  ERR  {rel_str}: {msg}"));
                                let mut fobj = BTreeMap::new();
                                fobj.insert("file".to_string(), JsonValue::String(rel_str));
                                fobj.insert(
                                    "status".to_string(),
                                    JsonValue::String("error".to_string()),
                                );
                                fobj.insert("rewrites".to_string(), JsonValue::Int(0));
                                fobj.insert(
                                    "errors".to_string(),
                                    JsonValue::Array(vec![JsonValue::String(msg)]),
                                );
                                file_objs.push(JsonValue::Object(fobj));
                                continue;
                            }
                        }
                        if let Err(e) = fs::write(&dest, &res.sql) {
                            failed += 1;
                            let msg = format!("write error: {e}");
                            human_lines.push(format!("  ERR  {rel_str}: {msg}"));
                            let mut fobj = BTreeMap::new();
                            fobj.insert("file".to_string(), JsonValue::String(rel_str));
                            fobj.insert(
                                "status".to_string(),
                                JsonValue::String("error".to_string()),
                            );
                            fobj.insert("rewrites".to_string(), JsonValue::Int(0));
                            fobj.insert(
                                "errors".to_string(),
                                JsonValue::Array(vec![JsonValue::String(msg)]),
                            );
                            file_objs.push(JsonValue::Object(fobj));
                            continue;
                        }
                    }
                }
                succeeded += 1;
                human_lines.push(format!("  OK   {rel_str} ({} rewrite(s))", res.notes.len()));
                let mut fobj = BTreeMap::new();
                fobj.insert("file".to_string(), JsonValue::String(rel_str));
                fobj.insert("status".to_string(), JsonValue::String("ok".to_string()));
                fobj.insert(
                    "rewrites".to_string(),
                    JsonValue::Int(i64::try_from(res.notes.len()).unwrap_or(i64::MAX)),
                );
                fobj.insert(
                    "notes".to_string(),
                    JsonValue::Array(
                        res.notes
                            .into_iter()
                            .map(|n| JsonValue::String(n.message))
                            .collect(),
                    ),
                );
                fobj.insert(
                    "warnings".to_string(),
                    JsonValue::Array(res.warnings.into_iter().map(JsonValue::String).collect()),
                );
                file_objs.push(JsonValue::Object(fobj));
            }
            Err(errs) => {
                failed += 1;
                human_lines.push(format!("  ERR  {rel_str}: {}", errs.join("; ")));
                let mut fobj = BTreeMap::new();
                fobj.insert("file".to_string(), JsonValue::String(rel_str));
                fobj.insert("status".to_string(), JsonValue::String("error".to_string()));
                fobj.insert("rewrites".to_string(), JsonValue::Int(0));
                fobj.insert(
                    "errors".to_string(),
                    JsonValue::Array(errs.into_iter().map(JsonValue::String).collect()),
                );
                file_objs.push(JsonValue::Object(fobj));
            }
        }
    }

    if json_output {
        let mut root_obj = BTreeMap::new();
        root_obj.insert(
            "dialect".to_string(),
            JsonValue::String(dialect.as_str().to_string()),
        );
        root_obj.insert(
            "total".to_string(),
            JsonValue::Int(i64::try_from(sql_files.len()).unwrap_or(i64::MAX)),
        );
        root_obj.insert(
            "succeeded".to_string(),
            JsonValue::Int(i64::try_from(succeeded).unwrap_or(i64::MAX)),
        );
        root_obj.insert(
            "failed".to_string(),
            JsonValue::Int(i64::try_from(failed).unwrap_or(i64::MAX)),
        );
        root_obj.insert("dry_run".to_string(), JsonValue::Bool(dry_run));
        root_obj.insert("files".to_string(), JsonValue::Array(file_objs));
        println!("{}", JsonValue::Object(root_obj).to_json_string());
    } else {
        println!(
            "Migrated {} file(s) from `{}`{}: {succeeded} ok, {failed} error(s)",
            sql_files.len(),
            dialect.as_str(),
            if dry_run { " (dry-run)" } else { "" }
        );
        for line in human_lines {
            println!("{line}");
        }
    }

    if failed > 0 {
        process::exit(1);
    }
}
