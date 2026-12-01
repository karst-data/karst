use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::Path;
use std::process;
use std::time::{SystemTime, UNIX_EPOCH};

use karst_adapter_doris::{detect_doris_drift_from_ddl, DriftStatus};
use karst_catalog_gravitino::{GravitinoClient, HttpAuth};
use karst_core::{
    build_dag, build_dry_run_plan, build_project_lineage, expand_query, load_project,
    render_catalog_toml, render_plan_sql, trace_column_lineage, validate_project, MacroContext,
    PlannedModel,
};
use karst_semantics::{
    classify_hint, classify_model_diff, extract_file_dependencies, parse_data_type,
    validate_type_for_storage, ColumnMeta, DataType, HintClass, ModelSnapshotSummary,
    StorageTarget,
};
use karst_state::{
    parse_utc_timestamp, EnvBindingRecord, PlanRecord, SnapshotRecord, SqliteStateStore,
    StateStore, TimeInterval,
};
use karst_syntax::ast::{
    Expr, FileItem, Hint, ModelDef, Query, SetExpr, Statement, StorageSpec, TableWithJoins,
};
use karst_syntax::{format_sql, normalize_file, parse_file, Diagnostic, Severity};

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
    if subcmd == "catalog-sync" {
        cmd_catalog_sync(&args[1..]);
        return;
    }

    let Some(path) = args.get(1) else {
        eprintln!("error: missing path argument for `{subcmd}`");
        print_usage();
        process::exit(2);
    };

    match subcmd {
        "dag" => {
            cmd_dag(Path::new(path));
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
        "lineage" => {
            let Some(target) = args.get(2) else {
                eprintln!("error: `lineage` requires `<model>.<column>`");
                print_usage();
                process::exit(2);
            };
            cmd_lineage(Path::new(path), target);
            return;
        }
        "render" => {
            cmd_render(Path::new(path), &args[2..]);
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
        "fmt" => cmd_fmt(path, &source),
        "deps" => cmd_deps(path, &source),
        "check" => cmd_check(path, &source),
        other => {
            eprintln!("error: unknown subcommand `{other}`");
            print_usage();
            process::exit(2);
        }
    }
}

fn print_usage() {
    eprintln!(
        "karst — Doris 4.x + Gravitino Iceberg SQL compiler & transformation CLI\n\n\
         USAGE:\n  \
           karst parse   <file>\n  \
           karst fmt     <file>\n  \
           karst deps    <file>\n  \
           karst check   <file>\n  \
           karst dag     <project_dir>\n  \
           karst plan    <project_dir> [--env <env>] [--state <db>] [--start <ts>] [--end <ts>] [--json]\n  \
           karst apply   <project_dir> [--env <env>] --state <db> [--start <ts>] [--end <ts>] --dry-run\n  \
           karst status  --state <db> [--env <env>]\n  \
           karst lineage      <project_dir> <model>.<column>\n  \
           karst render       <project_dir> [--env <env>] [--cutoff <ts>]\n  \
           karst catalog-sync --gravitino <url> --metalake <ml> --catalog <cat> --schema <sch> [--iceberg <url>] [--iceberg-prefix <pfx>] [--user <u>] [--token <t>] [--out <catalog.toml>]\n  \
           karst drift        <project_dir> --model <name> --live-ddl <sql_file>"
    );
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

    let (Some(url), Some(ml), Some(cat), Some(sch)) = (gravitino_url, metalake, catalog, schema)
    else {
        eprintln!(
            "error: `catalog-sync` requires --gravitino, --metalake, --catalog, and --schema"
        );
        process::exit(2);
    };

    let auth = match (token, user) {
        (Some(t), _) => HttpAuth::Bearer(t),
        (None, Some(u)) => HttpAuth::Simple(u),
        (None, None) => HttpAuth::None,
    };

    let client = GravitinoClient::new(url, auth);
    let snapshot = client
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

    let rendered = render_catalog_toml(&snapshot);
    match out_path {
        Some(path) => {
            fs::write(&path, rendered).unwrap_or_else(|e| {
                eprintln!("error writing `{path}`: {e}");
                process::exit(1);
            });
            println!(
                "Wrote {} table(s) from `{ml}.{cat}.{sch}` to {path}",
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

    let mut i = 0;
    while i < flags.len() {
        match flags[i].as_str() {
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

    let (Some(model_name), Some(ddl_file)) = (model_query, live_ddl_path) else {
        eprintln!("error: `drift` requires `--model <name>` and `--live-ddl <sql_file>`");
        process::exit(2);
    };

    let live_ddl = fs::read_to_string(&ddl_file).unwrap_or_else(|e| {
        eprintln!("error reading `{ddl_file}`: {e}");
        process::exit(1);
    });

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

    let report = detect_doris_drift_from_ddl(&fqn, &doris_spec, &planned_cols, &live_ddl)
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
    let mut cutoff = "2026-10-31 00:00:00".to_string();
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
            "--cutoff" => {
                if let Some(v) = flags.get(i + 1) {
                    cutoff = v.clone();
                    i += 2;
                } else {
                    eprintln!("error: `--cutoff` requires a value");
                    process::exit(2);
                }
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }

    let ctx = MacroContext::default_for_env(&env_name, "");
    let plan = match build_dry_run_plan(&project, &env_name, &ctx) {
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

fn cmd_lineage(root: &Path, target: &str) {
    let Some((raw_model, col_name)) = target.rsplit_once('.') else {
        eprintln!("error: expected `<model>.<column>`, got `{target}`");
        process::exit(2);
    };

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
    let matches: Vec<_> = lineage
        .models
        .keys()
        .filter(|k| {
            let fqn = k.display_fqn();
            fqn == needle || fqn.ends_with(&format!(".{needle}"))
        })
        .collect();

    let model_ref = match matches.as_slice() {
        [single] => (*single).clone(),
        [] => {
            eprintln!("error: model `{raw_model}` not found in project");
            process::exit(1);
        }
        many => {
            let names: Vec<_> = many.iter().map(|m| m.display_fqn()).collect();
            eprintln!(
                "error: model `{raw_model}` is ambiguous: {}",
                names.join(", ")
            );
            process::exit(1);
        }
    };

    let model_lin = &lineage.models[&model_ref];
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

    let ty_str = bound_col
        .data_type
        .as_ref()
        .map_or_else(|| "UNKNOWN".to_string(), |d| d.display_sql());
    println!(
        "Lineage for {}.{} ({ty_str}, {}):",
        model_ref.display_fqn(),
        bound_col.name,
        bound_col.transform.as_str()
    );

    let hops = trace_column_lineage(&lineage, &model_ref, col_name);
    if hops.is_empty() {
        println!("  (no upstream column origins)");
    } else {
        for hop in hops {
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

fn cmd_dag(root: &Path) {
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

    let val_errors = validate_project(&project);
    for e in &val_errors {
        eprintln!("validation error: {e}");
    }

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

    if !val_errors.is_empty() {
        process::exit(1);
    }
}

fn cmd_plan(root: &Path, flags: &[String]) {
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
    let mut json_output = false;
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

    match build_dry_run_plan(&project, &env_name, &ctx) {
        Ok(plan) => {
            if json_output {
                println!("{}", plan.to_json());
            } else {
                print!("{}", plan.render_summary());
            }
            if let Some(db_path) = state_path {
                let store = SqliteStateStore::open(Path::new(&db_path)).unwrap_or_else(|e| {
                    eprintln!("state error: {e}");
                    process::exit(1);
                });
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
    let mut dry_run = false;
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

    if !dry_run {
        eprintln!("error: live Doris execution is Phase 2B; pass `--dry-run` to persist plan/intervals/bindings to SQLite StateStore");
        process::exit(2);
    }

    let Some(db_path) = state_path else {
        eprintln!("error: `apply` requires `--state <db_path>`");
        process::exit(2);
    };

    let plan = match build_dry_run_plan(&project, &env_name, &ctx) {
        Ok(p) => p,
        Err(errs) => {
            for e in errs {
                eprintln!("plan error: {e}");
            }
            process::exit(1);
        }
    };

    let start_epoch = parse_utc_timestamp(&ctx.start_ts).unwrap_or_else(|e| {
        eprintln!("timestamp error: {e}");
        process::exit(1);
    });
    let end_epoch = parse_utc_timestamp(&ctx.end_ts).unwrap_or_else(|e| {
        eprintln!("timestamp error: {e}");
        process::exit(1);
    });
    let batch_iv = TimeInterval::new(start_epoch, end_epoch).unwrap_or_else(|| {
        eprintln!("error: `--start` must be strictly before `--end`");
        process::exit(2);
    });

    let store = SqliteStateStore::open(Path::new(&db_path)).unwrap_or_else(|e| {
        eprintln!("state error: {e}");
        process::exit(1);
    });
    let now_ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);

    let expected_epoch = store
        .get_environment(&env_name)
        .unwrap_or_else(|e| {
            eprintln!("state error: {e}");
            process::exit(1);
        })
        .map_or(0, |e| e.env_epoch);

    let mut bindings = Vec::with_capacity(plan.models.len());
    for m in &plan.models {
        let storage_kind = m
            .physical_targets
            .first()
            .map_or("view", |p| p.storage_kind.as_str())
            .to_string();
        let targets_str = m
            .physical_targets
            .iter()
            .map(|p| format!("{}:{}:{}", p.tier, p.storage_kind, p.table_fqn))
            .collect::<Vec<_>>()
            .join(",");

        let snap = SnapshotRecord {
            snapshot_id: m.fingerprints.snapshot_id.clone(),
            model_name: m.name.clone(),
            data_hash: m.fingerprints.data_hash.clone(),
            physical_hash: m.fingerprints.physical_hash.clone(),
            meta_hash: m.fingerprints.meta_hash.clone(),
            storage_kind,
            physical_targets_json: targets_str,
            schema_json: serialize_schema_tsv(m),
            upstream_ids_json: m.upstream_models.join(","),
            created_at: now_ts,
        };
        store.put_snapshot(&snap).unwrap_or_else(|e| {
            eprintln!("state error: {e}");
            process::exit(1);
        });

        let has_cold = m.physical_targets.iter().any(|p| p.tier == "cold");
        if has_cold {
            store
                .record_intervals(
                    &m.fingerprints.snapshot_id,
                    "hot",
                    &[batch_iv],
                    &plan.plan_id,
                    now_ts,
                )
                .unwrap_or_else(|e| {
                    eprintln!("state error: {e}");
                    process::exit(1);
                });
            store
                .record_intervals(
                    &m.fingerprints.snapshot_id,
                    "cold",
                    &[batch_iv],
                    &plan.plan_id,
                    now_ts,
                )
                .unwrap_or_else(|e| {
                    eprintln!("state error: {e}");
                    process::exit(1);
                });
        } else {
            store
                .record_intervals(
                    &m.fingerprints.snapshot_id,
                    "primary",
                    &[batch_iv],
                    &plan.plan_id,
                    now_ts,
                )
                .unwrap_or_else(|e| {
                    eprintln!("state error: {e}");
                    process::exit(1);
                });
        }

        bindings.push(EnvBindingRecord {
            env_name: env_name.clone(),
            model_name: m.name.clone(),
            snapshot_id: m.fingerprints.snapshot_id.clone(),
            virtual_ref: format!("{env_name}.{}", m.name),
            view_cutoff_ts: if has_cold { Some(end_epoch) } else { None },
        });
    }

    store
        .record_plan(&PlanRecord {
            plan_id: plan.plan_id.clone(),
            env_name: env_name.clone(),
            base_env_epoch: expected_epoch,
            status: "planned".to_string(),
            plan_json: plan.to_json(),
            catalog_snapshot_json: "{}".to_string(),
            temporal_workflow_id: None,
            created_at: now_ts,
            completed_at: None,
        })
        .unwrap_or_else(|e| {
            eprintln!("state error: {e}");
            process::exit(1);
        });

    let new_epoch = store
        .promote_environment(
            &env_name,
            expected_epoch,
            &plan.plan_id,
            &bindings,
            None,
            now_ts,
        )
        .unwrap_or_else(|e| {
            eprintln!("promote error: {e}");
            process::exit(1);
        });

    println!(
        "Applied plan {} to `{env_name}` (dry-run): env_epoch={new_epoch}, models={}, interval={batch_iv}",
        plan.plan_id,
        bindings.len()
    );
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
        eprintln!("error: `status` requires `--state <db_path>`");
        process::exit(2);
    };

    let store = SqliteStateStore::open(Path::new(&db_path)).unwrap_or_else(|e| {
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

fn serialize_schema_tsv(m: &PlannedModel) -> String {
    m.output_columns
        .iter()
        .map(|c| {
            format!(
                "{}|{}|{}",
                c.name,
                c.data_type.as_deref().unwrap_or("STRING"),
                c.nullable
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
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

fn cmd_fmt(path: &str, source: &str) {
    let formatted = format_sql(source);
    let has_errors = report_diagnostics(path, source, &formatted.diagnostics);
    print!("{}", formatted.value);
    if has_errors {
        process::exit(1);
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
