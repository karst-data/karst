use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process;
use std::time::{SystemTime, UNIX_EPOCH};

use karst_adapter_doris::{
    detect_doris_drift, detect_doris_drift_from_ddl, stream_load, sync_doris_schema,
    AlterPollConfig, DorisMysqlConfig, DorisMysqlExecutor, DriftStatus, MockSqlExecutor,
    SqlExecutor, StreamLoadConfig, StreamLoadFormat,
};
use karst_catalog_gravitino::{
    parse_json, GravitinoClient, HttpAuth, JsonValue, PromotionMetadata,
};
use karst_core::{
    build_dag, build_dry_run_plan, build_dry_run_plan_with_options, build_project_lineage,
    expand_query, expand_query_with_plugins, inject_virtual_model, load_project,
    render_catalog_toml, render_plan_sql, trace_column_lineage, trace_downstream_column_lineage,
    validate_bound_output_types, validate_project, ExternalMacroEvaluator, LineageHop,
    MacroContext, PlanOptions, PlanStep, PlannedModel,
};
use karst_dialects::{transpile_sql, SourceDialect};
use karst_exec::{
    cancel_temporal_step, compile_audit_sql, execute_plan_locally, execute_temporal_step,
    extract_temporal_step_requests, load_project_tests, populate_online_alters_from_ddl_dir,
    populate_online_alters_live, populate_state_plan_options, query_attribution_comment,
    render_model_test_sql, rollback_environment, run_audit, run_model_test, EnvStrategyKind,
    ExecutionConfig, RollbackConfig, StepStatus, TemporalStepRequest,
};
use karst_semantics::{
    classify_hint, classify_model_diff, extract_file_dependencies, parse_data_type,
    validate_type_for_storage, CanonicalTableRef, CatalogProvider, ColumnMeta, DataType, HintClass,
    ModelSnapshotSummary, StorageTarget,
};
use karst_state::{format_utc_timestamp, open_state_store, EnvBindingRecord};
use karst_syntax::ast::{
    Expr, FileItem, Hint, ModelDef, ModelKind, Query, SetExpr, Statement, StorageSpec,
    TableWithJoins,
};
use karst_syntax::{format_sql, normalize_file, parse_file, Diagnostic, Severity};
use karst_wasm::{
    build_static_abi_v1_plugin, MacroRequest, WasmPlugin, WasmPluginSet, ABI_VERSION, DEFAULT_FUEL,
};

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || args[0] == "--help" || args[0] == "-h" {
        print_usage();
        return;
    }

    let subcmd = args[0].as_str();
    if subcmd == "status" {
        cmd_status(&args[1..]);
        return;
    }
    if subcmd == "envs" {
        cmd_envs(&args[1..]);
        return;
    }
    if subcmd == "diff" {
        cmd_diff(&args[1..]);
        return;
    }
    if subcmd == "history" {
        cmd_history(&args[1..]);
        return;
    }
    if subcmd == "rollback" {
        cmd_rollback(&args[1..]);
        return;
    }
    if subcmd == "expire-env" {
        cmd_expire_env(&args[1..]);
        return;
    }
    if subcmd == "catalog-sync" {
        cmd_catalog_sync(&args[1..]);
        return;
    }
    if subcmd == "exec-step" {
        cmd_exec_step(&args[1..]);
        return;
    }
    if subcmd == "gc" {
        cmd_gc(&args[1..]);
        return;
    }
    if subcmd == "cancel-step" {
        cmd_cancel_step(&args[1..]);
        return;
    }
    if subcmd == "plugin" {
        cmd_plugin(&args[1..]);
        return;
    }
    if subcmd == "lsp" {
        cmd_lsp();
        return;
    }

    let Some(path) = args.get(1) else {
        eprintln!("error: missing path argument for `{subcmd}`");
        print_usage();
        process::exit(2);
    };

    match subcmd {
        "init" => {
            cmd_init(Path::new(path));
            return;
        }
        "dag" => {
            cmd_dag(Path::new(path), &args[2..]);
            return;
        }
        "docs" => {
            cmd_docs(Path::new(path), &args[2..]);
            return;
        }
        "validate" => {
            cmd_validate(Path::new(path), &args[2..]);
            return;
        }
        "migrate" => {
            cmd_migrate(Path::new(path), &args[2..]);
            return;
        }
        "plan" => {
            cmd_plan(Path::new(path), &args[2..]);
            return;
        }
        "apply" => {
            cmd_apply(Path::new(path), &args[2..]);
            return;
        }
        "drift" => {
            cmd_drift(Path::new(path), &args[2..]);
            return;
        }
        "test" => {
            cmd_test(Path::new(path), &args[2..]);
            return;
        }
        "audit" => {
            cmd_audit(Path::new(path), &args[2..]);
            return;
        }
        "export-steps" => {
            cmd_export_steps(Path::new(path), &args[2..]);
            return;
        }
        "lineage" => {
            let Some(target) = args.get(2) else {
                eprintln!("error: `lineage` requires `<model>.<column>`");
                print_usage();
                process::exit(2);
            };
            cmd_lineage(Path::new(path), target, &args[3..]);
            return;
        }
        "render" => {
            cmd_render(Path::new(path), &args[2..]);
            return;
        }
        "stream-load" => {
            cmd_stream_load(Path::new(path), &args[2..]);
            return;
        }
        "fmt" => {
            cmd_fmt(Path::new(path), &args[2..]);
            return;
        }
        "inspect" => {
            cmd_inspect(Path::new(path), &args[2..]);
            return;
        }
        _ => {}
    }

    let source = match fs::read_to_string(path) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("error: failed to read `{path}`: {err}");
            process::exit(1);
        }
    };

    match subcmd {
        "parse" => cmd_parse(path, &source),
        "deps" => cmd_deps(path, &source),
        "check" => cmd_check(path, &source),
        "transpile" => cmd_transpile(path, &source, &args[2..]),
        other => {
            eprintln!("error: unknown subcommand `{other}`");
            print_usage();
            process::exit(2);
        }
    }
}

fn cmd_lsp() {
    if let Err(err) = karst_lsp::run_stdio_server() {
        eprintln!("lsp error: {err}");
        process::exit(1);
    }
}

fn print_usage() {
    eprintln!(
        "karst — Doris 4.x + Gravitino Iceberg SQL compiler & transformation CLI\n\n\
         USAGE:\n  \
           karst parse   <file>\n  \
           karst fmt     <file|dir> [--check | --write]\n  \
           karst deps    <file>\n  \
           karst check   <file>\n  \
           karst init    <project_dir>\n  \
           karst dag     <project_dir> [--select <sel>] [--dot | --json]\n  \
           karst docs    <project_dir> [--select <sel>] [--format <md|json>] [--out <file>]\n  \
           karst inspect <project_dir> [--model <name>] [--env <env>] [--json]\n  \
           karst validate <project_dir> [--env <env>] [--plugin <file.wasm>] [--json]\n  \
           karst migrate  <input_dir> --from <spark|hive|postgres|trino|snowflake|bigquery|clickhouse|duckdb|doris> [--out <dir> | --dry-run] [--json]\n  \
           karst plan    <project_dir> [--env <env>] [--state <db|postgres://...>] [--select <sel>] [--live-ddl-dir <dir>] [--start <ts>] [--end <ts>] [--cutoff <ts>] [--evict-hot-before <ts>] [--restate] [--plugin <file.wasm>] [--json]\n  \
           karst apply   <project_dir> [--env <env>] --state <db|postgres://...> [--select <sel>] [--live-ddl-dir <dir>] [--online-alter] [--start <ts>] [--end <ts>] [--cutoff <ts>] [--evict-hot-before <ts>] [--restate] [--ttl <secs>] [--gravitino <url>] --dry-run\n  \
           karst status  --state <db|postgres://...> [--env <env>]\n  \
           karst envs    --state <db|postgres://...>\n  \
           karst diff    --state <db|postgres://...> --from <env_a> --to <env_b> [--json]\n  \
           karst history --state <db|postgres://...> [--env <env>] [--limit <n>]\n  \
           karst rollback --state <db|postgres://...> [--env <env>] [--to-plan <id>] [--strategy <doris_view|iceberg_wap>] [--dry-run | --doris-host <h> ...]\n  \
           karst expire-env --state <db|postgres://...> --env <env> [--ttl <secs>]\n  \
           karst lineage      <project_dir> <model>.<column> [--upstream | --downstream | --both] [--json]\n  \
           karst render       <project_dir> [--env <env>] [--state <db|postgres://...>] [--select <sel>] [--live-ddl-dir <dir>] [--start <ts>] [--end <ts>] [--cutoff <ts>] [--restate]\n  \
           karst catalog-sync <--gravitino <url> --metalake <ml> --catalog <cat> --schema <sch> | --doris-host <h> --schema <sch>> [--out <catalog.toml>]\n  \
           karst drift        <project_dir> --model <name> <--live-ddl <sql_file> | --doris-host <h> ...>\n  \
           karst test         <project_dir> [--test <name>] [--render-only | --doris-host <h> ...]\n  \
           karst audit        <project_dir> [--model <name>] [--env <env>] [--state <db|postgres://...>] [--json] <--render-only | --dry-run | --doris-host <h> ...>\n  \
           karst export-steps <project_dir> [--env <env>] [--state <db|postgres://...>] [--select <sel>] [--live-ddl-dir <dir>] [--start <ts>] [--end <ts>] [--restate] [--evict-hot-before <ts>] [--plugin <file.wasm>] [--workflow-id <id>] [--cutoff <ts>] [--task-queue <q>]\n  \
           karst exec-step    --payload <json_file> [--project <dir>] [--state <db|postgres://...>] [--dry-run | --doris-host <h> ...]\n  \
           karst stream-load  <file> --database <db> --table <tbl> [--format <csv|json>] [--separator <sep>] [--columns <c1,c2>] [--label <lbl>] [--fe-host <h>] [--fe-port <8030>] [--dry-run]\n  \
           karst gc           --state <db|postgres://...> [--keep-recent <n>] [--dry-run | --doris-host <h> ...]\n  \
           karst cancel-step  --connection-id <id> [--dry-run | --doris-host <h> ...]\n  \
           karst transpile    <file> --from <spark|hive|postgres|trino|snowflake|bigquery|clickhouse|duckdb|doris> [--explain] [--out <file>]\n  \
           karst plugin       <inspect|lint|eval-macro|init-sample> [options]\n  \
           karst lsp          (run JSON-RPC 2.0 Language Server over stdio)"
    );
}

