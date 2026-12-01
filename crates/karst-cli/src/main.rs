use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::Path;
use std::process;

use karst_core::{
    build_dag, build_dry_run_plan, build_project_lineage, expand_query, load_project,
    render_plan_sql, trace_column_lineage, validate_project, MacroContext,
};
use karst_semantics::{
    classify_hint, extract_file_dependencies, parse_data_type, validate_type_for_storage,
    HintClass, StorageTarget,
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
           karst plan    <project_dir> [--env <env>] [--start <ts>] [--end <ts>] [--json]\n  \
           karst lineage <project_dir> <model>.<column>\n  \
           karst render  <project_dir> [--env <env>] [--cutoff <ts>]"
    );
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
        }
        Err(errs) => {
            for e in errs {
                eprintln!("plan error: {e}");
            }
            process::exit(1);
        }
    }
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
