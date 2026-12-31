use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process;

use karst_catalog_gravitino::JsonValue;
use karst_core::{
    auto_detect_tenant_schema_pattern, build_catalog_graph, build_dag, build_dry_run_plan,
    build_dry_run_plan_with_options, build_project_lineage, expand_query,
    expand_query_with_plugins, export_openlineage_json, is_lint_diagnostic_ignored,
    lint_file_doris_policy, lint_model_doris_policy, load_project_with_vars,
    load_upstream_manifest_file, matches_file_glob, parse_karst_toml, parse_lint_rule_ignore,
    trace_column_lineage, trace_downstream_column_lineage, validate_bound_output_types,
    validate_project, DorisPolicyConfig, ExternalMacroEvaluator, LineageHop, LintRuleIgnore,
    MacroContext, PlanOptions, PlanStep, PlannedModel,
};
use karst_exec::{compile_audit_sql, load_project_tests_with_vars, render_model_test_sql};
use karst_semantics::{CanonicalTableRef, CatalogProvider};
use karst_syntax::ast::{
    Expr, FileItem, JoinConstraint, ModelDef, ModelKind, Query, SelectItem, SetExpr, Statement,
    StorageSpec, TableFactor,
};
use karst_syntax::lexer::tokenize;
use karst_syntax::token::TokenKind;
use karst_syntax::{format_sql, interpolate_template_vars, parse_file, Severity};

use crate::common::*;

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