fn cmd_plugin(args: &[String]) {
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
            let project = load_project(Path::new(proj_dir)).unwrap_or_else(|errs| {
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

fn cmd_transpile(_path: &str, source: &str, flags: &[String]) {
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

fn cmd_catalog_sync(flags: &[String]) {
    let mut gravitino_url: Option<String> = None;
    let mut metalake: Option<String> = None;
    let mut catalog: Option<String> = None;
    let mut schema: Option<String> = None;
    let mut iceberg_url: Option<String> = None;
    let mut iceberg_prefix: Option<String> = None;
    let mut user: Option<String> = None;
    let mut token: Option<String> = None;
    let mut out_path: Option<String> = None;
    let mut doris = DorisCliOpts::default();

    let mut i = 0;
    while i < flags.len() {
        let flag = flags[i].as_str();
        if let Some(consumed) = doris.try_consume(flag, &flags[i..]) {
            i += consumed;
            continue;
        }
        let next_val = || {
            flags.get(i + 1).cloned().unwrap_or_else(|| {
                eprintln!("error: `{flag}` requires a value");
                process::exit(2);
            })
        };
        match flag {
            "--gravitino" => {
                gravitino_url = Some(next_val());
                i += 2;
            }
            "--metalake" => {
                metalake = Some(next_val());
                i += 2;
            }
            "--catalog" => {
                catalog = Some(next_val());
                i += 2;
            }
            "--schema" => {
                schema = Some(next_val());
                i += 2;
            }
            "--iceberg" => {
                iceberg_url = Some(next_val());
                i += 2;
            }
            "--iceberg-prefix" => {
                iceberg_prefix = Some(next_val());
                i += 2;
            }
            "--user" => {
                user = Some(next_val());
                i += 2;
            }
            "--token" => {
                token = Some(next_val());
                i += 2;
            }
            "--out" => {
                out_path = Some(next_val());
                i += 2;
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }

    let (snapshot, scope_label) = if doris.host.is_some() && gravitino_url.is_none() {
        let Some(sch) = schema else {
            eprintln!("error: Doris `catalog-sync` requires `--schema <sch>`");
            process::exit(2);
        };
        let cat = catalog.unwrap_or_else(|| "internal".to_string());
        let mut exec = open_executor(false, &doris);
        let snap = sync_doris_schema(exec.as_mut(), metalake.as_deref(), &cat, &sch)
            .unwrap_or_else(|e| {
                eprintln!("doris catalog-sync error: {e}");
                process::exit(1);
            });
        let label = match &metalake {
            Some(ml) => format!("{ml}.{cat}.{sch}"),
            None => format!("{cat}.{sch}"),
        };
        (snap, label)
    } else {
        let (Some(url), Some(ml), Some(cat), Some(sch)) =
            (gravitino_url, metalake, catalog, schema)
        else {
            eprintln!(
                "error: `catalog-sync` requires --gravitino, --metalake, --catalog, and --schema (or --doris-host and --schema)"
            );
            process::exit(2);
        };

        let auth = match (token, user) {
            (Some(t), _) => HttpAuth::Bearer(t),
            (None, Some(u)) => HttpAuth::Simple(u),
            (None, None) => HttpAuth::None,
        };

        let client = GravitinoClient::new(url, auth);
        let snap = client
            .snapshot_schema(
                &ml,
                &cat,
                &sch,
                iceberg_url.as_deref(),
                iceberg_prefix.as_deref(),
            )
            .unwrap_or_else(|e| {
                eprintln!("catalog-sync error: {e}");
                process::exit(1);
            });
        (snap, format!("{ml}.{cat}.{sch}"))
    };

    let rendered = render_catalog_toml(&snapshot);
    match out_path {
        Some(path) => {
            fs::write(&path, rendered).unwrap_or_else(|e| {
                eprintln!("error writing `{path}`: {e}");
                process::exit(1);
            });
            println!(
                "Wrote {} table(s) from `{scope_label}` to {path}",
                snapshot.tables.len()
            );
        }
        None => print!("{rendered}"),
    }
}

fn cmd_drift(root: &Path, flags: &[String]) {
    let project = match load_project(root) {
        Ok(p) => p,
        Err(errs) => {
            for e in errs {
                eprintln!("{e}");
            }
            process::exit(1);
        }
    };

    let mut model_query: Option<String> = None;
    let mut live_ddl_path: Option<String> = None;
    let mut doris = DorisCliOpts::default();

    let mut i = 0;
    while i < flags.len() {
        let flag = flags[i].as_str();
        if let Some(consumed) = doris.try_consume(flag, &flags[i..]) {
            i += consumed;
            continue;
        }
        match flag {
            "--model" => {
                if let Some(v) = flags.get(i + 1) {
                    model_query = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--model` requires a value");
                    process::exit(2);
                }
            }
            "--live-ddl" => {
                if let Some(v) = flags.get(i + 1) {
                    live_ddl_path = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--live-ddl` requires a value");
                    process::exit(2);
                }
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }

    let Some(model_name) = model_query else {
        eprintln!(
            "error: `drift` requires `--model <name>` and either `--live-ddl <sql_file>` or `--doris-host <host>`"
        );
        process::exit(2);
    };
    if live_ddl_path.is_none() && doris.host.is_none() {
        eprintln!(
            "error: `drift` requires either `--live-ddl <sql_file>` or `--doris-host <host>`"
        );
        process::exit(2);
    }

    let query_lower = model_name.to_ascii_lowercase();
    let loaded_model = project
        .models
        .iter()
        .find(|m| {
            let fqn = m.canonical_name.display_fqn();
            fqn == query_lower || m.canonical_name.table == query_lower
        })
        .unwrap_or_else(|| {
            eprintln!("error: model `{model_name}` not found in project");
            process::exit(1);
        });

    let doris_spec = match &loaded_model.def.header.storage {
        Some(StorageSpec::Doris(d)) => d.clone(),
        Some(StorageSpec::HybridTiered(hyb)) => match &hyb.hot {
            karst_syntax::ast::HotTierSpec::Managed(d) => d.clone(),
            karst_syntax::ast::HotTierSpec::External { .. } => {
                eprintln!("error: model `{model_name}` has an EXTERNAL hot tier (not Doris OLAP)");
                process::exit(1);
            }
        },
        _ => {
            eprintln!("error: model `{model_name}` is not backed by Doris internal OLAP storage");
            process::exit(1);
        }
    };

    let ctx = MacroContext::default_for_env(&project.config.default_env, "");
    let plan =
        build_dry_run_plan(&project, &project.config.default_env, &ctx).unwrap_or_else(|e| {
            eprintln!("plan error: {}", e.join("; "));
            process::exit(1);
        });
    let fqn = loaded_model.canonical_name.display_fqn();
    let planned_cols = plan
        .models
        .iter()
        .find(|m| m.name == fqn)
        .map(planned_to_column_metas)
        .unwrap_or_default();

    let report = if let Some(ddl_file) = live_ddl_path {
        let live_ddl = fs::read_to_string(&ddl_file).unwrap_or_else(|e| {
            eprintln!("error reading `{ddl_file}`: {e}");
            process::exit(1);
        });
        detect_doris_drift_from_ddl(&fqn, &doris_spec, &planned_cols, &live_ddl)
    } else {
        let mut exec = open_executor(false, &doris);
        detect_doris_drift(exec.as_mut(), &fqn, &doris_spec, &planned_cols)
    }
    .unwrap_or_else(|e| {
        eprintln!("drift error: {e}");
        process::exit(1);
    });

    match report.status {
        DriftStatus::NoDrift => {
            println!("NO_DRIFT: `{fqn}` matches live DDL");
        }
        DriftStatus::OnlineAlter(stmts) => {
            println!("ONLINE_ALTER ({} statement(s)) for `{fqn}`:", stmts.len());
            for s in stmts {
                println!("  {s}");
            }
        }
        DriftStatus::ImmutableRebuild(reasons) => {
            println!("IMMUTABLE_REBUILD required for `{fqn}`:");
            for r in reasons {
                println!("  - {r}");
            }
            process::exit(1);
        }
    }
}

fn cmd_render(root: &Path, flags: &[String]) {
    let project = match load_project(root) {
        Ok(p) => p,
        Err(errs) => {
            for e in errs {
                eprintln!("{e}");
            }
            process::exit(1);
        }
    };

    let mut env_name = project.config.default_env.clone();
    let mut state_path: Option<String> = None;
    let mut live_ddl_dir: Option<String> = None;
    let mut cutoff_override: Option<String> = None;
    let mut restate = false;
    let mut model_selectors: Vec<String> = Vec::new();
    let mut ctx = MacroContext::default_for_env(&env_name, "");

    let mut i = 0;
    while i < flags.len() {
        let flag = flags[i].as_str();
        let next_val = || {
            flags.get(i + 1).cloned().unwrap_or_else(|| {
                eprintln!("error: `{flag}` requires a value");
                process::exit(2);
            })
        };
        match flag {
            "--env" => {
                env_name = next_val();
                ctx.env = env_name.clone();
                i += 2;
            }
            "--state" => {
                state_path = Some(next_val());
                i += 2;
            }
            "--live-ddl-dir" => {
                live_ddl_dir = Some(next_val());
                i += 2;
            }
            "--start" => {
                let v = next_val();
                ctx.start_ts = v.clone();
                ctx.start_ds = v.chars().take(10).collect();
                i += 2;
            }
            "--end" => {
                let v = next_val();
                ctx.end_ts = v.clone();
                ctx.end_ds = v.chars().take(10).collect();
                i += 2;
            }
            "--cutoff" => {
                cutoff_override = Some(next_val());
                i += 2;
            }
            "--select" => {
                model_selectors.push(next_val());
                i += 2;
            }
            "--restate" => {
                restate = true;
                i += 1;
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }

    let mut plan_opts = PlanOptions {
        model_selectors,
        ..PlanOptions::default()
    };
    if let Some(ref spec) = state_path {
        let store = open_state_store(spec).unwrap_or_else(|e| {
            eprintln!("state error: {e}");
            process::exit(1);
        });
        if let Err(e) = populate_state_plan_options(
            &project,
            &env_name,
            &ctx,
            None,
            store.as_ref(),
            restate,
            &mut plan_opts,
        ) {
            eprintln!("plan state error: {e}");
            process::exit(1);
        }
    }
    let cutoff = cutoff_override.unwrap_or_else(|| {
        plan_opts
            .view_cutoffs
            .values()
            .next()
            .cloned()
            .unwrap_or_else(|| "2026-10-31 00:00:00".to_string())
    });
    if let Some(ref dir) = live_ddl_dir {
        apply_live_ddl_dir_alters(
            &project,
            &env_name,
            &ctx,
            None,
            Path::new(dir),
            &mut plan_opts,
        );
    }

    let plan = match build_dry_run_plan_with_options(&project, &env_name, &ctx, None, &plan_opts) {
        Ok(p) => p,
        Err(errs) => {
            for e in errs {
                eprintln!("plan error: {e}");
            }
            process::exit(1);
        }
    };

    let rendered = render_plan_sql(&project, &plan, &cutoff);
    for step in rendered {
        println!("-- step: {} | model: {}", step.step_id, step.model);
        println!("{}\n", step.sql);
    }
}

fn hop_to_json(hop: &LineageHop) -> JsonValue {
    let mut map = BTreeMap::new();
    map.insert(
        "from_table".to_string(),
        JsonValue::String(hop.from_table.display_fqn()),
    );
    map.insert(
        "from_column".to_string(),
        JsonValue::String(hop.from_column.clone()),
    );
    map.insert(
        "to_table".to_string(),
        JsonValue::String(hop.to_table.display_fqn()),
    );
    map.insert(
        "to_column".to_string(),
        JsonValue::String(hop.to_column.clone()),
    );
    map.insert(
        "transform".to_string(),
        JsonValue::String(hop.transform.as_str().to_string()),
    );
    map.insert(
        "data_type".to_string(),
        match &hop.data_type {
            Some(dt) => JsonValue::String(dt.display_sql()),
            None => JsonValue::Null,
        },
    );
    JsonValue::Object(map)
}

fn cmd_lineage(root: &Path, target: &str, flags: &[String]) {
    let Some((raw_model, col_name)) = target.rsplit_once('.') else {
        eprintln!("error: expected `<model>.<column>`, got `{target}`");
        process::exit(2);
    };

    let mut want_upstream = false;
    let mut want_downstream = false;
    let mut json_output = false;
    for flag in flags {
        match flag.as_str() {
            "--upstream" => want_upstream = true,
            "--downstream" => want_downstream = true,
            "--both" => {
                want_upstream = true;
                want_downstream = true;
            }
            "--json" => json_output = true,
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }
    if !want_upstream && !want_downstream {
        want_upstream = true;
    }

    let project = match load_project(root) {
        Ok(p) => p,
        Err(errs) => {
            for e in errs {
                eprintln!("{e}");
            }
            process::exit(1);
        }
    };

    let dag = match build_dag(&project) {
        Ok(d) => d,
        Err(errs) => {
            for e in errs {
                eprintln!("dag error: {e}");
            }
            process::exit(1);
        }
    };

    let mut expanded_queries = BTreeMap::new();
    for m in &project.models {
        if let Some(q) = &m.def.query {
            let ctx = MacroContext::default_for_env(
                &project.config.default_env,
                &m.canonical_name.display_fqn(),
            );
            match expand_query(q, &project.macros, &ctx) {
                Ok((eq, _)) => {
                    expanded_queries.insert(m.canonical_name.clone(), eq);
                }
                Err(errs) => {
                    for e in errs {
                        eprintln!("macro error: {e}");
                    }
                    process::exit(1);
                }
            }
        }
    }

    let lineage = build_project_lineage(&project, &dag, &expanded_queries);
    let needle = raw_model.to_ascii_lowercase();
    let matches_suffix = |k: &CanonicalTableRef| {
        let fqn = k.display_fqn();
        fqn == needle || fqn.ends_with(&format!(".{needle}"))
    };

    let mut matches: Vec<CanonicalTableRef> = lineage
        .models
        .keys()
        .filter(|k| matches_suffix(k))
        .cloned()
        .collect();
    if matches.is_empty() {
        let mut ext_candidates: BTreeSet<CanonicalTableRef> =
            project.catalog.tables.keys().cloned().collect();
        for m in lineage.models.values() {
            for c in &m.columns {
                for o in &c.origins {
                    ext_candidates.insert(o.table.clone());
                }
            }
        }
        matches = ext_candidates
            .into_iter()
            .filter(|k| matches_suffix(k))
            .collect();
    }

    let model_ref = match matches.as_slice() {
        [single] => single.clone(),
        [] => {
            eprintln!("error: model or table `{raw_model}` not found in project");
            process::exit(1);
        }
        many => {
            let names: Vec<_> = many.iter().map(CanonicalTableRef::display_fqn).collect();
            eprintln!(
                "error: model or table `{raw_model}` is ambiguous: {}",
                names.join(", ")
            );
            process::exit(1);
        }
    };

    let (resolved_col, ty_str, transform_str) =
        if let Some(model_lin) = lineage.models.get(&model_ref) {
            let Some(bound_col) = model_lin
                .columns
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case(col_name))
            else {
                eprintln!(
                    "error: column `{col_name}` not found on `{}`",
                    model_ref.display_fqn()
                );
                process::exit(1);
            };
            let ty = bound_col
                .data_type
                .as_ref()
                .map_or_else(|| "UNKNOWN".to_string(), |d| d.display_sql());
            (
                bound_col.name.clone(),
                ty,
                bound_col.transform.as_str().to_string(),
            )
        } else if let Some(tmeta) = lineage.catalog.get_table(&model_ref) {
            let Some(col_meta) = tmeta
                .columns
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case(col_name))
            else {
                eprintln!(
                    "error: column `{col_name}` not found on catalog table `{}`",
                    model_ref.display_fqn()
                );
                process::exit(1);
            };
            (
                col_meta.name.clone(),
                col_meta.data_type.display_sql(),
                "external".to_string(),
            )
        } else {
            (
                col_name.to_string(),
                "UNKNOWN".to_string(),
                "external".to_string(),
            )
        };

    let upstream_hops = if want_upstream {
        trace_column_lineage(&lineage, &model_ref, col_name)
    } else {
        Vec::new()
    };
    let downstream_hops = if want_downstream {
        trace_downstream_column_lineage(&lineage, &model_ref, col_name)
    } else {
        Vec::new()
    };

    if json_output {
        let mut root_obj = BTreeMap::new();
        root_obj.insert(
            "table".to_string(),
            JsonValue::String(model_ref.display_fqn()),
        );
        root_obj.insert("column".to_string(), JsonValue::String(resolved_col));
        root_obj.insert("data_type".to_string(), JsonValue::String(ty_str));
        root_obj.insert(
            "upstream".to_string(),
            JsonValue::Array(upstream_hops.iter().map(hop_to_json).collect()),
        );
        root_obj.insert(
            "downstream".to_string(),
            JsonValue::Array(downstream_hops.iter().map(hop_to_json).collect()),
        );
        println!("{}", JsonValue::Object(root_obj).to_json_string());
        return;
    }

    println!(
        "Lineage for {}.{} ({ty_str}, {transform_str}):",
        model_ref.display_fqn(),
        resolved_col,
    );
    if want_upstream {
        if upstream_hops.is_empty() {
            println!("  (no upstream column origins)");
        } else {
            for hop in &upstream_hops {
                println!(
                    "  {}.{}  --[{}]-->  {}.{}",
                    hop.from_table.display_fqn(),
                    hop.from_column,
                    hop.transform.as_str(),
                    hop.to_table.display_fqn(),
                    hop.to_column
                );
            }
        }
    }
    if want_downstream {
        println!("Downstream impact:");
        if downstream_hops.is_empty() {
            println!("  (no downstream column consumers)");
        } else {
            for hop in &downstream_hops {
                println!(
                    "  {}.{}  --[{}]-->  {}.{}",
                    hop.from_table.display_fqn(),
                    hop.from_column,
                    hop.transform.as_str(),
                    hop.to_table.display_fqn(),
                    hop.to_column
                );
            }
        }
    }
}

fn cmd_init(root: &Path) {
    let toml_path = root.join("karst.toml");
    if toml_path.exists() {
        eprintln!(
            "error: `{}` already exists; refusing to overwrite existing project",
            toml_path.display()
        );
        process::exit(1);
    }

    for sub in ["models", "macros", "audits", "seeds"] {
        if let Err(e) = fs::create_dir_all(root.join(sub)) {
            eprintln!("error creating directory `{sub}`: {e}");
            process::exit(1);
        }
    }

    let proj_name = root
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("karst_starter");

    let karst_toml = format!(
        "[project]\nname = \"{proj_name}\"\ndefault_env = \"dev\"\n\n\
         [defaults]\nmetalake = \"prod_ml\"\ncatalog = \"lakehouse\"\n\n\
         [paths]\nmodels = \"models\"\nmacros = \"macros\"\naudits = \"audits\"\n\n\
         [environments.dev]\nvirtual_strategy = \"doris_view\"\n\n\
         [environments.prod]\nvirtual_strategy = \"doris_view\"\n"
    );
    let catalog_toml = r#"[[table]]
name = "prod_ml.lakehouse.bronze.orders_raw"
storage = "iceberg"
upstream_version = "snap_init_001"
tags = "tier:bronze"
columns = "order_id:BIGINT:not_null, customer_id:BIGINT:not_null, country_code:STRING:not_null, net_revenue:DECIMAL(18,2), item_count:INT"
"#;
    let macro_sql = "MACRO safe_div(num, den) AS\n  CASE WHEN @den = 0 OR @den IS NULL THEN NULL ELSE @num / @den END;\n";
    let seed_csv = "code,country_name\nUS,United States\nCA,Canada\nGB,United Kingdom\n";
    let seed_sql = r#"MODEL (
  name lakehouse.raw.country_codes,
  kind SEED,
  path 'seeds/country_codes.csv',
  storage DORIS (
    key DUPLICATE (code),
    distributed_by HASH(code) BUCKETS 4
  )
);
"#;
    let model_sql = r#"MODEL (
  name lakehouse.gold.orders,
  kind FULL,
  storage DORIS (
    key DUPLICATE (order_id),
    distributed_by HASH(order_id) BUCKETS 8
  )
);

SELECT
  o.order_id,
  o.customer_id,
  c.country_name,
  @safe_div(o.net_revenue, o.item_count) AS avg_item_price
FROM lakehouse.bronze.orders_raw AS o
JOIN lakehouse.raw.country_codes AS c
  ON o.country_code = c.code;
"#;

    let files = [
        (toml_path, karst_toml),
        (root.join("catalog.toml"), catalog_toml.to_string()),
        (root.join("macros/common.sql"), macro_sql.to_string()),
        (root.join("seeds/country_codes.csv"), seed_csv.to_string()),
        (root.join("models/country_codes.sql"), seed_sql.to_string()),
        (root.join("models/orders.sql"), model_sql.to_string()),
    ];
    for (path, content) in files {
        if let Err(e) = fs::write(&path, content) {
            eprintln!("error writing `{}`: {e}", path.display());
            process::exit(1);
        }
    }

    println!(
        "Initialized karst project `{proj_name}` at {}",
        root.display()
    );
}

fn cmd_dag(root: &Path, flags: &[String]) {
    let mut dot_output = false;
    let mut json_output = false;
    let mut selectors: Vec<String> = Vec::new();
    let mut i = 0;
    while i < flags.len() {
        match flags[i].as_str() {
            "--dot" => {
                dot_output = true;
                i += 1;
            }
            "--json" => {
                json_output = true;
                i += 1;
            }
            "--select" => {
                if let Some(v) = flags.get(i + 1) {
                    selectors.push(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--select` requires a selector value");
                    process::exit(2);
                }
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }

    let project = match load_project(root) {
        Ok(p) => p,
        Err(errs) => {
            for e in errs {
                eprintln!("{e}");
            }
            process::exit(1);
        }
    };

    let mut dag = match build_dag(&project) {
        Ok(d) => d,
        Err(errs) => {
            for e in errs {
                eprintln!("dag error: {e}");
            }
            process::exit(1);
        }
    };

    if !selectors.is_empty() {
        match dag.select_models(&selectors) {
            Ok(selected) => {
                dag = dag.filter_subset(&selected);
            }
            Err(errs) => {
                for e in errs {
                    eprintln!("select error: {e}");
                }
                process::exit(1);
            }
        }
    }

    let val_errors = validate_project(&project);
    for e in &val_errors {
        eprintln!("validation error: {e}");
    }

    if dot_output {
        print!("{}", dag.to_dot(&project));
    } else if json_output {
        println!("{}", dag.to_json());
    } else {
        println!(
            "Project `{}` ({} model(s), {} macro(s)):",
            project.config.project_name,
            project.models.len(),
            project.macros.len()
        );
        for (idx, name) in dag.topo_order.iter().enumerate() {
            let node = &dag.nodes[name];
            println!("  {}. {}", idx + 1, name.display_fqn());
            for up in &node.upstream_models {
                println!("      <- model: {}", up.display_fqn());
            }
            for ext in &node.external_sources {
                println!("      <- external: {}", ext.display_fqn());
            }
        }
    }

    if !val_errors.is_empty() {
        process::exit(1);
    }
}

fn cmd_docs(root: &Path, flags: &[String]) {
    let mut format = "md".to_string();
    let mut out_path: Option<String> = None;
    let mut selectors: Vec<String> = Vec::new();

    let mut i = 0;
    while i < flags.len() {
        match flags[i].as_str() {
            "--format" => {
                if let Some(v) = flags.get(i + 1) {
                    let lower = v.to_ascii_lowercase();
                    if lower != "md" && lower != "json" {
                        eprintln!("error: unknown docs format `{v}` (expected md|json)");
                        process::exit(2);
                    }
                    format = lower;
                    i += 2;
                } else {
                    eprintln!("error: `--format` requires a value");
                    process::exit(2);
                }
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
            "--select" => {
                if let Some(v) = flags.get(i + 1) {
                    selectors.push(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--select` requires a selector value");
                    process::exit(2);
                }
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }

    let project = match load_project(root) {
        Ok(p) => p,
        Err(errs) => {
            for e in errs {
                eprintln!("{e}");
            }
            process::exit(1);
        }
    };
    let mut dag = match build_dag(&project) {
        Ok(d) => d,
        Err(errs) => {
            for e in errs {
                eprintln!("dag error: {e}");
            }
            process::exit(1);
        }
    };
    if !selectors.is_empty() {
        match dag.select_models(&selectors) {
            Ok(selected) => dag = dag.filter_subset(&selected),
            Err(errs) => {
                for e in errs {
                    eprintln!("select error: {e}");
                }
                process::exit(1);
            }
        }
    }

    let mut expanded_queries = BTreeMap::new();
    for m in &project.models {
        if let Some(q) = &m.def.query {
            let ctx = MacroContext::default_for_env(
                &project.config.default_env,
                &m.canonical_name.display_fqn(),
            );
            if let Ok((eq, _)) = expand_query(q, &project.macros, &ctx) {
                expanded_queries.insert(m.canonical_name.clone(), eq);
            }
        }
    }
    let lineage = build_project_lineage(&project, &dag, &expanded_queries);

    let model_by_ref: BTreeMap<&CanonicalTableRef, _> = project
        .models
        .iter()
        .map(|m| (&m.canonical_name, m))
        .collect();
    let mut downstream_by_ref: BTreeMap<CanonicalTableRef, Vec<CanonicalTableRef>> =
        BTreeMap::new();
    for (node_ref, node) in &dag.nodes {
        for up in &node.upstream_models {
            downstream_by_ref
                .entry(up.clone())
                .or_default()
                .push(node_ref.clone());
        }
    }

    struct DocColumn {
        name: String,
        data_type: String,
        nullable: bool,
        transform: String,
    }
    struct DocModel {
        name: String,
        kind: &'static str,
        storage: &'static str,
        grain: Vec<String>,
        upstream_models: Vec<String>,
        external_sources: Vec<String>,
        downstream_models: Vec<String>,
        columns: Vec<DocColumn>,
    }

    let mut doc_models = Vec::with_capacity(dag.topo_order.len());
    for name in &dag.topo_order {
        let Some(lm) = model_by_ref.get(name) else {
            continue;
        };
        let node = &dag.nodes[name];
        let kind = match &lm.def.header.kind {
            ModelKind::View => "VIEW",
            ModelKind::Full => "FULL",
            ModelKind::IncrementalByTimeRange { .. } => "INCREMENTAL_BY_TIME_RANGE",
            ModelKind::IncrementalByUniqueKey { .. } => "INCREMENTAL_BY_UNIQUE_KEY",
            ModelKind::MaterializedView { .. } => "MATERIALIZED_VIEW",
            ModelKind::ScdType2 { .. } => "SCD_TYPE_2",
            ModelKind::Seed => "SEED",
            ModelKind::External => "EXTERNAL",
        };
        let storage = match &lm.def.header.storage {
            Some(StorageSpec::Doris(_)) => "doris",
            Some(StorageSpec::Iceberg(_)) => "iceberg",
            Some(StorageSpec::HybridTiered(_)) => "hybrid_tiered",
            None => "view",
        };
        let grain: Vec<String> = lm
            .def
            .header
            .grain
            .iter()
            .map(|g| g.value.clone())
            .collect();
        let upstream_models: Vec<String> = node
            .upstream_models
            .iter()
            .map(CanonicalTableRef::display_fqn)
            .collect();
        let external_sources: Vec<String> = node
            .external_sources
            .iter()
            .map(CanonicalTableRef::display_fqn)
            .collect();
        let mut downstream_models: Vec<String> = downstream_by_ref
            .get(name)
            .into_iter()
            .flatten()
            .map(CanonicalTableRef::display_fqn)
            .collect();
        downstream_models.sort();

        let columns: Vec<DocColumn> = lineage
            .models
            .get(name)
            .map(|ml| {
                ml.columns
                    .iter()
                    .map(|c| DocColumn {
                        name: c.name.clone(),
                        data_type: c
                            .data_type
                            .as_ref()
                            .map_or_else(|| "UNKNOWN".to_string(), |d| d.display_sql()),
                        nullable: c.nullable,
                        transform: c.transform.as_str().to_string(),
                    })
                    .collect()
            })
            .unwrap_or_default();

        doc_models.push(DocModel {
            name: name.display_fqn(),
            kind,
            storage,
            grain,
            upstream_models,
            external_sources,
            downstream_models,
            columns,
        });
    }

    let doc_macros: Vec<(String, Vec<String>)> = project
        .macros
        .iter()
        .map(|(_, def)| {
            (
                format!("@{}", def.name.value),
                def.params.iter().map(|p| p.value.clone()).collect(),
            )
        })
        .collect();
    let doc_audits: Vec<(String, Vec<String>)> = project
        .audits
        .iter()
        .map(|a| {
            (
                a.name.value.clone(),
                a.args.iter().map(|p| p.value.clone()).collect(),
            )
        })
        .collect();

    let rendered = if format == "json" {
        let models_json: Vec<JsonValue> = doc_models
            .into_iter()
            .map(|m| {
                let mut obj = BTreeMap::new();
                obj.insert("name".to_string(), JsonValue::String(m.name));
                obj.insert("kind".to_string(), JsonValue::String(m.kind.to_string()));
                obj.insert(
                    "storage".to_string(),
                    JsonValue::String(m.storage.to_string()),
                );
                obj.insert(
                    "grain".to_string(),
                    JsonValue::Array(m.grain.into_iter().map(JsonValue::String).collect()),
                );
                obj.insert(
                    "upstream_models".to_string(),
                    JsonValue::Array(
                        m.upstream_models
                            .into_iter()
                            .map(JsonValue::String)
                            .collect(),
                    ),
                );
                obj.insert(
                    "external_sources".to_string(),
                    JsonValue::Array(
                        m.external_sources
                            .into_iter()
                            .map(JsonValue::String)
                            .collect(),
                    ),
                );
                obj.insert(
                    "downstream_models".to_string(),
                    JsonValue::Array(
                        m.downstream_models
                            .into_iter()
                            .map(JsonValue::String)
                            .collect(),
                    ),
                );
                obj.insert(
                    "columns".to_string(),
                    JsonValue::Array(
                        m.columns
                            .into_iter()
                            .map(|c| {
                                let mut cobj = BTreeMap::new();
                                cobj.insert("name".to_string(), JsonValue::String(c.name));
                                cobj.insert(
                                    "data_type".to_string(),
                                    JsonValue::String(c.data_type),
                                );
                                cobj.insert("nullable".to_string(), JsonValue::Bool(c.nullable));
                                cobj.insert(
                                    "transform".to_string(),
                                    JsonValue::String(c.transform),
                                );
                                JsonValue::Object(cobj)
                            })
                            .collect(),
                    ),
                );
                JsonValue::Object(obj)
            })
            .collect();
        let macros_json: Vec<JsonValue> = doc_macros
            .into_iter()
            .map(|(n, params)| {
                let mut obj = BTreeMap::new();
                obj.insert("name".to_string(), JsonValue::String(n));
                obj.insert(
                    "params".to_string(),
                    JsonValue::Array(params.into_iter().map(JsonValue::String).collect()),
                );
                JsonValue::Object(obj)
            })
            .collect();
        let audits_json: Vec<JsonValue> = doc_audits
            .into_iter()
            .map(|(n, args)| {
                let mut obj = BTreeMap::new();
                obj.insert("name".to_string(), JsonValue::String(n));
                obj.insert(
                    "args".to_string(),
                    JsonValue::Array(args.into_iter().map(JsonValue::String).collect()),
                );
                JsonValue::Object(obj)
            })
            .collect();
        let mut root_obj = BTreeMap::new();
        root_obj.insert(
            "project".to_string(),
            JsonValue::String(project.config.project_name.clone()),
        );
        root_obj.insert(
            "default_env".to_string(),
            JsonValue::String(project.config.default_env.clone()),
        );
        root_obj.insert("models".to_string(), JsonValue::Array(models_json));
        root_obj.insert("macros".to_string(), JsonValue::Array(macros_json));
        root_obj.insert("audits".to_string(), JsonValue::Array(audits_json));
        JsonValue::Object(root_obj).to_json_string()
    } else {
        let mut md = String::new();
        let _ = writeln!(
            md,
            "# {} — Karst Data Catalog\n",
            project.config.project_name
        );
        let _ = writeln!(md, "## Lineage Graph\n\n```mermaid\nflowchart LR");
        let mut node_ids: BTreeMap<String, String> = BTreeMap::new();
        let mut next_id = 0usize;
        let mut ensure_id = |label: &str| -> String {
            if let Some(id) = node_ids.get(label) {
                return id.clone();
            }
            let id = format!("n_{next_id}");
            next_id += 1;
            node_ids.insert(label.to_string(), id.clone());
            id
        };
        for m in &doc_models {
            let to_id = ensure_id(&m.name);
            let _ = writeln!(md, "  {to_id}[\"{}\"]", m.name);
            for ext in &m.external_sources {
                let from_id = ensure_id(ext);
                let _ = writeln!(md, "  {from_id}[\"{ext}\"] --> {to_id}");
            }
            for up in &m.upstream_models {
                let from_id = ensure_id(up);
                let _ = writeln!(md, "  {from_id}[\"{up}\"] --> {to_id}");
            }
        }
        let _ = writeln!(md, "```\n\n## Models\n");
        for m in &doc_models {
            let _ = writeln!(md, "### `{}`\n", m.name);
            let _ = writeln!(md, "- **Kind**: `{}`", m.kind);
            let _ = writeln!(md, "- **Storage**: `{}`", m.storage);
            if !m.grain.is_empty() {
                let _ = writeln!(md, "- **Grain**: `{}`", m.grain.join(", "));
            }
            if !m.external_sources.is_empty() {
                let _ = writeln!(
                    md,
                    "- **External Sources**: `{}`",
                    m.external_sources.join("`, `")
                );
            }
            if !m.upstream_models.is_empty() {
                let _ = writeln!(
                    md,
                    "- **Upstream Models**: `{}`",
                    m.upstream_models.join("`, `")
                );
            }
            if !m.downstream_models.is_empty() {
                let _ = writeln!(
                    md,
                    "- **Downstream Models**: `{}`",
                    m.downstream_models.join("`, `")
                );
            }
            if !m.columns.is_empty() {
                let _ = writeln!(md, "\n| Column | Type | Nullable | Transform |");
                let _ = writeln!(md, "| --- | --- | --- | --- |");
                for c in &m.columns {
                    let _ = writeln!(
                        md,
                        "| `{}` | `{}` | {} | `{}` |",
                        c.name, c.data_type, c.nullable, c.transform
                    );
                }
            }
            md.push('\n');
        }
        if !doc_macros.is_empty() {
            let _ = writeln!(md, "## Macros\n");
            for (n, params) in &doc_macros {
                let _ = writeln!(md, "- `{n}({})`", params.join(", "));
            }
            md.push('\n');
        }
        if !doc_audits.is_empty() {
            let _ = writeln!(md, "## Audits\n");
            for (n, args) in &doc_audits {
                let _ = writeln!(md, "- `{n}({})`", args.join(", "));
            }
        }
        md
    };

    if let Some(out) = out_path {
        fs::write(&out, &rendered).unwrap_or_else(|e| {
            eprintln!("error writing docs `{out}`: {e}");
            process::exit(1);
        });
        println!("Wrote {format} catalog docs to {out}");
    } else {
        println!("{rendered}");
    }
}

fn emit_validate_report(
    project_name: &str,
    env_name: &str,
    models_checked: usize,
    errors: &[String],
    warnings: &[String],
    json_output: bool,
) {
    let ok = errors.is_empty();
    if json_output {
        let mut obj = BTreeMap::new();
        obj.insert("ok".to_string(), JsonValue::Bool(ok));
        obj.insert(
            "project".to_string(),
            JsonValue::String(project_name.to_string()),
        );
        obj.insert("env".to_string(), JsonValue::String(env_name.to_string()));
        obj.insert(
            "models_checked".to_string(),
            JsonValue::Int(i64::try_from(models_checked).unwrap_or(i64::MAX)),
        );
        obj.insert(
            "errors".to_string(),
            JsonValue::Array(errors.iter().cloned().map(JsonValue::String).collect()),
        );
        obj.insert(
            "warnings".to_string(),
            JsonValue::Array(warnings.iter().cloned().map(JsonValue::String).collect()),
        );
        println!("{}", JsonValue::Object(obj).to_json_string());
    } else if ok {
        println!(
            "Validation OK: project `{project_name}` (env={env_name}, models={models_checked}, warnings={})",
            warnings.len()
        );
        for w in warnings {
            println!("  warning: {w}");
        }
    } else {
        println!(
            "Validation FAILED: project `{project_name}` (env={env_name}, errors={}, warnings={})",
            errors.len(),
            warnings.len()
        );
        for e in errors {
            eprintln!("  error: {e}");
        }
        for w in warnings {
            eprintln!("  warning: {w}");
        }
    }
}

fn cmd_validate(root: &Path, flags: &[String]) {
    let mut env_override: Option<String> = None;
    let mut plugin_paths: Vec<String> = Vec::new();
    let mut json_output = false;

    let mut i = 0;
    while i < flags.len() {
        match flags[i].as_str() {
            "--env" => {
                if let Some(v) = flags.get(i + 1) {
                    env_override = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--env` requires a value");
                    process::exit(2);
                }
            }
            "--plugin" => {
                if let Some(v) = flags.get(i + 1) {
                    plugin_paths.push(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--plugin` requires a file path");
                    process::exit(2);
                }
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

    let mut project = match load_project(root) {
        Ok(p) => p,
        Err(errs) => {
            let proj_label = root
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("project");
            let env_label = env_override.as_deref().unwrap_or("dev");
            emit_validate_report(proj_label, env_label, 0, &errs, &[], json_output);
            process::exit(1);
        }
    };

    let env_name = env_override.unwrap_or_else(|| project.config.default_env.clone());
    let plugin_set = load_plugin_set(&plugin_paths, &mut project, &env_name);
    let plugin_eval = plugin_set
        .as_ref()
        .map(|s| s as &dyn ExternalMacroEvaluator);

    let mut errors: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();
    let models_checked = project.models.len();

    match build_dag(&project) {
        Ok(dag) => {
            let mut expanded_queries = BTreeMap::new();
            for m in &project.models {
                if let Some(q) = &m.def.query {
                    let ctx =
                        MacroContext::default_for_env(&env_name, &m.canonical_name.display_fqn());
                    match expand_query_with_plugins(q, &project.macros, &ctx, plugin_eval) {
                        Ok((eq, _, _)) => {
                            expanded_queries.insert(m.canonical_name.clone(), eq);
                        }
                        Err(errs) => errors.extend(errs),
                    }
                }
            }
            let lineage = build_project_lineage(&project, &dag, &expanded_queries);
            for (model_ref, mod_lin) in &lineage.models {
                for w in &mod_lin.warnings {
                    warnings.push(format!("{}: {w}", model_ref.display_fqn()));
                }
            }
            errors.extend(validate_bound_output_types(&project, &lineage));
        }
        Err(errs) => errors.extend(errs),
    }

    errors.extend(validate_project(&project));

    if let Some(set) = plugin_set {
        let ctx = MacroContext::default_for_env(&env_name, "");
        match build_dry_run_plan_with_options(
            &project,
            &env_name,
            &ctx,
            Some(&set),
            &PlanOptions::default(),
        ) {
            Ok(plan) => match set.lint_all(&plan) {
                Ok(diags) => {
                    for d in diags {
                        let sev = d.severity.to_ascii_uppercase();
                        let model = d
                            .model
                            .as_deref()
                            .filter(|s| !s.is_empty())
                            .unwrap_or("<plan>");
                        let msg = format!("[plugin:{sev}] {model}: {}", d.message);
                        if sev == "ERROR" {
                            errors.push(msg);
                        } else {
                            warnings.push(msg);
                        }
                    }
                }
                Err(e) => errors.push(format!("plugin lint error: {e}")),
            },
            Err(errs) => errors.extend(errs),
        }
    }

    emit_validate_report(
        &project.config.project_name,
        &env_name,
        models_checked,
        &errors,
        &warnings,
        json_output,
    );
    if !errors.is_empty() {
        process::exit(1);
    }
}

fn collect_sql_files_recursive(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for p in paths {
        if p.is_dir() {
            collect_sql_files_recursive(&p, out);
        } else if p.extension().is_some_and(|e| e == "sql") {
            out.push(p);
        }
    }
}

fn cmd_migrate(input_dir: &Path, flags: &[String]) {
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

fn cmd_plan(root: &Path, flags: &[String]) {
    let mut project = match load_project(root) {
        Ok(p) => p,
        Err(errs) => {
            for e in errs {
                eprintln!("{e}");
            }
            process::exit(1);
        }
    };

    let mut env_name = project.config.default_env.clone();
    let mut state_path: Option<String> = None;
    let mut live_ddl_dir: Option<String> = None;
    let mut json_output = false;
    let mut plugin_paths: Vec<String> = Vec::new();
    let mut cutoff_override: Option<String> = None;
    let mut evict_hot_before: Option<String> = None;
    let mut restate = false;
    let mut model_selectors: Vec<String> = Vec::new();
    let mut ctx = MacroContext::default_for_env(&env_name, "");

    let mut i = 0;
    while i < flags.len() {
        match flags[i].as_str() {
            "--env" => {
                if let Some(v) = flags.get(i + 1) {
                    env_name = v.clone();
                    ctx.env = env_name.clone();
                    i += 2;
                } else {
                    eprintln!("error: `--env` requires a value");
                    process::exit(2);
                }
            }
            "--state" => {
                if let Some(v) = flags.get(i + 1) {
                    state_path = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--state` requires a value");
                    process::exit(2);
                }
            }
            "--start" => {
                if let Some(v) = flags.get(i + 1) {
                    ctx.start_ts = v.clone();
                    ctx.start_ds = v.chars().take(10).collect();
                    i += 2;
                } else {
                    eprintln!("error: `--start` requires a value");
                    process::exit(2);
                }
            }
            "--end" => {
                if let Some(v) = flags.get(i + 1) {
                    ctx.end_ts = v.clone();
                    ctx.end_ds = v.chars().take(10).collect();
                    i += 2;
                } else {
                    eprintln!("error: `--end` requires a value");
                    process::exit(2);
                }
            }
            "--plugin" => {
                if let Some(v) = flags.get(i + 1) {
                    plugin_paths.push(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--plugin` requires a file path");
                    process::exit(2);
                }
            }
            "--cutoff" => {
                if let Some(v) = flags.get(i + 1) {
                    cutoff_override = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--cutoff` requires a timestamp");
                    process::exit(2);
                }
            }
            "--evict-hot-before" => {
                if let Some(v) = flags.get(i + 1) {
                    evict_hot_before = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--evict-hot-before` requires a timestamp");
                    process::exit(2);
                }
            }
            "--json" => {
                json_output = true;
                i += 1;
            }
            "--restate" => {
                restate = true;
                i += 1;
            }
            "--select" => {
                if let Some(v) = flags.get(i + 1) {
                    model_selectors.push(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--select` requires a selector value");
                    process::exit(2);
                }
            }
            "--live-ddl-dir" => {
                if let Some(v) = flags.get(i + 1) {
                    live_ddl_dir = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--live-ddl-dir` requires a directory path");
                    process::exit(2);
                }
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }

    let plugin_set = load_plugin_set(&plugin_paths, &mut project, &env_name);

    let opened_store = state_path.as_deref().map(|spec| {
        open_state_store(spec).unwrap_or_else(|e| {
            eprintln!("state error: {e}");
            process::exit(1);
        })
    });
    let plugin_eval: Option<&dyn ExternalMacroEvaluator> = plugin_set
        .as_ref()
        .map(|s| s as &dyn ExternalMacroEvaluator);

    let mut plan_opts = PlanOptions {
        evict_hot_before,
        model_selectors,
        ..PlanOptions::default()
    };
    if let Some(ref store) = opened_store {
        if let Err(e) = populate_state_plan_options(
            &project,
            &env_name,
            &ctx,
            plugin_eval,
            store.as_ref(),
            restate,
            &mut plan_opts,
        ) {
            eprintln!("plan state error: {e}");
            process::exit(1);
        }
    }
    if let Some(c) = cutoff_override {
        plan_opts.view_cutoffs.insert("*".to_string(), c);
    }
    if let Some(ref dir) = live_ddl_dir {
        apply_live_ddl_dir_alters(
            &project,
            &env_name,
            &ctx,
            plugin_eval,
            Path::new(dir),
            &mut plan_opts,
        );
    }

    match build_dry_run_plan_with_options(&project, &env_name, &ctx, plugin_eval, &plan_opts) {
        Ok(plan) => {
            if json_output {
                println!("{}", plan.to_json());
            } else {
                print!("{}", plan.render_summary());
            }
            if let (Some(ref store), Some(ref db_path)) = (&opened_store, &state_path) {
                let bindings = store
                    .get_environment_bindings(&env_name)
                    .unwrap_or_else(|e| {
                        eprintln!("state error: {e}");
                        process::exit(1);
                    });
                let binding_by_model: BTreeMap<&str, &EnvBindingRecord> = bindings
                    .iter()
                    .map(|b| (b.model_name.as_str(), b))
                    .collect();
                let storage_by_model: BTreeMap<String, StorageTarget> = project
                    .models
                    .iter()
                    .filter_map(|m| {
                        m.def
                            .header
                            .storage
                            .as_ref()
                            .map(|s| (m.canonical_name.display_fqn(), storage_target(s)))
                    })
                    .collect();

                if !json_output {
                    println!("State Diff vs `{env_name}` ({db_path}):");
                    for m in &plan.models {
                        let status = match binding_by_model.get(m.name.as_str()) {
                            None => "new".to_string(),
                            Some(b) => {
                                let prev = store.get_snapshot(&b.snapshot_id).unwrap_or(None);
                                match prev {
                                    None => "new".to_string(),
                                    Some(old_snap) => {
                                        let old_summary = ModelSnapshotSummary {
                                            data_hash: old_snap.data_hash,
                                            physical_hash: old_snap.physical_hash,
                                            meta_hash: old_snap.meta_hash,
                                            storage: None,
                                            columns: deserialize_schema_tsv(&old_snap.schema_json),
                                        };
                                        let new_summary = ModelSnapshotSummary {
                                            data_hash: m.fingerprints.data_hash.clone(),
                                            physical_hash: m.fingerprints.physical_hash.clone(),
                                            meta_hash: m.fingerprints.meta_hash.clone(),
                                            storage: None,
                                            columns: planned_to_column_metas(m),
                                        };
                                        let target = storage_by_model
                                            .get(&m.name)
                                            .copied()
                                            .unwrap_or(StorageTarget::DorisInternal);
                                        classify_model_diff(&old_summary, &new_summary, target)
                                            .category
                                            .as_str()
                                            .to_string()
                                    }
                                }
                            }
                        };
                        println!("  - {} => {status}", m.name);
                    }
                }
            }
            if let Some(set) = plugin_set {
                let diagnostics = set.lint_all(&plan).unwrap_or_else(|e| {
                    eprintln!("plugin lint error: {e}");
                    process::exit(1);
                });
                let mut has_error = false;
                for d in &diagnostics {
                    let sev = d.severity.to_ascii_uppercase();
                    if sev == "ERROR" {
                        has_error = true;
                    }
                    let model = d
                        .model
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .unwrap_or("<plan>");
                    if json_output {
                        eprintln!("[{sev}] {model}: {}", d.message);
                    } else {
                        println!("[{sev}] {model}: {}", d.message);
                    }
                }
                if has_error {
                    process::exit(1);
                }
            }
        }
        Err(errs) => {
            for e in errs {
                eprintln!("plan error: {e}");
            }
            process::exit(1);
        }
    }
}

fn cmd_apply(root: &Path, flags: &[String]) {
    let project = match load_project(root) {
        Ok(p) => p,
        Err(errs) => {
            for e in errs {
                eprintln!("{e}");
            }
            process::exit(1);
        }
    };

    let mut env_name = project.config.default_env.clone();
    let mut state_path: Option<String> = None;
    let mut live_ddl_dir: Option<String> = None;
    let mut online_alter = false;
    let mut dry_run = false;
    let mut cutoff_override: Option<String> = None;
    let mut evict_hot_before: Option<String> = None;
    let mut strategy = EnvStrategyKind::DorisView;
    let mut workflow_id: Option<String> = None;
    let mut gravitino_url: Option<String> = None;
    let mut gravitino_user: Option<String> = None;
    let mut gravitino_token: Option<String> = None;
    let mut ttl_secs: Option<i64> = None;
    let mut restate = false;
    let mut model_selectors: Vec<String> = Vec::new();
    let mut doris = DorisCliOpts::default();
    let mut ctx = MacroContext::default_for_env(&env_name, "");

    let mut i = 0;
    while i < flags.len() {
        let flag = flags[i].as_str();
        let next_val = || {
            flags.get(i + 1).cloned().unwrap_or_else(|| {
                eprintln!("error: `{flag}` requires a value");
                process::exit(2);
            })
        };
        if let Some(consumed) = doris.try_consume(flag, &flags[i..]) {
            i += consumed;
            continue;
        }
        match flag {
            "--env" => {
                env_name = next_val();
                ctx.env = env_name.clone();
                i += 2;
            }
            "--state" => {
                state_path = Some(next_val());
                i += 2;
            }
            "--start" => {
                let v = next_val();
                ctx.start_ts = v.clone();
                ctx.start_ds = v.chars().take(10).collect();
                i += 2;
            }
            "--end" => {
                let v = next_val();
                ctx.end_ts = v.clone();
                ctx.end_ds = v.chars().take(10).collect();
                i += 2;
            }
            "--cutoff" => {
                cutoff_override = Some(next_val());
                i += 2;
            }
            "--evict-hot-before" => {
                evict_hot_before = Some(next_val());
                i += 2;
            }
            "--strategy" => {
                let v = next_val();
                strategy = match v.to_ascii_lowercase().as_str() {
                    "doris_view" => EnvStrategyKind::DorisView,
                    "iceberg_wap" | "iceberg_branch_wap" => EnvStrategyKind::IcebergBranchWap {
                        branch_prefix: "wap".to_string(),
                    },
                    other => {
                        eprintln!("error: unknown strategy `{other}` (expected doris_view or iceberg_wap)");
                        process::exit(2);
                    }
                };
                i += 2;
            }
            "--workflow-id" => {
                workflow_id = Some(next_val());
                i += 2;
            }
            "--gravitino" => {
                gravitino_url = Some(next_val());
                i += 2;
            }
            "--gravitino-user" => {
                gravitino_user = Some(next_val());
                i += 2;
            }
            "--gravitino-token" => {
                gravitino_token = Some(next_val());
                i += 2;
            }
            "--dry-run" => {
                dry_run = true;
                i += 1;
            }
            "--restate" => {
                restate = true;
                i += 1;
            }
            "--select" => {
                model_selectors.push(next_val());
                i += 2;
            }
            "--live-ddl-dir" => {
                live_ddl_dir = Some(next_val());
                i += 2;
            }
            "--online-alter" => {
                online_alter = true;
                i += 1;
            }
            "--ttl" => {
                let raw = next_val();
                let secs = raw
                    .parse::<i64>()
                    .ok()
                    .filter(|v| *v >= 0)
                    .unwrap_or_else(|| {
                        eprintln!(
                            "error: `--ttl` requires a non-negative integer number of seconds"
                        );
                        process::exit(2);
                    });
                ttl_secs = Some(secs);
                i += 2;
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }

    if !dry_run && doris.host.is_none() {
        eprintln!("error: `apply` requires either `--dry-run` or `--doris-host <host>`");
        process::exit(2);
    }

    let Some(db_path) = state_path else {
        eprintln!("error: `apply` requires `--state <db_path>`");
        process::exit(2);
    };

    let store = open_state_store(&db_path).unwrap_or_else(|e| {
        eprintln!("state error: {e}");
        process::exit(1);
    });
    let preserve_unselected = !model_selectors.is_empty();
    let mut plan_opts = PlanOptions {
        evict_hot_before,
        model_selectors,
        ..PlanOptions::default()
    };
    if let Err(e) = populate_state_plan_options(
        &project,
        &env_name,
        &ctx,
        None,
        store.as_ref(),
        restate,
        &mut plan_opts,
    ) {
        eprintln!("plan state error: {e}");
        process::exit(1);
    }
    if let Some(ref c) = cutoff_override {
        plan_opts.view_cutoffs.insert("*".to_string(), c.clone());
    }
    if let Some(ref dir) = live_ddl_dir {
        apply_live_ddl_dir_alters(
            &project,
            &env_name,
            &ctx,
            None,
            Path::new(dir),
            &mut plan_opts,
        );
    }

    let mut exec = open_executor(dry_run, &doris);
    if online_alter && !dry_run {
        let baseline = build_dry_run_plan_with_options(&project, &env_name, &ctx, None, &plan_opts)
            .unwrap_or_else(|errs| {
                for e in errs {
                    eprintln!("plan error: {e}");
                }
                process::exit(1);
            });
        let warnings =
            populate_online_alters_live(&project, &baseline, exec.as_mut(), &mut plan_opts)
                .unwrap_or_else(|e| {
                    eprintln!("drift error: {e}");
                    process::exit(1);
                });
        for w in warnings {
            eprintln!("warning: {w}");
        }
    }

    let plan = match build_dry_run_plan_with_options(&project, &env_name, &ctx, None, &plan_opts) {
        Ok(p) => p,
        Err(errs) => {
            for e in errs {
                eprintln!("plan error: {e}");
            }
            process::exit(1);
        }
    };
    let now_ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);

    let cfg = ExecutionConfig {
        env_name: env_name.clone(),
        view_cutoff_ts: cutoff_override.unwrap_or_else(|| ctx.end_ts.clone()),
        strategy,
        fail_fast_on_audit: true,
        now_ts,
        expires_at: ttl_secs.map(|s| now_ts + s),
        temporal_workflow_id: workflow_id,
        preserve_unselected_bindings: preserve_unselected,
        alter_poll: if dry_run {
            None
        } else {
            Some(AlterPollConfig::default())
        },
    };

    let report = execute_plan_locally(&project, &plan, exec.as_mut(), store.as_ref(), &cfg)
        .unwrap_or_else(|e| {
            eprintln!("apply error: {e}");
            process::exit(1);
        });

    let ok_count = report
        .steps
        .iter()
        .filter(|s| s.status == StepStatus::Succeeded)
        .count();
    let fail_count = report
        .steps
        .iter()
        .filter(|s| s.status == StepStatus::Failed)
        .count();
    println!(
        "Applied plan {} to `{}` ({}): env_epoch={}, steps={}/{} succeeded ({} failed)",
        report.plan_id,
        report.env_name,
        if dry_run { "dry-run" } else { "live" },
        report
            .new_env_epoch
            .map_or_else(|| "unchanged".to_string(), |e| e.to_string()),
        ok_count,
        report.steps.len(),
        fail_count
    );

    if !report.succeeded {
        for s in &report.steps {
            if s.status == StepStatus::Failed {
                eprintln!(
                    "  failed step `{}` ({}): {}",
                    s.step_id,
                    s.model,
                    s.message.as_deref().unwrap_or("unknown error")
                );
            }
        }
        process::exit(1);
    }

    if let (Some(g_url), Some(epoch)) = (gravitino_url, report.new_env_epoch) {
        let auth = match (gravitino_token, gravitino_user) {
            (Some(t), _) => HttpAuth::Bearer(t),
            (None, Some(u)) => HttpAuth::Simple(u),
            (None, None) => HttpAuth::None,
        };
        let client = GravitinoClient::new(g_url, auth);
        let model_by_fqn: BTreeMap<String, &karst_core::LoadedModel> = project
            .models
            .iter()
            .map(|m| (m.canonical_name.display_fqn(), m))
            .collect();
        let mut pushed = 0usize;
        for pm in &plan.models {
            let Some(lm) = model_by_fqn.get(&pm.name).copied() else {
                continue;
            };
            let cn = &lm.canonical_name;
            if let (Some(ml), Some(cat), Some(sch)) = (&cn.metalake, &cn.catalog, &cn.schema) {
                let meta = PromotionMetadata {
                    metalake: ml,
                    catalog: cat,
                    schema: sch,
                    table: &cn.table,
                    plan_id: &report.plan_id,
                    env_name: &report.env_name,
                    env_epoch: epoch,
                    snapshot_id: &pm.fingerprints.snapshot_id,
                    data_hash: &pm.fingerprints.data_hash,
                };
                if let Err(e) = client.push_promotion_metadata(&meta) {
                    eprintln!("gravitino push-back error (`{}`): {e}", pm.name);
                    process::exit(1);
                }
                pushed += 1;
            }
        }
        println!("Pushed Gravitino promotion metadata for {pushed} table(s)");
    }
}

fn cmd_test(root: &Path, flags: &[String]) {
    let project = match load_project(root) {
        Ok(p) => p,
        Err(errs) => {
            for e in errs {
                eprintln!("{e}");
            }
            process::exit(1);
        }
    };
    let specs = match load_project_tests(root) {
        Ok(s) => s,
        Err(errs) => {
            for e in errs {
                eprintln!("test parse error: {e}");
            }
            process::exit(1);
        }
    };

    let mut filter: Option<String> = None;
    let mut render_only = false;
    let mut doris = DorisCliOpts::default();

    let mut i = 0;
    while i < flags.len() {
        let flag = flags[i].as_str();
        if let Some(consumed) = doris.try_consume(flag, &flags[i..]) {
            i += consumed;
            continue;
        }
        match flag {
            "--test" => {
                if let Some(v) = flags.get(i + 1) {
                    filter = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--test` requires a value");
                    process::exit(2);
                }
            }
            "--render-only" => {
                render_only = true;
                i += 1;
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }

    if !render_only && doris.host.is_none() {
        eprintln!("error: `test` requires `--render-only` or `--doris-host <host>`");
        process::exit(2);
    }

    let selected: Vec<_> = specs
        .iter()
        .filter(|s| filter.as_deref().is_none_or(|f| s.name == f))
        .collect();
    if selected.is_empty() {
        println!(
            "No matching tests found under `{}`.",
            root.join("tests").display()
        );
        return;
    }

    if render_only {
        for spec in selected {
            let sql = render_model_test_sql(&project, spec).unwrap_or_else(|e| {
                eprintln!("test render error (`{}`): {e}", spec.name);
                process::exit(1);
            });
            println!("-- TEST: {} ({})\n{sql}\n", spec.name, spec.model);
        }
        return;
    }

    let mut exec = open_executor(false, &doris);
    let mut failures = 0usize;
    for spec in &selected {
        let outcome = run_model_test(exec.as_mut(), &project, spec).unwrap_or_else(|e| {
            eprintln!("test exec error (`{}`): {e}", spec.name);
            process::exit(1);
        });
        if outcome.passed {
            println!("PASS {} ({})", outcome.name, outcome.model);
        } else {
            failures += 1;
            eprintln!(
                "FAIL {} ({}): {}",
                outcome.name,
                outcome.model,
                outcome.diff_message.as_deref().unwrap_or("mismatch")
            );
        }
    }
    println!(
        "{} test(s) run: {} passed, {} failed",
        selected.len(),
        selected.len() - failures,
        failures
    );
    if failures > 0 {
        process::exit(1);
    }
}

fn first_physical_table_fqn(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('[') {
        if let Ok(JsonValue::Array(items)) = parse_json(trimmed) {
            for item in items {
                let tbl = item
                    .get("table_fqn")
                    .or_else(|| item.get("table_ref"))
                    .and_then(JsonValue::as_str);
                if let Some(t) = tbl.map(str::trim).filter(|s| !s.is_empty()) {
                    return Some(t.to_string());
                }
            }
        }
        return None;
    }
    for entry in trimmed.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let mut parts = entry.splitn(3, ':');
        let _tier = parts.next();
        let _kind = parts.next();
        let fqn = parts.next().unwrap_or(entry).trim();
        if !fqn.is_empty() {
            return Some(fqn.to_string());
        }
    }
    None
}

fn cmd_audit(root: &Path, flags: &[String]) {
    let project = match load_project(root) {
        Ok(p) => p,
        Err(errs) => {
            for e in errs {
                eprintln!("{e}");
            }
            process::exit(1);
        }
    };

    let mut model_filter: Option<String> = None;
    let mut env_name = project.config.default_env.clone();
    let mut state_path: Option<String> = None;
    let mut render_only = false;
    let mut dry_run = false;
    let mut json_output = false;
    let mut doris = DorisCliOpts::default();

    let mut i = 0;
    while i < flags.len() {
        let flag = flags[i].as_str();
        if let Some(consumed) = doris.try_consume(flag, &flags[i..]) {
            i += consumed;
            continue;
        }
        match flag {
            "--model" => {
                if let Some(v) = flags.get(i + 1) {
                    model_filter = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--model` requires a value");
                    process::exit(2);
                }
            }
            "--env" => {
                if let Some(v) = flags.get(i + 1) {
                    env_name = v.clone();
                    i += 2;
                } else {
                    eprintln!("error: `--env` requires a value");
                    process::exit(2);
                }
            }
            "--state" => {
                if let Some(v) = flags.get(i + 1) {
                    state_path = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--state` requires a value");
                    process::exit(2);
                }
            }
            "--render-only" => {
                render_only = true;
                i += 1;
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

    if !render_only && !dry_run && doris.host.is_none() {
        eprintln!("error: `audit` requires `--render-only`, `--dry-run`, or `--doris-host <host>`");
        process::exit(2);
    }

    let ctx = MacroContext::default_for_env(&env_name, "");
    let plan = build_dry_run_plan(&project, &env_name, &ctx).unwrap_or_else(|errs| {
        for e in errs {
            eprintln!("plan error: {e}");
        }
        process::exit(1);
    });

    let mut state_target_by_model: BTreeMap<String, String> = BTreeMap::new();
    if let Some(db_path) = state_path {
        let store = open_state_store(&db_path).unwrap_or_else(|e| {
            eprintln!("state error: {e}");
            process::exit(1);
        });
        if let Ok(bindings) = store.get_environment_bindings(&env_name) {
            for b in bindings {
                if let Ok(Some(snap)) = store.get_snapshot(&b.snapshot_id) {
                    if let Some(fqn) = first_physical_table_fqn(&snap.physical_targets_json) {
                        state_target_by_model.insert(b.model_name, fqn);
                    }
                }
            }
        }
    }

    let planned_target_by_model: BTreeMap<&str, &str> = plan
        .models
        .iter()
        .filter_map(|pm| {
            pm.physical_targets
                .first()
                .map(|pt| (pm.name.as_str(), pt.table_fqn.as_str()))
        })
        .collect();

    let needle_lc = model_filter.as_deref().map(str::to_ascii_lowercase);
    let audits: Vec<(&str, &str, &str)> = plan
        .steps
        .iter()
        .filter_map(|step| match step {
            PlanStep::RunAudit {
                step_id,
                model,
                audit_expr,
                ..
            } => {
                if let Some(ref needle) = needle_lc {
                    let m_lc = model.to_ascii_lowercase();
                    if m_lc != *needle && !m_lc.ends_with(&format!(".{needle}")) {
                        return None;
                    }
                }
                Some((step_id.as_str(), model.as_str(), audit_expr.as_str()))
            }
            _ => None,
        })
        .collect();

    if audits.is_empty() {
        if json_output {
            println!("[]");
        } else {
            println!("No matching audits found in plan for `{env_name}`.");
        }
        return;
    }

    if render_only {
        let mut json_rows = Vec::with_capacity(audits.len());
        for (_, model, audit_expr) in &audits {
            let target_table = state_target_by_model
                .get(*model)
                .map(String::as_str)
                .or_else(|| planned_target_by_model.get(model).copied())
                .unwrap_or(*model);
            let sql =
                compile_audit_sql(target_table, audit_expr, &project.audits).unwrap_or_else(|e| {
                    eprintln!("audit compile error (`{model}` / `{audit_expr}`): {e}");
                    process::exit(1);
                });
            if json_output {
                let mut obj = BTreeMap::new();
                obj.insert("model".to_string(), JsonValue::String((*model).to_string()));
                obj.insert(
                    "target_table".to_string(),
                    JsonValue::String(target_table.to_string()),
                );
                obj.insert(
                    "audit".to_string(),
                    JsonValue::String((*audit_expr).to_string()),
                );
                obj.insert("sql".to_string(), JsonValue::String(sql));
                obj.insert(
                    "status".to_string(),
                    JsonValue::String("rendered".to_string()),
                );
                json_rows.push(JsonValue::Object(obj));
            } else {
                println!("-- AUDIT: {model} :: {audit_expr} (target: {target_table})\n{sql}\n");
            }
        }
        if json_output {
            println!("{}", JsonValue::Array(json_rows).to_json_string());
        }
        return;
    }

    let mut exec = open_executor(dry_run, &doris);
    let mut failures = 0usize;
    let mut json_rows = Vec::with_capacity(audits.len());
    for (step_id, model, audit_expr) in &audits {
        let target_table = state_target_by_model
            .get(*model)
            .map(String::as_str)
            .or_else(|| planned_target_by_model.get(model).copied())
            .unwrap_or(*model);
        let comment = query_attribution_comment(&plan.plan_id, model, step_id, None);
        let outcome = run_audit(
            exec.as_mut(),
            target_table,
            audit_expr,
            &project.audits,
            &comment,
        )
        .unwrap_or_else(|e| {
            eprintln!("audit execution error (`{model}` / `{audit_expr}`): {e}");
            process::exit(1);
        });
        if !outcome.passed {
            failures += 1;
        }
        if json_output {
            let mut obj = BTreeMap::new();
            obj.insert("model".to_string(), JsonValue::String((*model).to_string()));
            obj.insert(
                "target_table".to_string(),
                JsonValue::String(target_table.to_string()),
            );
            obj.insert(
                "audit".to_string(),
                JsonValue::String((*audit_expr).to_string()),
            );
            obj.insert("sql".to_string(), JsonValue::String(outcome.sql));
            obj.insert("passed".to_string(), JsonValue::Bool(outcome.passed));
            obj.insert(
                "failing_rows".to_string(),
                JsonValue::Int(i64::try_from(outcome.failing_rows).unwrap_or(i64::MAX)),
            );
            json_rows.push(JsonValue::Object(obj));
        } else if outcome.passed {
            println!("PASS {model} :: {audit_expr} (target: {target_table})");
        } else {
            eprintln!(
                "FAIL {model} :: {audit_expr} (target: {target_table}): {} violating row(s)",
                outcome.failing_rows
            );
        }
    }
    if json_output {
        println!("{}", JsonValue::Array(json_rows).to_json_string());
    } else {
        println!(
            "{} audit(s) run: {} passed, {} failed",
            audits.len(),
            audits.len() - failures,
            failures
        );
    }
    if failures > 0 {
        process::exit(1);
    }
}

fn apply_live_ddl_dir_alters(
    project: &karst_core::LoadedProject,
    env_name: &str,
    ctx: &MacroContext,
    plugin_eval: Option<&dyn ExternalMacroEvaluator>,
    ddl_dir: &Path,
    plan_opts: &mut PlanOptions,
) {
    let baseline = build_dry_run_plan_with_options(project, env_name, ctx, plugin_eval, plan_opts)
        .unwrap_or_else(|errs| {
            for e in errs {
                eprintln!("plan error: {e}");
            }
            process::exit(1);
        });
    let warnings = populate_online_alters_from_ddl_dir(project, &baseline, ddl_dir, plan_opts)
        .unwrap_or_else(|e| {
            eprintln!("drift error: {e}");
            process::exit(1);
        });
    for w in warnings {
        eprintln!("warning: {w}");
    }
}

fn load_plugin_set(
    plugin_paths: &[String],
    project: &mut karst_core::LoadedProject,
    env_name: &str,
) -> Option<WasmPluginSet> {
    if plugin_paths.is_empty() {
        return None;
    }
    let mut plugins = Vec::with_capacity(plugin_paths.len());
    for path in plugin_paths {
        let plugin = WasmPlugin::from_file(Path::new(path)).unwrap_or_else(|e| {
            eprintln!("plugin error ({path}): {e}");
            process::exit(1);
        });
        plugins.push(plugin);
    }
    let set = WasmPluginSet::new(plugins);
    let generated = set
        .generate_all(&project.config.project_name, env_name, "{}")
        .unwrap_or_else(|e| {
            eprintln!("plugin generate_models error: {e}");
            process::exit(1);
        });
    for gm in generated {
        if let Err(errs) = inject_virtual_model(project, &gm.virtual_path, &gm.sql) {
            for err in errs {
                eprintln!("generated model error: {err}");
            }
            process::exit(1);
        }
    }
    Some(set)
}

fn cmd_export_steps(root: &Path, flags: &[String]) {
    let mut project = match load_project(root) {
        Ok(p) => p,
        Err(errs) => {
            for e in errs {
                eprintln!("{e}");
            }
            process::exit(1);
        }
    };

    let mut env_name = project.config.default_env.clone();
    let mut state_path: Option<String> = None;
    let mut live_ddl_dir: Option<String> = None;
    let mut workflow_id = format!("env-apply-{env_name}");
    let mut cutoff_override: Option<String> = None;
    let mut evict_hot_before: Option<String> = None;
    let mut restate = false;
    let mut model_selectors: Vec<String> = Vec::new();
    let mut plugin_paths: Vec<String> = Vec::new();
    let mut task_queue = "karst-exec".to_string();
    let mut doris_profile: Option<String> = None;
    let mut ctx = MacroContext::default_for_env(&env_name, "");

    let mut i = 0;
    while i < flags.len() {
        let flag = flags[i].as_str();
        let next_val = || {
            flags.get(i + 1).cloned().unwrap_or_else(|| {
                eprintln!("error: `{flag}` requires a value");
                process::exit(2);
            })
        };
        match flag {
            "--env" => {
                env_name = next_val();
                ctx.env = env_name.clone();
                workflow_id = format!("env-apply-{env_name}");
                i += 2;
            }
            "--state" => {
                state_path = Some(next_val());
                i += 2;
            }
            "--start" => {
                let v = next_val();
                ctx.start_ts = v.clone();
                ctx.start_ds = v.chars().take(10).collect();
                i += 2;
            }
            "--end" => {
                let v = next_val();
                ctx.end_ts = v.clone();
                ctx.end_ds = v.chars().take(10).collect();
                i += 2;
            }
            "--workflow-id" => {
                workflow_id = next_val();
                i += 2;
            }
            "--cutoff" => {
                cutoff_override = Some(next_val());
                i += 2;
            }
            "--evict-hot-before" => {
                evict_hot_before = Some(next_val());
                i += 2;
            }
            "--task-queue" => {
                task_queue = next_val();
                i += 2;
            }
            "--profile" => {
                doris_profile = Some(next_val());
                i += 2;
            }
            "--select" => {
                model_selectors.push(next_val());
                i += 2;
            }
            "--live-ddl-dir" => {
                live_ddl_dir = Some(next_val());
                i += 2;
            }
            "--plugin" => {
                plugin_paths.push(next_val());
                i += 2;
            }
            "--restate" => {
                restate = true;
                i += 1;
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }

    if doris_profile.is_none() {
        doris_profile = project
            .config
            .environments
            .get(&env_name)
            .and_then(|e| e.doris_profile.clone());
    }

    let plugin_set = load_plugin_set(&plugin_paths, &mut project, &env_name);
    let plugin_eval: Option<&dyn ExternalMacroEvaluator> = plugin_set
        .as_ref()
        .map(|s| s as &dyn ExternalMacroEvaluator);

    let mut plan_opts = PlanOptions {
        evict_hot_before,
        model_selectors,
        ..PlanOptions::default()
    };
    let mut expected_env_epoch: i64 = 0;
    if let Some(ref spec) = state_path {
        let store = open_state_store(spec).unwrap_or_else(|e| {
            eprintln!("state error: {e}");
            process::exit(1);
        });
        expected_env_epoch = store
            .get_environment(&env_name)
            .unwrap_or_else(|e| {
                eprintln!("state error: {e}");
                process::exit(1);
            })
            .map_or(0, |e| e.env_epoch);
        if let Err(e) = populate_state_plan_options(
            &project,
            &env_name,
            &ctx,
            plugin_eval,
            store.as_ref(),
            restate,
            &mut plan_opts,
        ) {
            eprintln!("plan state error: {e}");
            process::exit(1);
        }
    }
    if let Some(ref c) = cutoff_override {
        plan_opts.view_cutoffs.insert("*".to_string(), c.clone());
    }
    let cutoff = cutoff_override.unwrap_or_else(|| {
        plan_opts
            .view_cutoffs
            .values()
            .next()
            .cloned()
            .unwrap_or_else(|| "2026-10-31 00:00:00".to_string())
    });
    if let Some(ref dir) = live_ddl_dir {
        apply_live_ddl_dir_alters(
            &project,
            &env_name,
            &ctx,
            plugin_eval,
            Path::new(dir),
            &mut plan_opts,
        );
    }

    let plan = build_dry_run_plan_with_options(&project, &env_name, &ctx, plugin_eval, &plan_opts)
        .unwrap_or_else(|errs| {
            for e in errs {
                eprintln!("plan error: {e}");
            }
            process::exit(1);
        });

    let steps = extract_temporal_step_requests(
        &project,
        &plan,
        &workflow_id,
        expected_env_epoch,
        &cutoff,
        &task_queue,
        doris_profile.as_deref(),
    );

    println!("[");
    for (idx, req) in steps.iter().enumerate() {
        let comma = if idx + 1 < steps.len() { "," } else { "" };
        println!("  {}{comma}", req.to_json());
    }
    println!("]");
}

fn cmd_exec_step(flags: &[String]) {
    let mut payload_path: Option<String> = None;
    let mut project_path: Option<String> = None;
    let mut state_path: Option<String> = None;
    let mut dry_run = false;
    let mut doris = DorisCliOpts::default();

    let mut i = 0;
    while i < flags.len() {
        let flag = flags[i].as_str();
        if let Some(consumed) = doris.try_consume(flag, &flags[i..]) {
            i += consumed;
            continue;
        }
        match flag {
            "--payload" => {
                if let Some(v) = flags.get(i + 1) {
                    payload_path = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--payload` requires a value");
                    process::exit(2);
                }
            }
            "--project" => {
                if let Some(v) = flags.get(i + 1) {
                    project_path = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--project` requires a value");
                    process::exit(2);
                }
            }
            "--state" => {
                if let Some(v) = flags.get(i + 1) {
                    state_path = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--state` requires a value");
                    process::exit(2);
                }
            }
            "--dry-run" => {
                dry_run = true;
                i += 1;
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }

    let Some(path) = payload_path else {
        eprintln!("error: `exec-step` requires `--payload <json_file>`");
        process::exit(2);
    };
    if !dry_run && doris.host.is_none() {
        eprintln!("error: `exec-step` requires `--dry-run` or `--doris-host <host>`");
        process::exit(2);
    }

    let raw = fs::read_to_string(&path).unwrap_or_else(|e| {
        eprintln!("error reading `{path}`: {e}");
        process::exit(1);
    });
    let req = TemporalStepRequest::from_json(&raw).unwrap_or_else(|e| {
        eprintln!("invalid step payload: {e}");
        process::exit(1);
    });

    let custom_audits = project_path
        .map(|dir| {
            load_project(Path::new(&dir))
                .unwrap_or_else(|errs| {
                    eprintln!("project load error `{dir}`: {}", errs.join("; "));
                    process::exit(1);
                })
                .audits
        })
        .unwrap_or_default();

    let store = state_path.map(|p| {
        open_state_store(&p).unwrap_or_else(|e| {
            eprintln!("state error: {e}");
            process::exit(1);
        })
    });
    let now_ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);

    let mut exec = open_executor(dry_run, &doris);
    let resp = execute_temporal_step(
        &req,
        exec.as_mut(),
        store.as_deref(),
        &custom_audits,
        now_ts,
    );
    println!("{}", resp.to_json());
    if resp.status != "ok" {
        process::exit(1);
    }
}

fn cmd_stream_load(file_path: &Path, flags: &[String]) {
    let mut database: Option<String> = None;
    let mut table: Option<String> = None;
    let mut format = StreamLoadFormat::Csv;
    let mut column_separator = ",".to_string();
    let mut columns: Vec<String> = Vec::new();
    let mut label: Option<String> = None;
    let mut fe_host: Option<String> = None;
    let mut fe_port: u16 = 8030;
    let mut user = "root".to_string();
    let mut password = String::new();
    let mut timeout_secs: u64 = 60;
    let mut dry_run = false;

    let mut i = 0;
    while i < flags.len() {
        match flags[i].as_str() {
            "--database" => {
                if let Some(v) = flags.get(i + 1) {
                    database = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--database` requires a value");
                    process::exit(2);
                }
            }
            "--table" => {
                if let Some(v) = flags.get(i + 1) {
                    table = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--table` requires a value");
                    process::exit(2);
                }
            }
            "--format" => {
                if let Some(v) = flags.get(i + 1) {
                    format = match v.to_ascii_lowercase().as_str() {
                        "csv" => StreamLoadFormat::Csv,
                        "json" => StreamLoadFormat::Json,
                        other => {
                            eprintln!(
                                "error: unknown stream-load format `{other}` (expected csv|json)"
                            );
                            process::exit(2);
                        }
                    };
                    i += 2;
                } else {
                    eprintln!("error: `--format` requires a value");
                    process::exit(2);
                }
            }
            "--separator" => {
                if let Some(v) = flags.get(i + 1) {
                    column_separator = v.clone();
                    i += 2;
                } else {
                    eprintln!("error: `--separator` requires a value");
                    process::exit(2);
                }
            }
            "--columns" => {
                if let Some(v) = flags.get(i + 1) {
                    columns = v
                        .split(',')
                        .map(str::trim)
                        .filter(|c| !c.is_empty())
                        .map(str::to_string)
                        .collect();
                    i += 2;
                } else {
                    eprintln!("error: `--columns` requires a value");
                    process::exit(2);
                }
            }
            "--label" => {
                if let Some(v) = flags.get(i + 1) {
                    label = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--label` requires a value");
                    process::exit(2);
                }
            }
            "--fe-host" => {
                if let Some(v) = flags.get(i + 1) {
                    fe_host = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--fe-host` requires a value");
                    process::exit(2);
                }
            }
            "--fe-port" => {
                if let Some(v) = flags.get(i + 1) {
                    fe_port = v.parse::<u16>().unwrap_or_else(|_| {
                        eprintln!("error: invalid `--fe-port` `{v}`");
                        process::exit(2);
                    });
                    i += 2;
                } else {
                    eprintln!("error: `--fe-port` requires a value");
                    process::exit(2);
                }
            }
            "--user" => {
                if let Some(v) = flags.get(i + 1) {
                    user = v.clone();
                    i += 2;
                } else {
                    eprintln!("error: `--user` requires a value");
                    process::exit(2);
                }
            }
            "--password" => {
                if let Some(v) = flags.get(i + 1) {
                    password = v.clone();
                    i += 2;
                } else {
                    eprintln!("error: `--password` requires a value");
                    process::exit(2);
                }
            }
            "--timeout" => {
                if let Some(v) = flags.get(i + 1) {
                    timeout_secs = v.parse::<u64>().unwrap_or_else(|_| {
                        eprintln!("error: invalid `--timeout` `{v}`");
                        process::exit(2);
                    });
                    i += 2;
                } else {
                    eprintln!("error: `--timeout` requires a value");
                    process::exit(2);
                }
            }
            "--dry-run" => {
                dry_run = true;
                i += 1;
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }

    let Some(db) = database else {
        eprintln!("error: `stream-load` requires `--database <db>`");
        process::exit(2);
    };
    let Some(tbl) = table else {
        eprintln!("error: `stream-load` requires `--table <tbl>`");
        process::exit(2);
    };
    let resolved_host = match (fe_host, dry_run) {
        (Some(h), _) => h,
        (None, true) => "127.0.0.1".to_string(),
        (None, false) => {
            eprintln!("error: `stream-load` requires `--dry-run` or `--fe-host <host>`");
            process::exit(2);
        }
    };

    let payload = fs::read(file_path).unwrap_or_else(|e| {
        eprintln!("error reading `{}`: {e}", file_path.display());
        process::exit(1);
    });
    let now_ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let resolved_label = label.unwrap_or_else(|| format!("karst_sl_{now_ts}"));
    let format_str = match format {
        StreamLoadFormat::Csv => "csv",
        StreamLoadFormat::Json => "json",
    };

    let cfg = StreamLoadConfig {
        fe_host: resolved_host,
        fe_port,
        user,
        password,
        database: db,
        table: tbl,
        label: resolved_label,
        column_separator,
        columns,
        format,
        timeout_secs,
    };

    if dry_run {
        let mut map = BTreeMap::new();
        map.insert(
            "status".to_string(),
            JsonValue::String("dry_run".to_string()),
        );
        map.insert(
            "url".to_string(),
            JsonValue::String(format!(
                "http://{}:{}/api/{}/{}/_stream_load",
                cfg.fe_host, cfg.fe_port, cfg.database, cfg.table
            )),
        );
        map.insert("database".to_string(), JsonValue::String(cfg.database));
        map.insert("table".to_string(), JsonValue::String(cfg.table));
        map.insert("label".to_string(), JsonValue::String(cfg.label));
        map.insert(
            "format".to_string(),
            JsonValue::String(format_str.to_string()),
        );
        map.insert(
            "column_separator".to_string(),
            JsonValue::String(cfg.column_separator),
        );
        map.insert(
            "columns".to_string(),
            JsonValue::Array(cfg.columns.into_iter().map(JsonValue::String).collect()),
        );
        map.insert(
            "bytes".to_string(),
            JsonValue::Int(i64::try_from(payload.len()).unwrap_or(i64::MAX)),
        );
        println!("{}", JsonValue::Object(map).to_json_string());
        return;
    }

    match stream_load(&cfg, &payload) {
        Ok(resp) => {
            let mut map = BTreeMap::new();
            map.insert("status".to_string(), JsonValue::String(resp.status.clone()));
            map.insert(
                "txn_id".to_string(),
                match resp.txn_id {
                    Some(id) => JsonValue::Int(id),
                    None => JsonValue::Null,
                },
            );
            map.insert("label".to_string(), JsonValue::String(resp.label));
            map.insert("message".to_string(), JsonValue::String(resp.message));
            map.insert(
                "number_loaded_rows".to_string(),
                JsonValue::Int(i64::try_from(resp.number_loaded_rows).unwrap_or(i64::MAX)),
            );
            map.insert(
                "number_filtered_rows".to_string(),
                JsonValue::Int(i64::try_from(resp.number_filtered_rows).unwrap_or(i64::MAX)),
            );
            println!("{}", JsonValue::Object(map).to_json_string());
            if !resp.status.eq_ignore_ascii_case("success") {
                process::exit(1);
            }
        }
        Err(e) => {
            eprintln!("stream-load error: {e}");
            process::exit(1);
        }
    }
}

fn cmd_gc(flags: &[String]) {
    let mut state_path: Option<String> = None;
    let mut keep_recent: usize = 3;
    let mut dry_run = false;
    let mut doris = DorisCliOpts::default();

    let mut i = 0;
    while i < flags.len() {
        let flag = flags[i].as_str();
        if let Some(consumed) = doris.try_consume(flag, &flags[i..]) {
            i += consumed;
            continue;
        }
        match flag {
            "--state" => {
                if let Some(v) = flags.get(i + 1) {
                    state_path = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--state` requires a value");
                    process::exit(2);
                }
            }
            "--keep-recent" => {
                if let Some(v) = flags.get(i + 1).and_then(|s| s.parse::<usize>().ok()) {
                    keep_recent = v;
                    i += 2;
                } else {
                    eprintln!("error: `--keep-recent` requires a non-negative integer");
                    process::exit(2);
                }
            }
            "--dry-run" => {
                dry_run = true;
                i += 1;
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }

    let Some(db_spec) = state_path else {
        eprintln!("error: `gc` requires `--state <db|postgres://...>`");
        process::exit(2);
    };
    if !dry_run && doris.host.is_none() {
        eprintln!("error: `gc` requires either `--dry-run` or `--doris-host <host>`");
        process::exit(2);
    }

    let store = open_state_store(&db_spec).unwrap_or_else(|e| {
        eprintln!("state error: {e}");
        process::exit(1);
    });
    let now_ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);

    let req = TemporalStepRequest {
        plan_id: format!("gc-{now_ts}"),
        workflow_id: "cli-gc".to_string(),
        env_name: "global".to_string(),
        expected_env_epoch: 0,
        step_id: format!("gc-sweep-{now_ts}"),
        step_kind: "gc_sweep".to_string(),
        model: String::new(),
        doris_profile: None,
        compute_group: None,
        task_queue: "karst-env-apply".to_string(),
        write_semantics: "ddl".to_string(),
        retry_safe: true,
        sql: String::new(),
        physical_table: None,
        audit_expr: None,
        tier: Some(keep_recent.to_string()),
        start_ts: None,
        end_ts: None,
        snapshot_id: None,
        plan_json: None,
    };

    let mut exec = open_executor(dry_run, &doris);
    let resp = execute_temporal_step(&req, exec.as_mut(), Some(store.as_ref()), &[], now_ts);
    println!("{}", resp.to_json());
    if resp.status != "ok" {
        process::exit(1);
    }
}

fn cmd_cancel_step(flags: &[String]) {
    let mut connection_id: Option<u32> = None;
    let mut dry_run = false;
    let mut doris = DorisCliOpts::default();

    let mut i = 0;
    while i < flags.len() {
        let flag = flags[i].as_str();
        if let Some(consumed) = doris.try_consume(flag, &flags[i..]) {
            i += consumed;
            continue;
        }
        match flag {
            "--connection-id" => {
                if let Some(v) = flags.get(i + 1).and_then(|s| s.parse::<u32>().ok()) {
                    connection_id = Some(v);
                    i += 2;
                } else {
                    eprintln!("error: `--connection-id` requires a valid u32 integer");
                    process::exit(2);
                }
            }
            "--dry-run" => {
                dry_run = true;
                i += 1;
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }

    let Some(conn_id) = connection_id else {
        eprintln!("error: `cancel-step` requires `--connection-id <id>`");
        process::exit(2);
    };
    if !dry_run && doris.host.is_none() {
        eprintln!("error: `cancel-step` requires either `--dry-run` or `--doris-host <host>`");
        process::exit(2);
    }

    let mut exec = open_executor(dry_run, &doris);
    if let Err(e) = cancel_temporal_step(exec.as_mut(), conn_id) {
        eprintln!("cancel-step error: {e}");
        process::exit(1);
    }
    println!(
        "Cancelled query connection {conn_id} ({})",
        if dry_run { "dry-run" } else { "live" }
    );
}

#[derive(Default)]
struct DorisCliOpts {
    host: Option<String>,
    port: Option<u16>,
    user: Option<String>,
    password: Option<String>,
    database: Option<String>,
}

impl DorisCliOpts {
    fn try_consume(&mut self, flag: &str, slice: &[String]) -> Option<usize> {
        let val = || {
            slice.get(1).cloned().unwrap_or_else(|| {
                eprintln!("error: `{flag}` requires a value");
                process::exit(2);
            })
        };
        match flag {
            "--doris-host" => {
                self.host = Some(val());
                Some(2)
            }
            "--doris-port" => {
                let p = val().parse::<u16>().unwrap_or_else(|_| {
                    eprintln!("error: invalid `--doris-port`");
                    process::exit(2);
                });
                self.port = Some(p);
                Some(2)
            }
            "--doris-user" => {
                self.user = Some(val());
                Some(2)
            }
            "--doris-password" => {
                self.password = Some(val());
                Some(2)
            }
            "--doris-db" => {
                self.database = Some(val());
                Some(2)
            }
            _ => None,
        }
    }
}

fn open_executor(dry_run: bool, doris: &DorisCliOpts) -> Box<dyn SqlExecutor> {
    if dry_run {
        return Box::new(MockSqlExecutor::new());
    }
    let host = doris
        .host
        .clone()
        .unwrap_or_else(|| "127.0.0.1".to_string());
    let cfg = DorisMysqlConfig {
        host,
        port: doris.port.unwrap_or(9030),
        user: doris.user.clone().unwrap_or_else(|| "root".to_string()),
        password: doris.password.clone().unwrap_or_default(),
        database: doris.database.clone(),
        timeout_secs: 60,
    };
    let conn = DorisMysqlExecutor::connect(cfg).unwrap_or_else(|e| {
        eprintln!("doris connection error: {e}");
        process::exit(1);
    });
    Box::new(conn)
}

fn cmd_status(flags: &[String]) {
    let mut env_name = "dev".to_string();
    let mut state_path: Option<String> = None;

    let mut i = 0;
    while i < flags.len() {
        match flags[i].as_str() {
            "--env" => {
                if let Some(v) = flags.get(i + 1) {
                    env_name = v.clone();
                    i += 2;
                } else {
                    eprintln!("error: `--env` requires a value");
                    process::exit(2);
                }
            }
            "--state" => {
                if let Some(v) = flags.get(i + 1) {
                    state_path = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--state` requires a value");
                    process::exit(2);
                }
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }

    let Some(db_path) = state_path else {
        eprintln!("error: `status` requires `--state <db|postgres://...>`");
        process::exit(2);
    };

    let store = open_state_store(&db_path).unwrap_or_else(|e| {
        eprintln!("state error: {e}");
        process::exit(1);
    });

    let Some(env_rec) = store.get_environment(&env_name).unwrap_or_else(|e| {
        eprintln!("state error: {e}");
        process::exit(1);
    }) else {
        println!("Environment `{env_name}` has not been initialized in {db_path}.");
        return;
    };

    println!(
        "Environment `{}` (epoch={}, active_plan={})",
        env_rec.env_name,
        env_rec.env_epoch,
        env_rec.active_plan_id.as_deref().unwrap_or("none")
    );
    let bindings = store
        .get_environment_bindings(&env_name)
        .unwrap_or_default();
    for b in bindings {
        println!(
            "  - {} -> snapshot={}.. (view_cutoff={})",
            b.model_name,
            &b.snapshot_id[..12.min(b.snapshot_id.len())],
            b.view_cutoff_ts
                .map_or_else(|| "none".to_string(), |t| t.to_string())
        );
        for tier in ["primary", "hot", "cold"] {
            if let Ok(ivs) = store.get_intervals(&b.snapshot_id, tier) {
                if !ivs.is_empty() {
                    let rendered: Vec<String> =
                        ivs.ranges().iter().map(ToString::to_string).collect();
                    println!("      intervals[{tier}]: {}", rendered.join(", "));
                }
            }
        }
    }
}

fn cmd_envs(flags: &[String]) {
    let mut state_path: Option<String> = None;
    let mut i = 0;
    while i < flags.len() {
        match flags[i].as_str() {
            "--state" => {
                if let Some(v) = flags.get(i + 1) {
                    state_path = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--state` requires a value");
                    process::exit(2);
                }
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }
    let Some(db_path) = state_path else {
        eprintln!("error: `envs` requires `--state <db|postgres://...>`");
        process::exit(2);
    };
    let store = open_state_store(&db_path).unwrap_or_else(|e| {
        eprintln!("state error: {e}");
        process::exit(1);
    });
    let envs = store.list_environments().unwrap_or_else(|e| {
        eprintln!("state error: {e}");
        process::exit(1);
    });
    if envs.is_empty() {
        println!("No environments recorded in {db_path}.");
        return;
    }
    println!("Environments ({}):", envs.len());
    for e in envs {
        let exp = e
            .expires_at
            .map_or_else(|| "never".to_string(), format_utc_timestamp);
        println!(
            "  - {}  epoch={}  active_plan={}  expires_at={exp}",
            e.env_name,
            e.env_epoch,
            e.active_plan_id.as_deref().unwrap_or("none")
        );
    }
}

fn cmd_history(flags: &[String]) {
    let mut env_name = "dev".to_string();
    let mut state_path: Option<String> = None;
    let mut limit: usize = 20;

    let mut i = 0;
    while i < flags.len() {
        match flags[i].as_str() {
            "--env" => {
                if let Some(v) = flags.get(i + 1) {
                    env_name = v.clone();
                    i += 2;
                } else {
                    eprintln!("error: `--env` requires a value");
                    process::exit(2);
                }
            }
            "--state" => {
                if let Some(v) = flags.get(i + 1) {
                    state_path = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--state` requires a value");
                    process::exit(2);
                }
            }
            "--limit" => {
                if let Some(v) = flags
                    .get(i + 1)
                    .and_then(|s| s.parse::<usize>().ok())
                    .filter(|n| *n > 0)
                {
                    limit = v;
                    i += 2;
                } else {
                    eprintln!("error: `--limit` requires a positive integer");
                    process::exit(2);
                }
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }

    let Some(db_path) = state_path else {
        eprintln!("error: `history` requires `--state <db|postgres://...>`");
        process::exit(2);
    };
    let store = open_state_store(&db_path).unwrap_or_else(|e| {
        eprintln!("state error: {e}");
        process::exit(1);
    });
    let plans = store.list_plans(&env_name, limit).unwrap_or_else(|e| {
        eprintln!("state error: {e}");
        process::exit(1);
    });
    if plans.is_empty() {
        println!("No plans recorded for environment `{env_name}` in {db_path}.");
        return;
    }
    println!("Plan history for `{env_name}` ({} entry(s)):", plans.len());
    for p in plans {
        println!(
            "  - {}  status={}  base_epoch={}  created_at={}",
            p.plan_id,
            p.status,
            p.base_env_epoch,
            format_utc_timestamp(p.created_at)
        );
    }
}

fn cmd_rollback(flags: &[String]) {
    let mut env_name = "dev".to_string();
    let mut state_path: Option<String> = None;
    let mut target_plan_id: Option<String> = None;
    let mut strategy = EnvStrategyKind::DorisView;
    let mut dry_run = false;
    let mut doris = DorisCliOpts::default();

    let mut i = 0;
    while i < flags.len() {
        let flag = flags[i].as_str();
        if let Some(consumed) = doris.try_consume(flag, &flags[i..]) {
            i += consumed;
            continue;
        }
        let next_val = || {
            flags.get(i + 1).cloned().unwrap_or_else(|| {
                eprintln!("error: `{flag}` requires a value");
                process::exit(2);
            })
        };
        match flag {
            "--env" => {
                env_name = next_val();
                i += 2;
            }
            "--state" => {
                state_path = Some(next_val());
                i += 2;
            }
            "--to-plan" => {
                target_plan_id = Some(next_val());
                i += 2;
            }
            "--strategy" => {
                let v = next_val();
                strategy = match v.to_ascii_lowercase().as_str() {
                    "doris_view" => EnvStrategyKind::DorisView,
                    "iceberg_wap" | "iceberg_branch_wap" => EnvStrategyKind::IcebergBranchWap {
                        branch_prefix: "wap".to_string(),
                    },
                    other => {
                        eprintln!(
                            "error: unknown strategy `{other}` (expected doris_view or iceberg_wap)"
                        );
                        process::exit(2);
                    }
                };
                i += 2;
            }
            "--dry-run" => {
                dry_run = true;
                i += 1;
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }

    let Some(db_path) = state_path else {
        eprintln!("error: `rollback` requires `--state <db|postgres://...>`");
        process::exit(2);
    };
    if !dry_run && doris.host.is_none() {
        eprintln!("error: `rollback` requires either `--dry-run` or `--doris-host <host>`");
        process::exit(2);
    }

    let store = open_state_store(&db_path).unwrap_or_else(|e| {
        eprintln!("state error: {e}");
        process::exit(1);
    });
    let now_ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let mut exec = open_executor(dry_run, &doris);

    let report = rollback_environment(
        exec.as_mut(),
        store.as_ref(),
        &RollbackConfig {
            env_name,
            target_plan_id,
            strategy,
            now_ts,
        },
    )
    .unwrap_or_else(|e| {
        eprintln!("rollback error: {e}");
        process::exit(1);
    });

    println!(
        "Rolled back `{}` to plan {} ({}): env_epoch={}, bindings={} (rollback_plan={})",
        report.env_name,
        report.to_plan_id,
        if dry_run { "dry-run" } else { "live" },
        report.new_env_epoch,
        report.bindings_restored,
        report.rollback_plan_id
    );
}

fn cmd_expire_env(flags: &[String]) {
    let mut env_name: Option<String> = None;
    let mut state_path: Option<String> = None;
    let mut ttl_secs: i64 = 0;

    let mut i = 0;
    while i < flags.len() {
        match flags[i].as_str() {
            "--env" => {
                if let Some(v) = flags.get(i + 1) {
                    env_name = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--env` requires a value");
                    process::exit(2);
                }
            }
            "--state" => {
                if let Some(v) = flags.get(i + 1) {
                    state_path = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--state` requires a value");
                    process::exit(2);
                }
            }
            "--ttl" => {
                if let Some(v) = flags
                    .get(i + 1)
                    .and_then(|s| s.parse::<i64>().ok())
                    .filter(|v| *v >= 0)
                {
                    ttl_secs = v;
                    i += 2;
                } else {
                    eprintln!("error: `--ttl` requires a non-negative integer number of seconds");
                    process::exit(2);
                }
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }

    let (Some(db_path), Some(env)) = (state_path, env_name) else {
        eprintln!("error: `expire-env` requires `--state <db|postgres://...>` and `--env <env>`");
        process::exit(2);
    };
    let store = open_state_store(&db_path).unwrap_or_else(|e| {
        eprintln!("state error: {e}");
        process::exit(1);
    });
    let now_ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    let expires_at = now_ts + ttl_secs;

    store
        .expire_environment(&env, expires_at, now_ts)
        .unwrap_or_else(|e| {
            eprintln!("expire-env error: {e}");
            process::exit(1);
        });
    println!(
        "Expired environment `{env}` (expires_at={})",
        format_utc_timestamp(expires_at)
    );
}

fn cmd_diff(flags: &[String]) {
    let mut state_path: Option<String> = None;
    let mut from_env: Option<String> = None;
    let mut to_env: Option<String> = None;
    let mut json_output = false;

    let mut i = 0;
    while i < flags.len() {
        let flag = flags[i].as_str();
        let next_val = || {
            flags.get(i + 1).cloned().unwrap_or_else(|| {
                eprintln!("error: `{flag}` requires a value");
                process::exit(2);
            })
        };
        match flag {
            "--state" => {
                state_path = Some(next_val());
                i += 2;
            }
            "--from" => {
                from_env = Some(next_val());
                i += 2;
            }
            "--to" => {
                to_env = Some(next_val());
                i += 2;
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

    let (Some(db_path), Some(from_name), Some(to_name)) = (state_path, from_env, to_env) else {
        eprintln!(
            "error: `diff` requires `--state <db|postgres://...> --from <env_a> --to <env_b>`"
        );
        process::exit(2);
    };

    let store = open_state_store(&db_path).unwrap_or_else(|e| {
        eprintln!("state error: {e}");
        process::exit(1);
    });
    let from_rec = store
        .get_environment(&from_name)
        .unwrap_or_else(|e| {
            eprintln!("state error: {e}");
            process::exit(1);
        })
        .unwrap_or_else(|| {
            eprintln!("error: environment `{from_name}` does not exist in {db_path}");
            process::exit(1);
        });
    let to_rec = store
        .get_environment(&to_name)
        .unwrap_or_else(|e| {
            eprintln!("state error: {e}");
            process::exit(1);
        })
        .unwrap_or_else(|| {
            eprintln!("error: environment `{to_name}` does not exist in {db_path}");
            process::exit(1);
        });

    let from_bindings: BTreeMap<String, EnvBindingRecord> = store
        .get_environment_bindings(&from_name)
        .unwrap_or_default()
        .into_iter()
        .map(|b| (b.model_name.clone(), b))
        .collect();
    let to_bindings: BTreeMap<String, EnvBindingRecord> = store
        .get_environment_bindings(&to_name)
        .unwrap_or_default()
        .into_iter()
        .map(|b| (b.model_name.clone(), b))
        .collect();

    let mut all_models: BTreeSet<String> = BTreeSet::new();
    all_models.extend(from_bindings.keys().cloned());
    all_models.extend(to_bindings.keys().cloned());

    struct DiffEntry {
        model: String,
        status: String,
        from_snapshot: Option<String>,
        to_snapshot: Option<String>,
        added_columns: Vec<String>,
        removed_columns: Vec<String>,
        reason: String,
    }

    let mut entries = Vec::with_capacity(all_models.len());
    for model_name in all_models {
        let from_b = from_bindings.get(&model_name);
        let to_b = to_bindings.get(&model_name);
        match (from_b, to_b) {
            (None, Some(tb)) => {
                entries.push(DiffEntry {
                    model: model_name,
                    status: "added".to_string(),
                    from_snapshot: None,
                    to_snapshot: Some(tb.snapshot_id.clone()),
                    added_columns: Vec::new(),
                    removed_columns: Vec::new(),
                    reason: "model added in target environment".to_string(),
                });
            }
            (Some(fb), None) => {
                entries.push(DiffEntry {
                    model: model_name,
                    status: "removed".to_string(),
                    from_snapshot: Some(fb.snapshot_id.clone()),
                    to_snapshot: None,
                    added_columns: Vec::new(),
                    removed_columns: Vec::new(),
                    reason: "model removed in target environment".to_string(),
                });
            }
            (Some(fb), Some(tb)) if fb.snapshot_id == tb.snapshot_id => {
                entries.push(DiffEntry {
                    model: model_name,
                    status: "no_change".to_string(),
                    from_snapshot: Some(fb.snapshot_id.clone()),
                    to_snapshot: Some(tb.snapshot_id.clone()),
                    added_columns: Vec::new(),
                    removed_columns: Vec::new(),
                    reason: "identical snapshot".to_string(),
                });
            }
            (Some(fb), Some(tb)) => {
                let from_snap = store.get_snapshot(&fb.snapshot_id).ok().flatten();
                let to_snap = store.get_snapshot(&tb.snapshot_id).ok().flatten();
                match (from_snap, to_snap) {
                    (Some(fs), Some(ts)) => {
                        let from_cols = deserialize_schema_tsv(&fs.schema_json);
                        let to_cols = deserialize_schema_tsv(&ts.schema_json);
                        let from_names: BTreeSet<String> = from_cols
                            .iter()
                            .map(|c| c.name.to_ascii_lowercase())
                            .collect();
                        let to_names: BTreeSet<String> = to_cols
                            .iter()
                            .map(|c| c.name.to_ascii_lowercase())
                            .collect();
                        let added_columns: Vec<String> = to_cols
                            .iter()
                            .filter(|c| !from_names.contains(&c.name.to_ascii_lowercase()))
                            .map(|c| c.name.clone())
                            .collect();
                        let removed_columns: Vec<String> = from_cols
                            .iter()
                            .filter(|c| !to_names.contains(&c.name.to_ascii_lowercase()))
                            .map(|c| c.name.clone())
                            .collect();

                        let target = match ts.storage_kind.to_ascii_lowercase().as_str() {
                            "iceberg" => StorageTarget::Iceberg { format_version: 2 },
                            "hybrid_tiered" => StorageTarget::HybridTiered {
                                iceberg_format_version: 2,
                            },
                            _ => StorageTarget::DorisInternal,
                        };
                        let old_summary = ModelSnapshotSummary {
                            data_hash: fs.data_hash,
                            physical_hash: fs.physical_hash,
                            meta_hash: fs.meta_hash,
                            storage: None,
                            columns: from_cols,
                        };
                        let new_summary = ModelSnapshotSummary {
                            data_hash: ts.data_hash,
                            physical_hash: ts.physical_hash,
                            meta_hash: ts.meta_hash,
                            storage: None,
                            columns: to_cols,
                        };
                        let report = classify_model_diff(&old_summary, &new_summary, target);
                        entries.push(DiffEntry {
                            model: model_name,
                            status: report.category.as_str().to_string(),
                            from_snapshot: Some(fb.snapshot_id.clone()),
                            to_snapshot: Some(tb.snapshot_id.clone()),
                            added_columns,
                            removed_columns,
                            reason: report.reasons.join("; "),
                        });
                    }
                    _ => {
                        entries.push(DiffEntry {
                            model: model_name,
                            status: "changed".to_string(),
                            from_snapshot: Some(fb.snapshot_id.clone()),
                            to_snapshot: Some(tb.snapshot_id.clone()),
                            added_columns: Vec::new(),
                            removed_columns: Vec::new(),
                            reason: "snapshot metadata unavailable".to_string(),
                        });
                    }
                }
            }
            (None, None) => {}
        }
    }

    if json_output {
        let model_objs: Vec<JsonValue> = entries
            .into_iter()
            .map(|e| {
                let mut m = BTreeMap::new();
                m.insert("model".to_string(), JsonValue::String(e.model));
                m.insert("status".to_string(), JsonValue::String(e.status));
                m.insert(
                    "from_snapshot".to_string(),
                    e.from_snapshot.map_or(JsonValue::Null, JsonValue::String),
                );
                m.insert(
                    "to_snapshot".to_string(),
                    e.to_snapshot.map_or(JsonValue::Null, JsonValue::String),
                );
                m.insert(
                    "added_columns".to_string(),
                    JsonValue::Array(e.added_columns.into_iter().map(JsonValue::String).collect()),
                );
                m.insert(
                    "removed_columns".to_string(),
                    JsonValue::Array(
                        e.removed_columns
                            .into_iter()
                            .map(JsonValue::String)
                            .collect(),
                    ),
                );
                m.insert("reason".to_string(), JsonValue::String(e.reason));
                JsonValue::Object(m)
            })
            .collect();
        let mut root_obj = BTreeMap::new();
        root_obj.insert("from_env".to_string(), JsonValue::String(from_name));
        root_obj.insert("from_epoch".to_string(), JsonValue::Int(from_rec.env_epoch));
        root_obj.insert("to_env".to_string(), JsonValue::String(to_name));
        root_obj.insert("to_epoch".to_string(), JsonValue::Int(to_rec.env_epoch));
        root_obj.insert("models".to_string(), JsonValue::Array(model_objs));
        println!("{}", JsonValue::Object(root_obj).to_json_string());
        return;
    }

    println!(
        "Environment Diff: `{from_name}` (epoch={}) -> `{to_name}` (epoch={})",
        from_rec.env_epoch, to_rec.env_epoch
    );
    for e in entries {
        let from_short = e
            .from_snapshot
            .as_deref()
            .map_or("none", |s| &s[..12.min(s.len())]);
        let to_short = e
            .to_snapshot
            .as_deref()
            .map_or("none", |s| &s[..12.min(s.len())]);
        let mut details = Vec::new();
        if !e.added_columns.is_empty() {
            details.push(format!("+cols:[{}]", e.added_columns.join(", ")));
        }
        if !e.removed_columns.is_empty() {
            details.push(format!("-cols:[{}]", e.removed_columns.join(", ")));
        }
        if !e.reason.is_empty() {
            details.push(e.reason);
        }
        println!(
            "  - {} => {} ({from_short} -> {to_short}; {})",
            e.model,
            e.status,
            details.join(", ")
        );
    }
}

fn deserialize_schema_tsv(raw: &str) -> Vec<ColumnMeta> {
    raw.lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|line| {
            let mut parts = line.split('|');
            let name = parts.next()?.to_string();
            let ty_str = parts.next()?;
            let nullable = parts.next().is_some_and(|v| v == "true");
            let data_type = parse_data_type(ty_str).unwrap_or(DataType::String);
            Some(ColumnMeta {
                name,
                data_type,
                nullable,
                comment: None,
                field_id: None,
            })
        })
        .collect()
}

fn planned_to_column_metas(m: &PlannedModel) -> Vec<ColumnMeta> {
    m.output_columns
        .iter()
        .map(|c| ColumnMeta {
            name: c.name.clone(),
            data_type: c
                .data_type
                .as_deref()
                .and_then(parse_data_type)
                .unwrap_or(DataType::String),
            nullable: c.nullable,
            comment: None,
            field_id: None,
        })
        .collect()
}

fn report_diagnostics(path: &str, source: &str, diags: &[Diagnostic]) -> bool {
    let mut has_errors = false;
    for d in diags {
        if d.severity == Severity::Error {
            has_errors = true;
        }
        eprintln!("{}\n", d.render(path, source));
    }
    has_errors
}

fn cmd_parse(path: &str, source: &str) {
    let parsed = parse_file(source);
    let has_errors = report_diagnostics(path, source, &parsed.diagnostics);
    println!("Parsed {} item(s) from {path}:", parsed.value.len());
    for (idx, item) in parsed.value.iter().enumerate() {
        println!("  [{idx}] {item:#?}");
    }
    if has_errors {
        process::exit(1);
    }
}

fn cmd_fmt(target: &Path, flags: &[String]) {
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

fn render_audit_expr(expr: &Expr) -> String {
    match expr {
        Expr::Function { name, args, .. } => {
            let rendered_args: Vec<String> = args.iter().map(render_audit_expr).collect();
            format!("{}({})", name.display_name(), rendered_args.join(", "))
        }
        Expr::Ident(id) => id.value.clone(),
        Expr::CompoundIdent(parts) => parts
            .iter()
            .map(|p| p.value.as_str())
            .collect::<Vec<_>>()
            .join("."),
        Expr::String(s) => format!("'{s}'"),
        Expr::Number(n) => n.clone(),
        _ => format!("{expr:?}"),
    }
}

fn cmd_inspect(project_dir: &Path, flags: &[String]) {
    let mut model_filter: Option<String> = None;
    let mut env_override: Option<String> = None;
    let mut json_output = false;

    let mut i = 0;
    while i < flags.len() {
        match flags[i].as_str() {
            "--model" => {
                if let Some(v) = flags.get(i + 1) {
                    model_filter = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--model` requires a value");
                    process::exit(2);
                }
            }
            "--env" => {
                if let Some(v) = flags.get(i + 1) {
                    env_override = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--env` requires a value");
                    process::exit(2);
                }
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

    let project = match load_project(project_dir) {
        Ok(p) => p,
        Err(errs) => {
            for e in errs {
                eprintln!("{e}");
            }
            process::exit(1);
        }
    };
    let env_name = env_override.unwrap_or_else(|| project.config.default_env.clone());
    let ctx = MacroContext::default_for_env(&env_name, "");
    let plan = match build_dry_run_plan(&project, &env_name, &ctx) {
        Ok(p) => p,
        Err(errs) => {
            for e in errs {
                eprintln!("inspect plan error: {e}");
            }
            process::exit(1);
        }
    };

    let loaded_by_fqn: BTreeMap<String, &karst_core::LoadedModel> = project
        .models
        .iter()
        .map(|m| (m.canonical_name.display_fqn(), m))
        .collect();
    let mut downstream_map: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for pm in &plan.models {
        for up in &pm.upstream_models {
            downstream_map
                .entry(up.clone())
                .or_default()
                .insert(pm.name.clone());
        }
    }

    let selected: Vec<&PlannedModel> = if let Some(needle) = &model_filter {
        let needle_lower = needle.to_ascii_lowercase();
        let matched: Vec<&PlannedModel> = plan
            .models
            .iter()
            .filter(|pm| {
                let fqn_lower = pm.name.to_ascii_lowercase();
                if fqn_lower == needle_lower || fqn_lower.ends_with(&format!(".{needle_lower}")) {
                    return true;
                }
                loaded_by_fqn.get(&pm.name).is_some_and(|lm| {
                    lm.def
                        .header
                        .name
                        .display_name()
                        .eq_ignore_ascii_case(needle)
                })
            })
            .collect();
        if matched.is_empty() {
            eprintln!("error: no model matching `{needle}` in project");
            process::exit(1);
        }
        matched
    } else {
        plan.models.iter().collect()
    };

    if json_output {
        let macros_json: Vec<JsonValue> = project
            .macros
            .iter()
            .map(|(_, mac)| {
                let mut obj = BTreeMap::new();
                obj.insert(
                    "name".to_string(),
                    JsonValue::String(mac.name.value.clone()),
                );
                obj.insert(
                    "params".to_string(),
                    JsonValue::Array(
                        mac.params
                            .iter()
                            .map(|p| JsonValue::String(p.value.clone()))
                            .collect(),
                    ),
                );
                JsonValue::Object(obj)
            })
            .collect();
        let audits_json: Vec<JsonValue> = project
            .audits
            .iter()
            .map(|a| JsonValue::String(a.name.value.clone()))
            .collect();
        let models_json: Vec<JsonValue> = selected
            .iter()
            .map(|pm| {
                let loaded = loaded_by_fqn.get(&pm.name).copied();
                let rel_path = loaded.map_or_else(String::new, |lm| {
                    lm.path
                        .strip_prefix(project_dir)
                        .unwrap_or(&lm.path)
                        .display()
                        .to_string()
                });
                let targets_json: Vec<JsonValue> = pm
                    .physical_targets
                    .iter()
                    .map(|t| {
                        let mut to = BTreeMap::new();
                        to.insert("tier".to_string(), JsonValue::String(t.tier.clone()));
                        to.insert(
                            "storage_kind".to_string(),
                            JsonValue::String(t.storage_kind.clone()),
                        );
                        to.insert(
                            "table_fqn".to_string(),
                            JsonValue::String(t.table_fqn.clone()),
                        );
                        JsonValue::Object(to)
                    })
                    .collect();
                let downstream: Vec<JsonValue> = downstream_map
                    .get(&pm.name)
                    .into_iter()
                    .flat_map(|set| set.iter().cloned())
                    .map(JsonValue::String)
                    .collect();
                let cols_json: Vec<JsonValue> = pm
                    .output_columns
                    .iter()
                    .map(|c| {
                        let mut co = BTreeMap::new();
                        co.insert("name".to_string(), JsonValue::String(c.name.clone()));
                        co.insert(
                            "type".to_string(),
                            c.data_type
                                .as_deref()
                                .map_or(JsonValue::Null, |t| JsonValue::String(t.to_string())),
                        );
                        co.insert("nullable".to_string(), JsonValue::Bool(c.nullable));
                        JsonValue::Object(co)
                    })
                    .collect();
                let model_audits: Vec<JsonValue> = loaded.map_or_else(Vec::new, |lm| {
                    lm.def
                        .header
                        .audits
                        .iter()
                        .map(|a| JsonValue::String(render_audit_expr(a)))
                        .collect()
                });

                let mut mo = BTreeMap::new();
                mo.insert("name".to_string(), JsonValue::String(pm.name.clone()));
                mo.insert("path".to_string(), JsonValue::String(rel_path));
                mo.insert("kind".to_string(), JsonValue::String(pm.kind.clone()));
                mo.insert(
                    "write_semantics".to_string(),
                    JsonValue::String(pm.write_semantics.as_str().to_string()),
                );
                mo.insert(
                    "snapshot_id".to_string(),
                    JsonValue::String(pm.fingerprints.snapshot_id.clone()),
                );
                mo.insert(
                    "data_hash".to_string(),
                    JsonValue::String(pm.fingerprints.data_hash.clone()),
                );
                mo.insert(
                    "physical_hash".to_string(),
                    JsonValue::String(pm.fingerprints.physical_hash.clone()),
                );
                mo.insert(
                    "meta_hash".to_string(),
                    JsonValue::String(pm.fingerprints.meta_hash.clone()),
                );
                mo.insert(
                    "storage_targets".to_string(),
                    JsonValue::Array(targets_json),
                );
                mo.insert(
                    "upstream".to_string(),
                    JsonValue::Array(
                        pm.upstream_models
                            .iter()
                            .cloned()
                            .map(JsonValue::String)
                            .collect(),
                    ),
                );
                mo.insert("downstream".to_string(), JsonValue::Array(downstream));
                mo.insert(
                    "external_sources".to_string(),
                    JsonValue::Array(
                        pm.external_sources
                            .iter()
                            .cloned()
                            .map(JsonValue::String)
                            .collect(),
                    ),
                );
                mo.insert("columns".to_string(), JsonValue::Array(cols_json));
                mo.insert("audits".to_string(), JsonValue::Array(model_audits));
                mo.insert(
                    "expanded_sql".to_string(),
                    pm.expanded_sql
                        .as_deref()
                        .map_or(JsonValue::Null, |s| JsonValue::String(s.to_string())),
                );
                JsonValue::Object(mo)
            })
            .collect();

        let mut root = BTreeMap::new();
        root.insert(
            "project".to_string(),
            JsonValue::String(project.config.project_name),
        );
        root.insert("env".to_string(), JsonValue::String(env_name));
        root.insert("macros".to_string(), JsonValue::Array(macros_json));
        root.insert("audits".to_string(), JsonValue::Array(audits_json));
        root.insert("models".to_string(), JsonValue::Array(models_json));
        println!("{}", JsonValue::Object(root).to_json_string());
        return;
    }

    println!("Project: {} (env={env_name})", project.config.project_name);
    let macro_labels: Vec<String> = project
        .macros
        .iter()
        .map(|(_, m)| {
            let ps: Vec<&str> = m.params.iter().map(|p| p.value.as_str()).collect();
            format!("@{}({})", m.name.value, ps.join(", "))
        })
        .collect();
    println!(
        "Macros: {}",
        if macro_labels.is_empty() {
            "(none)".to_string()
        } else {
            macro_labels.join(", ")
        }
    );
    let audit_labels: Vec<&str> = project
        .audits
        .iter()
        .map(|a| a.name.value.as_str())
        .collect();
    println!(
        "Custom audits: {}",
        if audit_labels.is_empty() {
            "(none)".to_string()
        } else {
            audit_labels.join(", ")
        }
    );

    for pm in &selected {
        let loaded = loaded_by_fqn.get(&pm.name).copied();
        let rel_path = loaded.map_or_else(String::new, |lm| {
            lm.path
                .strip_prefix(project_dir)
                .unwrap_or(&lm.path)
                .display()
                .to_string()
        });
        println!("\nModel: {}", pm.name);
        println!("  Kind: {} ({})", pm.kind, pm.write_semantics.as_str());
        if !rel_path.is_empty() {
            println!("  Path: {rel_path}");
        }
        let s = &pm.fingerprints.snapshot_id;
        let d = &pm.fingerprints.data_hash;
        let p = &pm.fingerprints.physical_hash;
        let m = &pm.fingerprints.meta_hash;
        println!(
            "  Hashes: snapshot={} data={} physical={} meta={}",
            &s[..12.min(s.len())],
            &d[..12.min(d.len())],
            &p[..12.min(p.len())],
            &m[..12.min(m.len())],
        );
        if !pm.physical_targets.is_empty() {
            let targets: Vec<String> = pm
                .physical_targets
                .iter()
                .map(|t| format!("[{}:{}] {}", t.tier, t.storage_kind, t.table_fqn))
                .collect();
            println!("  Targets: {}", targets.join(", "));
        }
        println!(
            "  Upstream: {}",
            if pm.upstream_models.is_empty() {
                "(none)".to_string()
            } else {
                pm.upstream_models.join(", ")
            }
        );
        let downs: Vec<String> = downstream_map
            .get(&pm.name)
            .into_iter()
            .flat_map(|set| set.iter().cloned())
            .collect();
        println!(
            "  Downstream: {}",
            if downs.is_empty() {
                "(none)".to_string()
            } else {
                downs.join(", ")
            }
        );
        if !pm.external_sources.is_empty() {
            println!("  External: {}", pm.external_sources.join(", "));
        }
        if !pm.output_columns.is_empty() {
            let cols: Vec<String> = pm
                .output_columns
                .iter()
                .map(|c| {
                    format!(
                        "{}: {}",
                        c.name,
                        c.data_type.as_deref().unwrap_or("UNKNOWN")
                    )
                })
                .collect();
            println!("  Columns: {}", cols.join(", "));
        }
        if let Some(lm) = loaded {
            if !lm.def.header.audits.is_empty() {
                let model_audits: Vec<String> =
                    lm.def.header.audits.iter().map(render_audit_expr).collect();
                println!("  Audits: {}", model_audits.join(", "));
            }
        }
        if model_filter.is_some() {
            if let Some(sql) = &pm.expanded_sql {
                println!("  Expanded SQL:\n{sql}");
            }
        }
    }
}

fn cmd_deps(path: &str, source: &str) {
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

fn cmd_check(path: &str, source: &str) {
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

fn storage_target(spec: &StorageSpec) -> StorageTarget {
    match spec {
        StorageSpec::Doris(_) => StorageTarget::DorisInternal,
        StorageSpec::Iceberg(ice) => StorageTarget::Iceberg {
            format_version: iceberg_format_version(&ice.properties),
        },
        StorageSpec::HybridTiered(hyb) => StorageTarget::HybridTiered {
            iceberg_format_version: iceberg_format_version(&hyb.cold.properties),
        },
    }
}

fn iceberg_format_version(props: &[(String, String)]) -> u8 {
    props
        .iter()
        .find(|(k, _)| k == "format-version")
        .and_then(|(_, v)| v.parse::<u8>().ok())
        .unwrap_or(2)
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

fn fnv1a_64_hex(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}