pub(crate) fn cmd_lineage(root: &Path, target: &str, flags: &[String]) {
    let Some((raw_model, col_name)) = target.rsplit_once('.') else {
        eprintln!("error: expected `<model>.<column>`, got `{target}`");
        process::exit(2);
    };

    let mut want_upstream = false;
    let mut want_downstream = false;
    let mut json_output = false;
    let mut env_override: Option<String> = None;
    let mut vars: BTreeMap<String, String> = BTreeMap::new();
    let mut i = 0;
    while i < flags.len() {
        match flags[i].as_str() {
            "--upstream" => {
                want_upstream = true;
                i += 1;
            }
            "--downstream" => {
                want_downstream = true;
                i += 1;
            }
            "--both" => {
                want_upstream = true;
                want_downstream = true;
                i += 1;
            }
            "--json" => {
                json_output = true;
                i += 1;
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
            "--var" => {
                if let Some(pair) = flags.get(i + 1) {
                    parse_var_arg(pair, &mut vars);
                    i += 2;
                } else {
                    eprintln!("error: `--var` requires `KEY=VAL`");
                    process::exit(2);
                }
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }
    if !want_upstream && !want_downstream {
        want_upstream = true;
    }

    let project = match load_project_with_vars(root, env_override.as_deref(), &vars) {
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

pub(crate) fn cmd_init(root: &Path) {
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

pub(crate) fn cmd_dag(root: &Path, flags: &[String]) {
    let mut dot_output = false;
    let mut json_output = false;
    let mut selectors: Vec<String> = Vec::new();
    let mut env_override: Option<String> = None;
    let mut vars: BTreeMap<String, String> = BTreeMap::new();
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
            "--env" => {
                if let Some(v) = flags.get(i + 1) {
                    env_override = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--env` requires a value");
                    process::exit(2);
                }
            }
            "--var" => {
                if let Some(pair) = flags.get(i + 1) {
                    parse_var_arg(pair, &mut vars);
                    i += 2;
                } else {
                    eprintln!("error: `--var` requires `KEY=VAL`");
                    process::exit(2);
                }
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }

    let project = match load_project_with_vars(root, env_override.as_deref(), &vars) {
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

pub(crate) fn cmd_docs(root: &Path, flags: &[String]) {
    let mut format = "md".to_string();
    let mut out_path: Option<String> = None;
    let mut selectors: Vec<String> = Vec::new();
    let mut env_override: Option<String> = None;
    let mut vars: BTreeMap<String, String> = BTreeMap::new();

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
            "--env" => {
                if let Some(v) = flags.get(i + 1) {
                    env_override = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--env` requires a value");
                    process::exit(2);
                }
            }
            "--var" => {
                if let Some(pair) = flags.get(i + 1) {
                    parse_var_arg(pair, &mut vars);
                    i += 2;
                } else {
                    eprintln!("error: `--var` requires `KEY=VAL`");
                    process::exit(2);
                }
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }

    let project = match load_project_with_vars(root, env_override.as_deref(), &vars) {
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

pub(crate) fn cmd_validate(root: &Path, flags: &[String]) {
    let mut env_override: Option<String> = None;
    let mut vars: BTreeMap<String, String> = BTreeMap::new();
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
            "--var" => {
                if let Some(pair) = flags.get(i + 1) {
                    parse_var_arg(pair, &mut vars);
                    i += 2;
                } else {
                    eprintln!("error: `--var` requires `KEY=VAL`");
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

    let mut project = match load_project_with_vars(root, env_override.as_deref(), &vars) {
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

pub(crate) fn cmd_inspect(project_dir: &Path, flags: &[String]) {
    let mut model_filter: Option<String> = None;
    let mut env_override: Option<String> = None;
    let mut vars: BTreeMap<String, String> = BTreeMap::new();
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
            "--var" => {
                if let Some(pair) = flags.get(i + 1) {
                    parse_var_arg(pair, &mut vars);
                    i += 2;
                } else {
                    eprintln!("error: `--var` requires `KEY=VAL`");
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

    let project = match load_project_with_vars(project_dir, env_override.as_deref(), &vars) {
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

fn check_stage_json(ok: bool, count: usize, errs: &[String], skipped: Option<bool>) -> JsonValue {
    let mut obj = BTreeMap::new();
    obj.insert("ok".to_string(), JsonValue::Bool(ok));
    obj.insert(
        "count".to_string(),
        JsonValue::Int(i64::try_from(count).unwrap_or(i64::MAX)),
    );
    if let Some(sk) = skipped {
        obj.insert("skipped".to_string(), JsonValue::Bool(sk));
    }
    obj.insert(
        "errors".to_string(),
        JsonValue::Array(errs.iter().cloned().map(JsonValue::String).collect()),
    );
    JsonValue::Object(obj)
}

#[allow(clippy::too_many_lines)]
pub(crate) fn cmd_ci_check(root: &Path, flags: &[String]) {
    let mut env_override: Option<String> = None;
    let mut vars: BTreeMap<String, String> = BTreeMap::new();
    let mut plugin_paths: Vec<String> = Vec::new();
    let mut check_fmt = false;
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
            "--var" => {
                if let Some(pair) = flags.get(i + 1) {
                    parse_var_arg(pair, &mut vars);
                    i += 2;
                } else {
                    eprintln!("error: `--var` requires `KEY=VAL`");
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
            "--check-fmt" => {
                check_fmt = true;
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

    let mut val_errors: Vec<String> = Vec::new();
    let mut test_errors: Vec<String> = Vec::new();
    let mut audit_errors: Vec<String> = Vec::new();
    let mut fmt_errors: Vec<String> = Vec::new();
    let mut warnings: Vec<String> = Vec::new();

    let mut project = match load_project_with_vars(root, env_override.as_deref(), &vars) {
        Ok(p) => p,
        Err(errs) => {
            let proj_label = root
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("project");
            let env_label = env_override.as_deref().unwrap_or("dev");
            val_errors.extend(errs);
            if json_output {
                let mut checks = BTreeMap::new();
                checks.insert(
                    "validate".to_string(),
                    check_stage_json(false, 0, &val_errors, None),
                );
                checks.insert(
                    "test_render".to_string(),
                    check_stage_json(false, 0, &[], None),
                );
                checks.insert(
                    "audit_render".to_string(),
                    check_stage_json(false, 0, &[], None),
                );
                checks.insert(
                    "fmt".to_string(),
                    check_stage_json(!check_fmt, 0, &[], Some(!check_fmt)),
                );
                let mut root_obj = BTreeMap::new();
                root_obj.insert(
                    "project".to_string(),
                    JsonValue::String(proj_label.to_string()),
                );
                root_obj.insert("env".to_string(), JsonValue::String(env_label.to_string()));
                root_obj.insert("passed".to_string(), JsonValue::Bool(false));
                root_obj.insert("checks".to_string(), JsonValue::Object(checks));
                root_obj.insert("warnings".to_string(), JsonValue::Array(Vec::new()));
                root_obj.insert(
                    "errors".to_string(),
                    JsonValue::Array(val_errors.iter().cloned().map(JsonValue::String).collect()),
                );
                println!("{}", JsonValue::Object(root_obj).to_json_string());
            } else {
                println!("CI Check FAILED: project `{proj_label}` (env={env_label})");
                println!("  [FAIL] validate (failed to load project)");
                for e in &val_errors {
                    eprintln!("  error: {e}");
                }
            }
            process::exit(1);
        }
    };

    let env_name = env_override.unwrap_or_else(|| project.config.default_env.clone());
    let plugin_set = load_plugin_set(&plugin_paths, &mut project, &env_name);
    let plugin_eval = plugin_set
        .as_ref()
        .map(|s| s as &dyn ExternalMacroEvaluator);

    // 1. Validate project (DAG, macro expansion, lineage, types, model rules, optional plugins)
    let models_count = project.models.len();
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
                        Err(errs) => val_errors.extend(errs),
                    }
                }
            }
            let lineage = build_project_lineage(&project, &dag, &expanded_queries);
            for (model_ref, mod_lin) in &lineage.models {
                for w in &mod_lin.warnings {
                    warnings.push(format!("{}: {w}", model_ref.display_fqn()));
                }
            }
            val_errors.extend(validate_bound_output_types(&project, &lineage));
        }
        Err(errs) => val_errors.extend(errs),
    }
    val_errors.extend(validate_project(&project));

    // Build plan once for plugin linting + audit SQL compilation
    let plan_ctx = MacroContext::default_for_env(&env_name, "");
    let compiled_plan = build_dry_run_plan_with_options(
        &project,
        &env_name,
        &plan_ctx,
        plugin_eval,
        &PlanOptions::default(),
    );
    if let Some(ref set) = plugin_set {
        match &compiled_plan {
            Ok(plan) => match set.lint_all(plan) {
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
                            val_errors.push(msg);
                        } else {
                            warnings.push(msg);
                        }
                    }
                }
                Err(e) => val_errors.push(format!("plugin lint error: {e}")),
            },
            Err(errs) => val_errors.extend(errs.iter().cloned()),
        }
    }

    // 2. Render unit tests
    let mut tests_count = 0usize;
    match load_project_tests_with_vars(root, &project.effective_vars) {
        Ok(specs) => {
            tests_count = specs.len();
            for spec in &specs {
                if let Err(e) = render_model_test_sql(&project, spec) {
                    test_errors.push(format!("test `{}` ({}): {e}", spec.name, spec.model));
                }
            }
        }
        Err(errs) => test_errors.extend(errs),
    }

    // 3. Compile audit SQL checks
    let mut audits_count = 0usize;
    match &compiled_plan {
        Ok(plan) => {
            let target_by_model: BTreeMap<&str, &str> = plan
                .models
                .iter()
                .filter_map(|pm| {
                    pm.physical_targets
                        .first()
                        .map(|pt| (pm.name.as_str(), pt.table_fqn.as_str()))
                })
                .collect();
            for step in &plan.steps {
                if let PlanStep::RunAudit {
                    model, audit_expr, ..
                } = step
                {
                    audits_count += 1;
                    let target_table = target_by_model
                        .get(model.as_str())
                        .copied()
                        .unwrap_or(model.as_str());
                    if let Err(e) = compile_audit_sql(target_table, audit_expr, &project.audits) {
                        audit_errors.push(format!("audit `{model}` ({audit_expr}): {e}"));
                    }
                }
            }
        }
        Err(errs) => audit_errors.extend(errs.iter().cloned()),
    }

    // 4. Optional formatting check across models/macros/audits
    let mut fmt_count = 0usize;
    if check_fmt {
        let mut files = Vec::new();
        for rel in [
            &project.config.models_dir,
            &project.config.macros_dir,
            &project.config.audits_dir,
        ] {
            let dir = root.join(rel);
            if dir.exists() {
                collect_sql_files_recursive(&dir, &mut files);
            }
        }
        files.sort();
        files.dedup();
        fmt_count = files.len();
        for file in &files {
            let rel_disp = file
                .strip_prefix(root)
                .unwrap_or(file)
                .display()
                .to_string();
            match fs::read_to_string(file) {
                Ok(src) => {
                    let formatted = format_sql(&src);
                    if formatted
                        .diagnostics
                        .iter()
                        .any(|d| d.severity == Severity::Error)
                    {
                        fmt_errors.push(format!("{rel_disp}: parse error during format check"));
                    } else if formatted.value != src {
                        fmt_errors.push(format!("{rel_disp}: needs formatting"));
                    }
                }
                Err(e) => fmt_errors.push(format!("{rel_disp}: {e}")),
            }
        }
    }

    let mut all_errors = Vec::new();
    all_errors.extend(val_errors.iter().cloned());
    all_errors.extend(test_errors.iter().cloned());
    all_errors.extend(audit_errors.iter().cloned());
    all_errors.extend(fmt_errors.iter().cloned());
    let passed = all_errors.is_empty();

    if json_output {
        let mut checks = BTreeMap::new();
        checks.insert(
            "validate".to_string(),
            check_stage_json(val_errors.is_empty(), models_count, &val_errors, None),
        );
        checks.insert(
            "test_render".to_string(),
            check_stage_json(test_errors.is_empty(), tests_count, &test_errors, None),
        );
        checks.insert(
            "audit_render".to_string(),
            check_stage_json(audit_errors.is_empty(), audits_count, &audit_errors, None),
        );
        checks.insert(
            "fmt".to_string(),
            check_stage_json(
                !check_fmt || fmt_errors.is_empty(),
                fmt_count,
                &fmt_errors,
                Some(!check_fmt),
            ),
        );

        let mut root_obj = BTreeMap::new();
        root_obj.insert(
            "project".to_string(),
            JsonValue::String(project.config.project_name),
        );
        root_obj.insert("env".to_string(), JsonValue::String(env_name));
        root_obj.insert("passed".to_string(), JsonValue::Bool(passed));
        root_obj.insert("checks".to_string(), JsonValue::Object(checks));
        root_obj.insert(
            "warnings".to_string(),
            JsonValue::Array(warnings.iter().cloned().map(JsonValue::String).collect()),
        );
        root_obj.insert(
            "errors".to_string(),
            JsonValue::Array(all_errors.iter().cloned().map(JsonValue::String).collect()),
        );
        println!("{}", JsonValue::Object(root_obj).to_json_string());
    } else {
        let status_word = if passed { "PASSED" } else { "FAILED" };
        println!(
            "CI Check {status_word}: project `{}` (env={env_name}, warnings={}, errors={})",
            project.config.project_name,
            warnings.len(),
            all_errors.len(),
        );
        let mark = |ok: bool| if ok { "PASS" } else { "FAIL" };
        println!(
            "  [{}] validate ({models_count} model(s))",
            mark(val_errors.is_empty())
        );
        println!(
            "  [{}] test_render ({tests_count} test(s))",
            mark(test_errors.is_empty())
        );
        println!(
            "  [{}] audit_render ({audits_count} audit(s))",
            mark(audit_errors.is_empty())
        );
        if check_fmt {
            println!(
                "  [{}] fmt ({fmt_count} file(s))",
                mark(fmt_errors.is_empty())
            );
        } else {
            println!("  [SKIP] fmt (pass --check-fmt to enable)");
        }
        for w in &warnings {
            println!("  warning: {w}");
        }
        for e in &all_errors {
            eprintln!("  error: {e}");
        }
    }

    if !passed {
        process::exit(1);
    }
}

fn canonical_path_lossy(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn impact_audit_expr_matches(expr: &Expr, audit_name: &str) -> bool {
    match expr {
        Expr::Function { name, .. } => name
            .parts
            .last()
            .is_some_and(|p| p.value.eq_ignore_ascii_case(audit_name)),
        Expr::Ident(id) => id.value.eq_ignore_ascii_case(audit_name),
        Expr::CompoundIdent(parts) => parts
            .last()
            .is_some_and(|p| p.value.eq_ignore_ascii_case(audit_name)),
        _ => false,
    }
}

fn model_matches_needle(m: &karst_core::LoadedModel, needle_lower: &str) -> bool {
    let fqn_lower = m.canonical_name.display_fqn().to_ascii_lowercase();
    let decl_lower = m.def.header.name.display_name().to_ascii_lowercase();
    fqn_lower == needle_lower
        || decl_lower == needle_lower
        || fqn_lower.ends_with(&format!(".{needle_lower}"))
}

#[allow(clippy::too_many_lines)]
pub(crate) fn cmd_impact(root: &Path, flags: &[String]) {
    let mut changed_inputs: Vec<String> = Vec::new();
    let mut env_override: Option<String> = None;
    let mut vars: BTreeMap<String, String> = BTreeMap::new();
    let mut json_output = false;

    let mut i = 0;
    while i < flags.len() {
        match flags[i].as_str() {
            "--changed" => {
                if let Some(v) = flags.get(i + 1) {
                    for part in v.split(',') {
                        let trimmed = part.trim();
                        if !trimmed.is_empty() {
                            changed_inputs.push(trimmed.to_string());
                        }
                    }
                    i += 2;
                } else {
                    eprintln!("error: `--changed` requires a file path or model name");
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
            "--var" => {
                if let Some(pair) = flags.get(i + 1) {
                    parse_var_arg(pair, &mut vars);
                    i += 2;
                } else {
                    eprintln!("error: `--var` requires `KEY=VAL`");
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

    if changed_inputs.is_empty() {
        eprintln!("error: `impact` requires at least one `--changed <path_or_model>`");
        process::exit(2);
    }

    let project = match load_project_with_vars(root, env_override.as_deref(), &vars) {
        Ok(p) => p,
        Err(errs) => {
            for e in errs {
                eprintln!("{e}");
            }
            process::exit(1);
        }
    };
    let env_name = env_override.unwrap_or_else(|| project.config.default_env.clone());
    let dag = match build_dag(&project) {
        Ok(d) => d,
        Err(errs) => {
            for e in errs {
                eprintln!("dag error: {e}");
            }
            process::exit(1);
        }
    };

    let mut direct_set: BTreeSet<CanonicalTableRef> = BTreeSet::new();
    let mut reasons: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut record_direct = |cn: &CanonicalTableRef, reason: String| {
        direct_set.insert(cn.clone());
        let list = reasons.entry(cn.display_fqn()).or_default();
        if !list.contains(&reason) {
            list.push(reason);
        }
    };

    for raw in &changed_inputs {
        let cand_direct = Path::new(raw);
        let cand_rel = root.join(raw);
        let file_cand = if cand_direct.exists() {
            Some(cand_direct.to_path_buf())
        } else if cand_rel.exists() {
            Some(cand_rel)
        } else {
            None
        };

        let mut recognized = false;
        if let Some(ref fpath) = file_cand {
            let canon_fpath = canonical_path_lossy(fpath);
            for m in &project.models {
                if canonical_path_lossy(&m.path) == canon_fpath {
                    recognized = true;
                    record_direct(&m.canonical_name, format!("model file `{raw}`"));
                }
                if matches!(m.def.header.kind, ModelKind::Seed) {
                    if let Some((_, Expr::String(seed_rel))) = m
                        .def
                        .header
                        .raw_props
                        .iter()
                        .find(|(k, _)| k.value.eq_ignore_ascii_case("path"))
                    {
                        if canonical_path_lossy(&root.join(seed_rel)) == canon_fpath {
                            recognized = true;
                            record_direct(&m.canonical_name, format!("seed file `{raw}`"));
                        }
                    }
                }
            }
            if fpath.extension().is_some_and(|e| e == "sql") {
                if let Ok(src) = fs::read_to_string(fpath) {
                    for item in parse_file(&src).value {
                        match item {
                            FileItem::Macro(mac) => {
                                recognized = true;
                                let macro_name = &mac.name.value;
                                for m in &project.models {
                                    let uses_macro =
                                        tokenize(&m.source).tokens.into_iter().any(|tok| match tok
                                            .kind
                                        {
                                            TokenKind::MacroIdent(n) => {
                                                n.eq_ignore_ascii_case(macro_name)
                                            }
                                            _ => false,
                                        });
                                    if uses_macro {
                                        record_direct(
                                            &m.canonical_name,
                                            format!("macro `@{macro_name}` ({raw})"),
                                        );
                                    }
                                }
                            }
                            FileItem::Audit(aud) => {
                                recognized = true;
                                let audit_name = &aud.name.value;
                                for m in &project.models {
                                    if m.def
                                        .header
                                        .audits
                                        .iter()
                                        .any(|e| impact_audit_expr_matches(e, audit_name))
                                    {
                                        record_direct(
                                            &m.canonical_name,
                                            format!("audit `{audit_name}` ({raw})"),
                                        );
                                    }
                                }
                            }
                            FileItem::Model(_) | FileItem::Statement(_) | FileItem::Error(_) => {}
                        }
                    }
                }
            }
        }

        if !recognized {
            let needle_lower = raw.to_ascii_lowercase();
            let mut matched_model = false;
            for m in &project.models {
                if model_matches_needle(m, &needle_lower) {
                    matched_model = true;
                    record_direct(&m.canonical_name, format!("model `{raw}`"));
                }
            }
            if !matched_model {
                eprintln!(
                    "error: `--changed` target `{raw}` did not match any model, macro, audit, or seed in `{}`",
                    root.display()
                );
                process::exit(1);
            }
        }
    }

    let mut downstream_edges: BTreeMap<CanonicalTableRef, Vec<CanonicalTableRef>> = BTreeMap::new();
    for (name, node) in &dag.nodes {
        for up in &node.upstream_models {
            downstream_edges
                .entry(up.clone())
                .or_default()
                .push(name.clone());
        }
    }

    let mut all_impacted: BTreeSet<CanonicalTableRef> = direct_set.clone();
    let mut queue: VecDeque<CanonicalTableRef> = direct_set.iter().cloned().collect();
    while let Some(cur) = queue.pop_front() {
        if let Some(children) = downstream_edges.get(&cur) {
            for child in children {
                if all_impacted.insert(child.clone()) {
                    queue.push_back(child.clone());
                }
            }
        }
    }

    let direct_models: Vec<String> = dag
        .topo_order
        .iter()
        .filter(|n| direct_set.contains(*n))
        .map(CanonicalTableRef::display_fqn)
        .collect();
    let downstream_models: Vec<String> = dag
        .topo_order
        .iter()
        .filter(|n| all_impacted.contains(*n) && !direct_set.contains(*n))
        .map(CanonicalTableRef::display_fqn)
        .collect();
    let all_impacted_models: Vec<String> = dag
        .topo_order
        .iter()
        .filter(|n| all_impacted.contains(*n))
        .map(CanonicalTableRef::display_fqn)
        .collect();
    let select_expressions: Vec<String> =
        direct_models.iter().map(|fqn| format!("{fqn}+")).collect();

    let model_by_fqn: BTreeMap<String, &karst_core::LoadedModel> = project
        .models
        .iter()
        .map(|m| (m.canonical_name.display_fqn(), m))
        .collect();
    let mut impacted_audits: Vec<String> = Vec::new();
    for fqn in &all_impacted_models {
        if let Some(m) = model_by_fqn.get(fqn) {
            for a in &m.def.header.audits {
                impacted_audits.push(format!("{fqn} :: {}", render_audit_expr(a)));
            }
        }
    }

    let impacted_set_lower: BTreeSet<String> = all_impacted_models
        .iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();
    let mut impacted_tests: Vec<String> = Vec::new();
    if let Ok(specs) = load_project_tests_with_vars(root, &project.effective_vars) {
        for spec in specs {
            let spec_lower = spec.model.to_ascii_lowercase();
            let hits = impacted_set_lower
                .iter()
                .any(|fqn_lc| *fqn_lc == spec_lower || fqn_lc.ends_with(&format!(".{spec_lower}")));
            if hits {
                impacted_tests.push(spec.name);
            }
        }
    }

    if json_output {
        let mut reasons_obj = BTreeMap::new();
        for (k, vals) in reasons {
            reasons_obj.insert(
                k,
                JsonValue::Array(vals.into_iter().map(JsonValue::String).collect()),
            );
        }
        let mut root_obj = BTreeMap::new();
        root_obj.insert(
            "project".to_string(),
            JsonValue::String(project.config.project_name),
        );
        root_obj.insert("env".to_string(), JsonValue::String(env_name));
        root_obj.insert(
            "changed".to_string(),
            JsonValue::Array(changed_inputs.into_iter().map(JsonValue::String).collect()),
        );
        root_obj.insert(
            "direct_models".to_string(),
            JsonValue::Array(direct_models.into_iter().map(JsonValue::String).collect()),
        );
        root_obj.insert(
            "downstream_models".to_string(),
            JsonValue::Array(
                downstream_models
                    .into_iter()
                    .map(JsonValue::String)
                    .collect(),
            ),
        );
        root_obj.insert(
            "all_impacted_models".to_string(),
            JsonValue::Array(
                all_impacted_models
                    .into_iter()
                    .map(JsonValue::String)
                    .collect(),
            ),
        );
        root_obj.insert("reasons".to_string(), JsonValue::Object(reasons_obj));
        root_obj.insert(
            "impacted_audits".to_string(),
            JsonValue::Array(impacted_audits.into_iter().map(JsonValue::String).collect()),
        );
        root_obj.insert(
            "impacted_tests".to_string(),
            JsonValue::Array(impacted_tests.into_iter().map(JsonValue::String).collect()),
        );
        root_obj.insert(
            "select_expressions".to_string(),
            JsonValue::Array(
                select_expressions
                    .into_iter()
                    .map(JsonValue::String)
                    .collect(),
            ),
        );
        println!("{}", JsonValue::Object(root_obj).to_json_string());
        return;
    }

    println!(
        "Impact Analysis: project `{}` (env={env_name}, total_impacted={})",
        project.config.project_name,
        all_impacted_models.len()
    );
    println!("  Changed: {}", changed_inputs.join(", "));
    println!("  Direct models ({}):", direct_models.len());
    for fqn in &direct_models {
        let rs = reasons.get(fqn).map(|v| v.join("; ")).unwrap_or_default();
        println!("    - {fqn} [{rs}]");
    }
    println!("  Downstream models ({}):", downstream_models.len());
    for fqn in &downstream_models {
        println!("    - {fqn}");
    }
    if !impacted_audits.is_empty() {
        println!("  Impacted audits ({}):", impacted_audits.len());
        for a in &impacted_audits {
            println!("    - {a}");
        }
    }
    if !impacted_tests.is_empty() {
        println!("  Impacted tests ({}):", impacted_tests.len());
        for t in &impacted_tests {
            println!("    - {t}");
        }
    }
    if !select_expressions.is_empty() {
        println!("  Suggested --select: {}", select_expressions.join(" "));
    }
}

struct LintDiagnostic {
    rule: &'static str,
    severity: &'static str,
    file: String,
    model: Option<String>,
    message: String,
}

fn set_expr_has_wildcard(body: &SetExpr) -> bool {
    match body {
        SetExpr::Select(sel) => sel.projection.iter().any(|item| {
            matches!(
                item,
                SelectItem::Wildcard | SelectItem::QualifiedWildcard(_)
            )
        }),
        SetExpr::SetOp { left, right, .. } => {
            set_expr_has_wildcard(left) || set_expr_has_wildcard(right)
        }
        SetExpr::Values(_) => false,
    }
}

fn lint_model_def(
    m: &ModelDef,
    rel_file: &str,
    model_label: &str,
    emit_k001: bool,
    out: &mut Vec<LintDiagnostic>,
) {
    if emit_k001
        && !matches!(m.header.kind, ModelKind::Seed | ModelKind::External)
        && m.query
            .as_ref()
            .is_some_and(|q| set_expr_has_wildcard(&q.body))
    {
        out.push(LintDiagnostic {
            rule: "K001",
            severity: "warning",
            file: rel_file.to_string(),
            model: Some(model_label.to_string()),
            message: format!(
                "no-select-star: model `{model_label}` uses wildcard `*` projection; prefer explicit column list"
            ),
        });
    }

    if matches!(
        m.header.kind,
        ModelKind::Full
            | ModelKind::IncrementalByTimeRange { .. }
            | ModelKind::IncrementalByUniqueKey { .. }
            | ModelKind::ScdType2 { .. }
    ) && m.header.audits.is_empty()
    {
        out.push(LintDiagnostic {
            rule: "K002",
            severity: "warning",
            file: rel_file.to_string(),
            model: Some(model_label.to_string()),
            message: format!(
                "missing-audits: materialized model `{model_label}` defines no `audits (...)`"
            ),
        });
    }

    if !matches!(m.header.kind, ModelKind::View | ModelKind::External) && m.header.storage.is_none()
    {
        out.push(LintDiagnostic {
            rule: "K003",
            severity: "warning",
            file: rel_file.to_string(),
            model: Some(model_label.to_string()),
            message: format!(
                "missing-storage-spec: non-virtual model `{model_label}` has no explicit `storage` clause"
            ),
        });
    }

    if let Some(StorageSpec::Doris(doris)) = &m.header.storage {
        if doris.distributed_by.is_none() {
            out.push(LintDiagnostic {
                rule: "K004",
                severity: "warning",
                file: rel_file.to_string(),
                model: Some(model_label.to_string()),
                message: format!(
                    "missing-doris-buckets: Doris model `{model_label}` omits `distributed_by HASH(...) BUCKETS ...`"
                ),
            });
        }
    }
}

fn find_forbidden_type(type_sql: &str, forbid_types: &BTreeSet<String>) -> Option<String> {
    if forbid_types.is_empty() {
        return None;
    }
    type_sql
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .filter(|tok| !tok.is_empty())
        .find_map(|tok| {
            let lc = tok.to_ascii_lowercase();
            forbid_types.contains(&lc).then_some(lc)
        })
}

fn lint_expr_forbidden_types(
    expr: &Expr,
    forbid_types: &BTreeSet<String>,
    file: &str,
    model: Option<&str>,
    out: &mut Vec<LintDiagnostic>,
) {
    match expr {
        Expr::Cast {
            expr: inner,
            data_type,
            ..
        } => {
            if let Some(ty) = find_forbidden_type(data_type, forbid_types) {
                out.push(LintDiagnostic {
                    rule: "K007",
                    severity: "error",
                    file: file.to_string(),
                    model: model.map(str::to_string),
                    message: format!(
                        "forbidden-type: CAST uses forbidden type `{}` (type `{data_type}`)",
                        ty.to_ascii_uppercase()
                    ),
                });
            }
            lint_expr_forbidden_types(inner, forbid_types, file, model, out);
        }
        Expr::Interval { value, .. }
        | Expr::UnaryOp { expr: value, .. }
        | Expr::IsNull { expr: value, .. }
        | Expr::Extract { expr: value, .. } => {
            lint_expr_forbidden_types(value, forbid_types, file, model, out);
        }
        Expr::MacroCall { args, .. } | Expr::ArrayLit(args) => {
            for a in args {
                lint_expr_forbidden_types(a, forbid_types, file, model, out);
            }
        }
        Expr::BinaryOp { left, right, .. } => {
            lint_expr_forbidden_types(left, forbid_types, file, model, out);
            lint_expr_forbidden_types(right, forbid_types, file, model, out);
        }
        Expr::InList { expr, list, .. } => {
            lint_expr_forbidden_types(expr, forbid_types, file, model, out);
            for item in list {
                lint_expr_forbidden_types(item, forbid_types, file, model, out);
            }
        }
        Expr::InSubquery { expr, subquery, .. } => {
            lint_expr_forbidden_types(expr, forbid_types, file, model, out);
            lint_query_forbidden_types(subquery, forbid_types, file, model, out);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            lint_expr_forbidden_types(expr, forbid_types, file, model, out);
            lint_expr_forbidden_types(low, forbid_types, file, model, out);
            lint_expr_forbidden_types(high, forbid_types, file, model, out);
        }
        Expr::Case {
            operand,
            when_then,
            else_expr,
        } => {
            if let Some(op) = operand {
                lint_expr_forbidden_types(op, forbid_types, file, model, out);
            }
            for (w, t) in when_then {
                lint_expr_forbidden_types(w, forbid_types, file, model, out);
                lint_expr_forbidden_types(t, forbid_types, file, model, out);
            }
            if let Some(el) = else_expr {
                lint_expr_forbidden_types(el, forbid_types, file, model, out);
            }
        }
        Expr::Function {
            args, filter, over, ..
        } => {
            for a in args {
                lint_expr_forbidden_types(a, forbid_types, file, model, out);
            }
            if let Some(pred) = filter {
                lint_expr_forbidden_types(pred, forbid_types, file, model, out);
            }
            if let Some(w) = over {
                for p in &w.partition_by {
                    lint_expr_forbidden_types(p, forbid_types, file, model, out);
                }
                for o in &w.order_by {
                    lint_expr_forbidden_types(&o.expr, forbid_types, file, model, out);
                }
            }
        }
        Expr::Lambda { body, .. } => {
            lint_expr_forbidden_types(body, forbid_types, file, model, out);
        }
        Expr::Subscript { expr, index } => {
            lint_expr_forbidden_types(expr, forbid_types, file, model, out);
            lint_expr_forbidden_types(index, forbid_types, file, model, out);
        }
        Expr::Subquery(q) | Expr::Exists { subquery: q, .. } => {
            lint_query_forbidden_types(q, forbid_types, file, model, out);
        }
        Expr::Rollup(exprs) | Expr::Cube(exprs) => {
            for e in exprs {
                lint_expr_forbidden_types(e, forbid_types, file, model, out);
            }
        }
        Expr::GroupingSets(groups) => {
            for g in groups {
                for e in g {
                    lint_expr_forbidden_types(e, forbid_types, file, model, out);
                }
            }
        }
        Expr::Ident(_)
        | Expr::CompoundIdent(_)
        | Expr::Number(_)
        | Expr::String(_)
        | Expr::Bool(_)
        | Expr::Null
        | Expr::MacroVar(_)
        | Expr::Error(_) => {}
    }
}

fn lint_table_factor_forbidden_types(
    tf: &TableFactor,
    forbid_types: &BTreeSet<String>,
    file: &str,
    model: Option<&str>,
    out: &mut Vec<LintDiagnostic>,
) {
    if let TableFactor::Derived { subquery, .. } = tf {
        lint_query_forbidden_types(subquery, forbid_types, file, model, out);
    }
}

fn lint_set_expr_forbidden_types(
    body: &SetExpr,
    forbid_types: &BTreeSet<String>,
    file: &str,
    model: Option<&str>,
    out: &mut Vec<LintDiagnostic>,
) {
    match body {
        SetExpr::Select(sel) => {
            for item in &sel.projection {
                if let SelectItem::Expr { expr, .. } = item {
                    lint_expr_forbidden_types(expr, forbid_types, file, model, out);
                }
            }
            for twj in &sel.from {
                lint_table_factor_forbidden_types(&twj.relation, forbid_types, file, model, out);
                for lv in &twj.lateral_views {
                    lint_expr_forbidden_types(&lv.function, forbid_types, file, model, out);
                }
                for j in &twj.joins {
                    lint_table_factor_forbidden_types(&j.relation, forbid_types, file, model, out);
                    if let Some(JoinConstraint::On(e)) = &j.constraint {
                        lint_expr_forbidden_types(e, forbid_types, file, model, out);
                    }
                }
            }
            if let Some(w) = &sel.where_clause {
                lint_expr_forbidden_types(w, forbid_types, file, model, out);
            }
            for g in &sel.group_by {
                lint_expr_forbidden_types(g, forbid_types, file, model, out);
            }
            if let Some(h) = &sel.having {
                lint_expr_forbidden_types(h, forbid_types, file, model, out);
            }
            if let Some(q) = &sel.qualify {
                lint_expr_forbidden_types(q, forbid_types, file, model, out);
            }
        }
        SetExpr::SetOp { left, right, .. } => {
            lint_set_expr_forbidden_types(left, forbid_types, file, model, out);
            lint_set_expr_forbidden_types(right, forbid_types, file, model, out);
        }
        SetExpr::Values(rows) => {
            for row in rows {
                for e in row {
                    lint_expr_forbidden_types(e, forbid_types, file, model, out);
                }
            }
        }
    }
}

fn lint_query_forbidden_types(
    q: &Query,
    forbid_types: &BTreeSet<String>,
    file: &str,
    model: Option<&str>,
    out: &mut Vec<LintDiagnostic>,
) {
    if forbid_types.is_empty() {
        return;
    }
    for cte in &q.with {
        lint_query_forbidden_types(&cte.query, forbid_types, file, model, out);
    }
    lint_set_expr_forbidden_types(&q.body, forbid_types, file, model, out);
    for o in &q.order_by {
        lint_expr_forbidden_types(&o.expr, forbid_types, file, model, out);
    }
    if let Some(l) = &q.limit {
        lint_expr_forbidden_types(l, forbid_types, file, model, out);
    }
    if let Some(o) = &q.offset {
        lint_expr_forbidden_types(o, forbid_types, file, model, out);
    }
}

fn lint_sql_file_contents(
    src: &str,
    file_label: &str,
    forbid_types: &BTreeSet<String>,
    vars: &BTreeMap<String, String>,
    policy: &DorisPolicyConfig,
    diags: &mut Vec<LintDiagnostic>,
) {
    let raw_parsed = if policy.enabled {
        Some(parse_file(src))
    } else {
        None
    };
    let rendered = interpolate_template_vars(src, vars);
    let parsed = parse_file(&rendered);
    for d in &parsed.diagnostics {
        if d.severity == Severity::Error {
            diags.push(LintDiagnostic {
                rule: "E000",
                severity: "error",
                file: file_label.to_string(),
                model: None,
                message: d.message.clone(),
            });
        }
    }
    for item in &parsed.value {
        match item {
            FileItem::Model(m) => {
                let name = m.header.name.display_name();
                lint_model_def(m, file_label, &name, !policy.enabled, diags);
                if !forbid_types.is_empty() {
                    if let Some(q) = &m.query {
                        lint_query_forbidden_types(q, forbid_types, file_label, Some(&name), diags);
                    }
                }
            }
            FileItem::Statement(Statement::CreateTable(ct)) => {
                if !forbid_types.is_empty() {
                    let tbl_name = ct.name.display_name();
                    for col in &ct.columns {
                        if let Some(ty) = find_forbidden_type(&col.data_type, forbid_types) {
                            diags.push(LintDiagnostic {
                                rule: "K007",
                                severity: "error",
                                file: file_label.to_string(),
                                model: Some(tbl_name.clone()),
                                message: format!(
                                    "forbidden-type: column `{}` uses forbidden type `{}` (type `{}`)",
                                    col.name.value,
                                    ty.to_ascii_uppercase(),
                                    col.data_type
                                ),
                            });
                        }
                    }
                }
            }
            FileItem::Statement(Statement::Query(q)) => {
                if !policy.enabled && set_expr_has_wildcard(&q.body) {
                    diags.push(LintDiagnostic {
                        rule: "K001",
                        severity: "warning",
                        file: file_label.to_string(),
                        model: None,
                        message: "no-select-star: query uses wildcard `*` projection".to_string(),
                    });
                }
                if !forbid_types.is_empty() {
                    lint_query_forbidden_types(q, forbid_types, file_label, None, diags);
                }
            }
            _ => {}
        }
    }
    if let Some(raw) = raw_parsed {
        for pdiag in lint_file_doris_policy(&raw.value, file_label, None, None, policy) {
            diags.push(LintDiagnostic {
                rule: pdiag.rule,
                severity: pdiag.severity,
                file: pdiag.file,
                model: pdiag.model,
                message: pdiag.message,
            });
        }
    }
}

#[allow(clippy::too_many_lines)]
pub(crate) fn cmd_lint(target: &Path, flags: &[String]) {
    let mut strict = false;
    let mut json_output = false;
    let mut doris_policy = false;
    let mut forbid_types: BTreeSet<String> = BTreeSet::new();
    let mut tenant_schema_pattern: Option<String> = None;
    let mut allowed_global_schemas: BTreeSet<String> = BTreeSet::new();
    let mut ignore_files: Vec<String> = Vec::new();
    let mut ignore_rules: Vec<LintRuleIgnore> = Vec::new();
    let mut env_override: Option<String> = None;
    let mut vars: BTreeMap<String, String> = BTreeMap::new();

    let mut i = 0;
    while i < flags.len() {
        match flags[i].as_str() {
            "--strict" => {
                strict = true;
                i += 1;
            }
            "--json" => {
                json_output = true;
                i += 1;
            }
            "--doris-policy" => {
                doris_policy = true;
                forbid_types.insert("jsonb".to_string());
                forbid_types.insert("variant".to_string());
                i += 1;
            }
            "--forbid-types" => {
                let Some(csv) = flags.get(i + 1) else {
                    eprintln!("error: `--forbid-types` requires a comma-separated list");
                    process::exit(2);
                };
                for part in csv.split(',') {
                    let trimmed = part.trim().to_ascii_lowercase();
                    if !trimmed.is_empty() {
                        forbid_types.insert(trimmed);
                    }
                }
                i += 2;
            }
            "--tenant-schema-pattern" => {
                let Some(pat) = flags.get(i + 1) else {
                    eprintln!("error: `--tenant-schema-pattern` requires a pattern");
                    process::exit(2);
                };
                tenant_schema_pattern = Some(pat.clone());
                i += 2;
            }
            "--allowed-global-schemas" => {
                let Some(csv) = flags.get(i + 1) else {
                    eprintln!("error: `--allowed-global-schemas` requires a comma-separated list");
                    process::exit(2);
                };
                for part in csv.split(',') {
                    let trimmed = part.trim().to_ascii_lowercase();
                    if !trimmed.is_empty() {
                        allowed_global_schemas.insert(trimmed);
                    }
                }
                i += 2;
            }
            "--ignore-files" => {
                let Some(csv) = flags.get(i + 1) else {
                    eprintln!("error: `--ignore-files` requires a comma-separated glob list");
                    process::exit(2);
                };
                for part in csv.split(',') {
                    let trimmed = part.trim();
                    if !trimmed.is_empty() {
                        ignore_files.push(trimmed.to_string());
                    }
                }
                i += 2;
            }
            "--ignore-rule" => {
                let Some(csv) = flags.get(i + 1) else {
                    eprintln!("error: `--ignore-rule` requires `RULE:GLOB`");
                    process::exit(2);
                };
                for part in csv.split(',') {
                    let trimmed = part.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    match parse_lint_rule_ignore(trimmed) {
                        Ok(spec) => ignore_rules.push(spec),
                        Err(e) => {
                            eprintln!("error: {e}");
                            process::exit(2);
                        }
                    }
                }
                i += 2;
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
            "--var" => {
                let Some(pair) = flags.get(i + 1) else {
                    eprintln!("error: `--var` requires `KEY=VAL`");
                    process::exit(2);
                };
                parse_var_arg(pair, &mut vars);
                i += 2;
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }

    let policy_cfg = DorisPolicyConfig {
        enabled: doris_policy,
        forbid_types: forbid_types.clone(),
        tenant_schema_pattern: tenant_schema_pattern.clone(),
        interpolated_tenant_schema: tenant_schema_pattern
            .as_deref()
            .map(|p| interpolate_template_vars(p, &vars)),
        allowed_global_schemas: allowed_global_schemas.clone(),
    };

    let mut diags: Vec<LintDiagnostic> = Vec::new();
    let target_label = target.display().to_string();

    if target.is_file() {
        let src = match fs::read_to_string(target) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("error: failed to read `{target_label}`: {e}");
                process::exit(1);
            }
        };
        lint_sql_file_contents(
            &src,
            &target_label,
            &forbid_types,
            &vars,
            &policy_cfg,
            &mut diags,
        );
    } else if target.is_dir() && !target.join("karst.toml").exists() {
        let mut sql_files = Vec::new();
        collect_sql_files_recursive(target, &mut sql_files);
        sql_files.sort();
        for f in sql_files {
            let rel = f.strip_prefix(target).unwrap_or(&f).display().to_string();
            if ignore_files.iter().any(|pat| matches_file_glob(&rel, pat)) {
                continue;
            }
            match fs::read_to_string(&f) {
                Ok(src) => lint_sql_file_contents(
                    &src,
                    &rel,
                    &forbid_types,
                    &vars,
                    &policy_cfg,
                    &mut diags,
                ),
                Err(e) => {
                    diags.push(LintDiagnostic {
                        rule: "E000",
                        severity: "error",
                        file: rel,
                        model: None,
                        message: format!("failed to read SQL file: {e}"),
                    });
                }
            }
        }
    } else if target.is_dir() {
        let raw_default_schema = fs::read_to_string(target.join("karst.toml"))
            .ok()
            .and_then(|s| parse_karst_toml(&s).ok())
            .and_then(|c| c.default_schema);
        match load_project_with_vars(target, env_override.as_deref(), &vars) {
            Ok(project) => {
                for pat in &project.config.lint.ignore_files {
                    if !pat.is_empty() {
                        ignore_files.push(pat.clone());
                    }
                }
                for spec in &project.config.lint.ignore_rules {
                    match parse_lint_rule_ignore(spec) {
                        Ok(parsed) => ignore_rules.push(parsed),
                        Err(e) => {
                            diags.push(LintDiagnostic {
                                rule: "E000",
                                severity: "error",
                                file: "karst.toml".to_string(),
                                model: None,
                                message: e,
                            });
                        }
                    }
                }
                let mut merged_allowed = allowed_global_schemas.clone();
                for s in &project.config.lint.allowed_global_schemas {
                    merged_allowed.insert(s.to_ascii_lowercase());
                }
                let mut project_pattern = tenant_schema_pattern
                    .clone()
                    .or_else(|| project.config.lint.tenant_schema_pattern.clone())
                    .or_else(|| {
                        raw_default_schema
                            .as_deref()
                            .filter(|s| s.contains("${"))
                            .map(str::to_string)
                    });
                if doris_policy && project_pattern.is_none() {
                    for m in &project.models {
                        if let Ok(raw_src) = fs::read_to_string(&m.path) {
                            let raw_parsed = parse_file(&raw_src);
                            if let Some(pat) = auto_detect_tenant_schema_pattern(
                                &raw_parsed.value,
                                raw_default_schema.as_deref(),
                            ) {
                                project_pattern = Some(pat);
                                break;
                            }
                        }
                    }
                }
                let project_models: BTreeSet<String> = project
                    .models
                    .iter()
                    .map(|m| m.canonical_name.display_fqn())
                    .collect();
                let interpolated_tenant_schema = project_pattern
                    .as_deref()
                    .map(|p| interpolate_template_vars(p, &project.effective_vars));
                let mut used_macros: BTreeSet<String> = BTreeSet::new();
                for m in &project.models {
                    let rel = m
                        .path
                        .strip_prefix(target)
                        .unwrap_or(&m.path)
                        .display()
                        .to_string();
                    let fqn = m.canonical_name.display_fqn();
                    lint_model_def(&m.def, &rel, &fqn, !doris_policy, &mut diags);
                    if !forbid_types.is_empty() {
                        if let Some(q) = &m.def.query {
                            lint_query_forbidden_types(
                                q,
                                &forbid_types,
                                &rel,
                                Some(&fqn),
                                &mut diags,
                            );
                        }
                    }
                    if doris_policy {
                        for pdiag in lint_model_doris_policy(
                            &m.def,
                            &rel,
                            &fqn,
                            project.config.default_catalog.as_deref(),
                            project.config.default_schema.as_deref(),
                            project_pattern.as_deref(),
                            interpolated_tenant_schema.as_deref(),
                            &merged_allowed,
                            &project_models,
                        ) {
                            diags.push(LintDiagnostic {
                                rule: pdiag.rule,
                                severity: pdiag.severity,
                                file: pdiag.file,
                                model: pdiag.model,
                                message: pdiag.message,
                            });
                        }
                    }
                    for tok in tokenize(&m.source).tokens {
                        if let TokenKind::MacroIdent(n) = tok.kind {
                            used_macros.insert(n.to_ascii_lowercase());
                        }
                    }
                }

                // Also credit macro-to-macro invocations under macros/
                let macros_dir = target.join(&project.config.macros_dir);
                if macros_dir.exists() {
                    let mut mfiles = Vec::new();
                    collect_sql_files_recursive(&macros_dir, &mut mfiles);
                    for mf in mfiles {
                        if let Ok(msrc) = fs::read_to_string(&mf) {
                            let toks = tokenize(&msrc).tokens;
                            for item in parse_file(&msrc).value {
                                if let FileItem::Macro(def) = item {
                                    let self_lc = def.name.value.to_ascii_lowercase();
                                    let params_lc: BTreeSet<String> = def
                                        .params
                                        .iter()
                                        .map(|p| p.value.to_ascii_lowercase())
                                        .collect();
                                    for tok in &toks {
                                        if tok.span.start >= def.span.start
                                            && tok.span.end <= def.span.end
                                        {
                                            if let TokenKind::MacroIdent(n) = &tok.kind {
                                                let lc = n.to_ascii_lowercase();
                                                if lc != self_lc && !params_lc.contains(&lc) {
                                                    used_macros.insert(lc);
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }

                for (key, mac) in project.macros.iter() {
                    if !used_macros.contains(&key.to_ascii_lowercase()) {
                        diags.push(LintDiagnostic {
                            rule: "K005",
                            severity: "warning",
                            file: project.config.macros_dir.clone(),
                            model: None,
                            message: format!(
                                "unused-macro: macro `@{}` is defined but never invoked",
                                mac.name.value
                            ),
                        });
                    }
                }

                for aud in &project.audits {
                    let referenced = project.models.iter().any(|m| {
                        m.def
                            .header
                            .audits
                            .iter()
                            .any(|e| impact_audit_expr_matches(e, &aud.name.value))
                    });
                    if !referenced {
                        diags.push(LintDiagnostic {
                            rule: "K006",
                            severity: "warning",
                            file: project.config.audits_dir.clone(),
                            model: None,
                            message: format!(
                                "unused-audit: custom audit `{}` is never attached to any model",
                                aud.name.value
                            ),
                        });
                    }
                }
            }
            Err(errs) => {
                for e in errs {
                    diags.push(LintDiagnostic {
                        rule: "E000",
                        severity: "error",
                        file: target_label.clone(),
                        model: None,
                        message: e,
                    });
                }
            }
        }
    } else {
        eprintln!("error: `{target_label}` does not exist");
        process::exit(1);
    }

    diags.retain(|d| !is_lint_diagnostic_ignored(&d.file, d.rule, &ignore_files, &ignore_rules));

    let error_count = diags.iter().filter(|d| d.severity == "error").count();
    let warning_count = diags.iter().filter(|d| d.severity == "warning").count();
    let passed = error_count == 0 && (!strict || warning_count == 0);

    if json_output {
        let diag_arr: Vec<JsonValue> = diags
            .iter()
            .map(|d| {
                let mut obj = BTreeMap::new();
                obj.insert("rule".to_string(), JsonValue::String(d.rule.to_string()));
                obj.insert(
                    "severity".to_string(),
                    JsonValue::String(d.severity.to_string()),
                );
                obj.insert("file".to_string(), JsonValue::String(d.file.clone()));
                obj.insert(
                    "model".to_string(),
                    d.model
                        .as_deref()
                        .map_or(JsonValue::Null, |m| JsonValue::String(m.to_string())),
                );
                obj.insert("message".to_string(), JsonValue::String(d.message.clone()));
                JsonValue::Object(obj)
            })
            .collect();

        let mut root_obj = BTreeMap::new();
        root_obj.insert("target".to_string(), JsonValue::String(target_label));
        root_obj.insert("passed".to_string(), JsonValue::Bool(passed));
        root_obj.insert("strict".to_string(), JsonValue::Bool(strict));
        root_obj.insert(
            "error_count".to_string(),
            JsonValue::Int(i64::try_from(error_count).unwrap_or(i64::MAX)),
        );
        root_obj.insert(
            "warning_count".to_string(),
            JsonValue::Int(i64::try_from(warning_count).unwrap_or(i64::MAX)),
        );
        root_obj.insert("diagnostics".to_string(), JsonValue::Array(diag_arr));
        println!("{}", JsonValue::Object(root_obj).to_json_string());
    } else {
        let status = if passed { "PASSED" } else { "FAILED" };
        println!(
            "Lint {status}: `{target_label}` (errors={error_count}, warnings={warning_count}, strict={strict})"
        );
        for d in &diags {
            println!("  [{}] {} ({}): {}", d.severity, d.rule, d.file, d.message);
        }
    }

    if !passed {
        process::exit(1);
    }
}

fn stats_model_kind_label(kind: &ModelKind) -> &'static str {
    match kind {
        ModelKind::View => "VIEW",
        ModelKind::Full => "FULL",
        ModelKind::IncrementalByTimeRange { .. } => "INCREMENTAL_BY_TIME_RANGE",
        ModelKind::IncrementalByUniqueKey { .. } => "INCREMENTAL_BY_UNIQUE_KEY",
        ModelKind::MaterializedView { .. } => "MATERIALIZED_VIEW",
        ModelKind::ScdType2 { .. } => "SCD_TYPE_2",
        ModelKind::Seed => "SEED",
        ModelKind::External => "EXTERNAL",
    }
}

fn stats_storage_label(storage: Option<&StorageSpec>) -> &'static str {
    match storage {
        Some(StorageSpec::Doris(_)) => "DORIS",
        Some(StorageSpec::Iceberg(_)) => "ICEBERG",
        Some(StorageSpec::HybridTiered(_)) => "HYBRID_TIERED",
        None => "VIRTUAL",
    }
}

#[allow(clippy::too_many_lines)]
pub(crate) fn cmd_stats(root: &Path, flags: &[String]) {
    let mut env_override: Option<String> = None;
    let mut vars: BTreeMap<String, String> = BTreeMap::new();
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
            "--var" => {
                if let Some(pair) = flags.get(i + 1) {
                    parse_var_arg(pair, &mut vars);
                    i += 2;
                } else {
                    eprintln!("error: `--var` requires `KEY=VAL`");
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

    let project = match load_project_with_vars(root, env_override.as_deref(), &vars) {
        Ok(p) => p,
        Err(errs) => {
            for e in errs {
                eprintln!("{e}");
            }
            process::exit(1);
        }
    };
    let env_name = env_override.unwrap_or_else(|| project.config.default_env.clone());
    let dag = match build_dag(&project) {
        Ok(d) => d,
        Err(errs) => {
            for e in errs {
                eprintln!("dag error: {e}");
            }
            process::exit(1);
        }
    };

    // File & SQL line counts across models, macros, audits
    let mut sql_paths = Vec::new();
    for rel in [
        &project.config.models_dir,
        &project.config.macros_dir,
        &project.config.audits_dir,
    ] {
        let dir = root.join(rel);
        if dir.exists() {
            collect_sql_files_recursive(&dir, &mut sql_paths);
        }
    }
    sql_paths.sort();
    sql_paths.dedup();
    let sql_files = sql_paths.len();
    let mut sql_lines = 0usize;
    for p in &sql_paths {
        if let Ok(src) = fs::read_to_string(p) {
            sql_lines += src.lines().count();
        }
    }

    let mut by_kind: BTreeMap<String, usize> = BTreeMap::new();
    let mut by_storage: BTreeMap<String, usize> = BTreeMap::new();
    let mut models_with_audits = 0usize;
    for m in &project.models {
        *by_kind
            .entry(stats_model_kind_label(&m.def.header.kind).to_string())
            .or_default() += 1;
        *by_storage
            .entry(stats_storage_label(m.def.header.storage.as_ref()).to_string())
            .or_default() += 1;
        if !m.def.header.audits.is_empty() {
            models_with_audits += 1;
        }
    }

    let model_count = dag.topo_order.len();
    let mut edge_count = 0usize;
    let mut ext_sources: BTreeSet<String> = BTreeSet::new();
    let mut root_models = 0usize;
    let mut parents_with_children: BTreeSet<CanonicalTableRef> = BTreeSet::new();
    let mut depths: BTreeMap<CanonicalTableRef, usize> = BTreeMap::new();
    let mut max_depth = 0usize;

    for name in &dag.topo_order {
        let node = &dag.nodes[name];
        edge_count += node.upstream_models.len();
        if node.upstream_models.is_empty() {
            root_models += 1;
        }
        for ext in &node.external_sources {
            ext_sources.insert(ext.display_fqn());
        }
        let mut d = 1usize;
        for up in &node.upstream_models {
            parents_with_children.insert(up.clone());
            if let Some(&ud) = depths.get(up) {
                if ud + 1 > d {
                    d = ud + 1;
                }
            }
        }
        depths.insert(name.clone(), d);
        if d > max_depth {
            max_depth = d;
        }
    }
    let leaf_models = dag
        .topo_order
        .iter()
        .filter(|n| !parents_with_children.contains(*n))
        .count();
    let external_source_count = ext_sources.len();

    let macro_count = project.macros.iter().count();
    let custom_audit_count = project.audits.len();
    let audit_coverage_pct = (models_with_audits * 100)
        .checked_div(model_count)
        .unwrap_or(100);

    let test_specs =
        load_project_tests_with_vars(root, &project.effective_vars).unwrap_or_default();
    let unit_test_count = test_specs.len();
    let mut tested_models: BTreeSet<String> = BTreeSet::new();
    for spec in &test_specs {
        let spec_lc = spec.model.to_ascii_lowercase();
        for m in &project.models {
            if model_matches_needle(m, &spec_lc) {
                tested_models.insert(m.canonical_name.display_fqn());
            }
        }
    }
    let models_with_tests = tested_models.len();
    let test_coverage_pct = (models_with_tests * 100)
        .checked_div(model_count)
        .unwrap_or(100);

    if json_output {
        let map_to_json = |m: &BTreeMap<String, usize>| {
            let mut obj = BTreeMap::new();
            for (k, v) in m {
                obj.insert(
                    k.clone(),
                    JsonValue::Int(i64::try_from(*v).unwrap_or(i64::MAX)),
                );
            }
            JsonValue::Object(obj)
        };

        let mut dag_obj = BTreeMap::new();
        dag_obj.insert(
            "edges".to_string(),
            JsonValue::Int(i64::try_from(edge_count).unwrap_or(i64::MAX)),
        );
        dag_obj.insert(
            "roots".to_string(),
            JsonValue::Int(i64::try_from(root_models).unwrap_or(i64::MAX)),
        );
        dag_obj.insert(
            "leaves".to_string(),
            JsonValue::Int(i64::try_from(leaf_models).unwrap_or(i64::MAX)),
        );
        dag_obj.insert(
            "max_depth".to_string(),
            JsonValue::Int(i64::try_from(max_depth).unwrap_or(i64::MAX)),
        );

        let mut cov_obj = BTreeMap::new();
        cov_obj.insert(
            "models_with_audits".to_string(),
            JsonValue::Int(i64::try_from(models_with_audits).unwrap_or(i64::MAX)),
        );
        cov_obj.insert(
            "audit_coverage_pct".to_string(),
            JsonValue::Int(i64::try_from(audit_coverage_pct).unwrap_or(i64::MAX)),
        );
        cov_obj.insert(
            "models_with_tests".to_string(),
            JsonValue::Int(i64::try_from(models_with_tests).unwrap_or(i64::MAX)),
        );
        cov_obj.insert(
            "test_coverage_pct".to_string(),
            JsonValue::Int(i64::try_from(test_coverage_pct).unwrap_or(i64::MAX)),
        );

        let mut root_obj = BTreeMap::new();
        root_obj.insert(
            "project".to_string(),
            JsonValue::String(project.config.project_name),
        );
        root_obj.insert("env".to_string(), JsonValue::String(env_name));
        root_obj.insert(
            "sql_files".to_string(),
            JsonValue::Int(i64::try_from(sql_files).unwrap_or(i64::MAX)),
        );
        root_obj.insert(
            "sql_lines".to_string(),
            JsonValue::Int(i64::try_from(sql_lines).unwrap_or(i64::MAX)),
        );
        root_obj.insert(
            "model_count".to_string(),
            JsonValue::Int(i64::try_from(model_count).unwrap_or(i64::MAX)),
        );
        root_obj.insert(
            "macro_count".to_string(),
            JsonValue::Int(i64::try_from(macro_count).unwrap_or(i64::MAX)),
        );
        root_obj.insert(
            "custom_audit_count".to_string(),
            JsonValue::Int(i64::try_from(custom_audit_count).unwrap_or(i64::MAX)),
        );
        root_obj.insert(
            "unit_test_count".to_string(),
            JsonValue::Int(i64::try_from(unit_test_count).unwrap_or(i64::MAX)),
        );
        root_obj.insert(
            "external_source_count".to_string(),
            JsonValue::Int(i64::try_from(external_source_count).unwrap_or(i64::MAX)),
        );
        root_obj.insert("by_kind".to_string(), map_to_json(&by_kind));
        root_obj.insert("by_storage".to_string(), map_to_json(&by_storage));
        root_obj.insert("dag".to_string(), JsonValue::Object(dag_obj));
        root_obj.insert("coverage".to_string(), JsonValue::Object(cov_obj));
        println!("{}", JsonValue::Object(root_obj).to_json_string());
        return;
    }

    println!(
        "Project Stats: `{}` (env={env_name})",
        project.config.project_name
    );
    println!("  SQL files: {sql_files} ({sql_lines} lines)");
    println!(
        "  Entities:  models={model_count}, macros={macro_count}, custom_audits={custom_audit_count}, unit_tests={unit_test_count}, external_sources={external_source_count}"
    );
    let kind_parts: Vec<String> = by_kind.iter().map(|(k, v)| format!("{k}={v}")).collect();
    println!(
        "  Kinds:     {}",
        if kind_parts.is_empty() {
            "(none)".to_string()
        } else {
            kind_parts.join(", ")
        }
    );
    let stor_parts: Vec<String> = by_storage.iter().map(|(k, v)| format!("{k}={v}")).collect();
    println!(
        "  Storage:   {}",
        if stor_parts.is_empty() {
            "(none)".to_string()
        } else {
            stor_parts.join(", ")
        }
    );
    println!(
        "  DAG:       edges={edge_count}, roots={root_models}, leaves={leaf_models}, max_depth={max_depth}"
    );
    println!(
        "  Coverage:  audits={models_with_audits}/{model_count} ({audit_coverage_pct}%), tests={models_with_tests}/{model_count} ({test_coverage_pct}%)"
    );
}

pub(crate) fn cmd_catalog_export(root: &Path, flags: &[String]) {
    let mut format = "catalog-graph".to_string();
    let mut namespace = "karst".to_string();
    let mut env_override: Option<String> = None;
    let mut vars: BTreeMap<String, String> = BTreeMap::new();
    let mut upstream_manifests: Vec<String> = Vec::new();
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
            "--format" => {
                format = next_val().to_ascii_lowercase();
                i += 2;
            }
            "--namespace" => {
                namespace = next_val();
                i += 2;
            }
            "--env" => {
                env_override = Some(next_val());
                i += 2;
            }
            "--var" => {
                let pair = next_val();
                parse_var_arg(&pair, &mut vars);
                i += 2;
            }
            "--upstream-manifest" => {
                upstream_manifests.push(next_val());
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

    if !matches!(format.as_str(), "catalog-graph" | "openlineage") {
        eprintln!(
            "error: unsupported `--format` `{format}` (expected `catalog-graph` or `openlineage`)"
        );
        process::exit(2);
    }

    let mut project =
        load_project_with_vars(root, env_override.as_deref(), &vars).unwrap_or_else(|errs| {
            for e in errs {
                eprintln!("{e}");
            }
            process::exit(1);
        });

    let mut manifest_paths: Vec<PathBuf> = project
        .config
        .bundle
        .upstream_manifests
        .iter()
        .map(|p| {
            let pb = Path::new(p);
            if pb.is_absolute() {
                pb.to_path_buf()
            } else {
                root.join(pb)
            }
        })
        .collect();
    for p in &upstream_manifests {
        manifest_paths.push(PathBuf::from(p));
    }
    for mpath in &manifest_paths {
        let imp = load_upstream_manifest_file(mpath).unwrap_or_else(|e| {
            eprintln!("upstream manifest error: {e}");
            process::exit(1);
        });
        project.catalog.tables.extend(imp.catalog.tables);
    }

    let dag = build_dag(&project).unwrap_or_else(|errs| {
        for e in errs {
            eprintln!("dag error: {e}");
        }
        process::exit(1);
    });

    let mut expanded_queries = BTreeMap::new();
    for m in &project.models {
        if let Some(q) = &m.def.query {
            let ctx = MacroContext::default_for_env(
                &project.config.default_env,
                &m.canonical_name.display_fqn(),
            );
            let (eq, _) = expand_query(q, &project.macros, &ctx).unwrap_or_else(|errs| {
                for e in errs {
                    eprintln!("macro error: {e}");
                }
                process::exit(1);
            });
            expanded_queries.insert(m.canonical_name.clone(), eq);
        }
    }

    let lineage = build_project_lineage(&project, &dag, &expanded_queries);
    let payload = match format.as_str() {
        "openlineage" => export_openlineage_json(&project, &lineage, &namespace),
        _ => build_catalog_graph(&project, &lineage),
    };
    let rendered = payload.to_pretty_json_string();

    if let Some(path) = out_path {
        fs::write(&path, format!("{rendered}\n")).unwrap_or_else(|e| {
            eprintln!("error writing `{path}`: {e}");
            process::exit(1);
        });
        println!("Exported `{format}` catalog graph to {path}");
    } else {
        println!("{rendered}");
    }
}
