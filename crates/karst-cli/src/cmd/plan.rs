use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::process;
use std::time::{SystemTime, UNIX_EPOCH};

use karst_adapter_doris::AlterPollConfig;
use karst_catalog_gravitino::{GravitinoClient, HttpAuth, JsonValue, PromotionMetadata};
use karst_core::{
    build_dry_run_plan, build_dry_run_plan_with_options, load_project_with_vars, render_plan_sql,
    ExternalMacroEvaluator, MacroContext, PlanOptions, PlanStep,
};
use karst_exec::{
    compile_audit_sql, execute_plan_locally, extract_temporal_step_requests,
    load_project_tests_with_vars, populate_online_alters_live, populate_state_plan_options,
    query_attribution_comment, render_model_test_sql, run_audit, run_model_test, ExecutionConfig,
    StepStatus,
};
use karst_semantics::{classify_model_diff, ModelSnapshotSummary, StorageTarget};
use karst_state::{open_state_store, EnvBindingRecord};

use crate::common::*;

pub(crate) fn cmd_render(root: &Path, flags: &[String]) {
    let mut env_override: Option<String> = None;
    let mut vars: BTreeMap<String, String> = BTreeMap::new();
    let mut state_path: Option<String> = None;
    let mut live_ddl_dir: Option<String> = None;
    let mut start_override: Option<String> = None;
    let mut end_override: Option<String> = None;
    let mut cutoff_override: Option<String> = None;
    let mut restate = false;
    let mut model_selectors: Vec<String> = Vec::new();
    let mut plan_mode = PlanModeCliOpts::default();

    let mut i = 0;
    while i < flags.len() {
        let flag = flags[i].as_str();
        if let Some(consumed) = plan_mode.try_consume(flag, &flags[i..]) {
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
                env_override = Some(next_val());
                i += 2;
            }
            "--var" => {
                let pair = next_val();
                parse_var_arg(&pair, &mut vars);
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
                start_override = Some(next_val());
                i += 2;
            }
            "--end" => {
                end_override = Some(next_val());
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
    let mut ctx = MacroContext::default_for_env(&env_name, "");
    if let Some(v) = start_override {
        ctx.start_ts = v.clone();
        ctx.start_ds = v.chars().take(10).collect();
    }
    if let Some(v) = end_override {
        ctx.end_ts = v.clone();
        ctx.end_ds = v.chars().take(10).collect();
    }

    let mut plan_opts = PlanOptions {
        model_selectors,
        ..PlanOptions::default()
    };
    plan_mode.apply_to(&env_name, &mut plan_opts);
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

pub(crate) fn cmd_plan(root: &Path, flags: &[String]) {
    let mut env_override: Option<String> = None;
    let mut vars: BTreeMap<String, String> = BTreeMap::new();
    let mut state_path: Option<String> = None;
    let mut live_ddl_dir: Option<String> = None;
    let mut json_output = false;
    let mut plugin_paths: Vec<String> = Vec::new();
    let mut start_override: Option<String> = None;
    let mut end_override: Option<String> = None;
    let mut cutoff_override: Option<String> = None;
    let mut evict_hot_before: Option<String> = None;
    let mut restate = false;
    let mut model_selectors: Vec<String> = Vec::new();
    let mut plan_mode = PlanModeCliOpts::default();

    let mut i = 0;
    while i < flags.len() {
        if let Some(consumed) = plan_mode.try_consume(flags[i].as_str(), &flags[i..]) {
            i += consumed;
            continue;
        }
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
                    start_override = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--start` requires a value");
                    process::exit(2);
                }
            }
            "--end" => {
                if let Some(v) = flags.get(i + 1) {
                    end_override = Some(v.clone());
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

    let mut project = match load_project_with_vars(root, env_override.as_deref(), &vars) {
        Ok(p) => p,
        Err(errs) => {
            for e in errs {
                eprintln!("{e}");
            }
            process::exit(1);
        }
    };
    let env_name = env_override.unwrap_or_else(|| project.config.default_env.clone());
    let mut ctx = MacroContext::default_for_env(&env_name, "");
    if let Some(v) = start_override {
        ctx.start_ts = v.clone();
        ctx.start_ds = v.chars().take(10).collect();
    }
    if let Some(v) = end_override {
        ctx.end_ts = v.clone();
        ctx.end_ds = v.chars().take(10).collect();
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
    plan_mode.apply_to(&env_name, &mut plan_opts);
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

pub(crate) fn cmd_apply(root: &Path, flags: &[String]) {
    let mut env_override: Option<String> = None;
    let mut vars: BTreeMap<String, String> = BTreeMap::new();
    let mut state_path: Option<String> = None;
    let mut live_ddl_dir: Option<String> = None;
    let mut online_alter = false;
    let mut dry_run = false;
    let mut start_override: Option<String> = None;
    let mut end_override: Option<String> = None;
    let mut cutoff_override: Option<String> = None;
    let mut evict_hot_before: Option<String> = None;
    let mut workflow_id: Option<String> = None;
    let mut gravitino_url: Option<String> = None;
    let mut gravitino_user: Option<String> = None;
    let mut gravitino_token: Option<String> = None;
    let mut ttl_secs: Option<i64> = None;
    let mut restate = false;
    let mut model_selectors: Vec<String> = Vec::new();
    let mut doris = DorisCliOpts::default();
    let mut plan_mode = PlanModeCliOpts::default();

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
        if let Some(consumed) = plan_mode.try_consume(flag, &flags[i..]) {
            i += consumed;
            continue;
        }
        match flag {
            "--env" => {
                env_override = Some(next_val());
                i += 2;
            }
            "--var" => {
                let pair = next_val();
                parse_var_arg(&pair, &mut vars);
                i += 2;
            }
            "--state" => {
                state_path = Some(next_val());
                i += 2;
            }
            "--start" => {
                start_override = Some(next_val());
                i += 2;
            }
            "--end" => {
                end_override = Some(next_val());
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
    let mut ctx = MacroContext::default_for_env(&env_name, "");
    if let Some(v) = start_override {
        ctx.start_ts = v.clone();
        ctx.start_ds = v.chars().take(10).collect();
    }
    if let Some(v) = end_override {
        ctx.end_ts = v.clone();
        ctx.end_ds = v.chars().take(10).collect();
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
    plan_mode.apply_to(&env_name, &mut plan_opts);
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
        strategy: plan_mode.strategy,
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

pub(crate) fn cmd_test(root: &Path, flags: &[String]) {
    let mut filter: Option<String> = None;
    let mut env_override: Option<String> = None;
    let mut vars: BTreeMap<String, String> = BTreeMap::new();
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

    let project = match load_project_with_vars(root, env_override.as_deref(), &vars) {
        Ok(p) => p,
        Err(errs) => {
            for e in errs {
                eprintln!("{e}");
            }
            process::exit(1);
        }
    };
    let specs = match load_project_tests_with_vars(root, &project.effective_vars) {
        Ok(s) => s,
        Err(errs) => {
            for e in errs {
                eprintln!("test parse error: {e}");
            }
            process::exit(1);
        }
    };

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

pub(crate) fn cmd_audit(root: &Path, flags: &[String]) {
    let mut model_filter: Option<String> = None;
    let mut env_override: Option<String> = None;
    let mut vars: BTreeMap<String, String> = BTreeMap::new();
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

fn plan_step_deps(step: &PlanStep) -> (&str, &[String]) {
    match step {
        PlanStep::CreatePhysicalTable {
            step_id,
            depends_on,
            ..
        }
        | PlanStep::AlterPhysicalTable {
            step_id,
            depends_on,
            ..
        }
        | PlanStep::PrepareWapBranch {
            step_id,
            depends_on,
            ..
        }
        | PlanStep::OffloadHotToCold {
            step_id,
            depends_on,
            ..
        }
        | PlanStep::RefreshMaterializedView {
            step_id,
            depends_on,
            ..
        }
        | PlanStep::RunAudit {
            step_id,
            depends_on,
            ..
        }
        | PlanStep::LoadSeed {
            step_id,
            depends_on,
            ..
        }
        | PlanStep::PromoteEnvironment {
            step_id,
            depends_on,
            ..
        }
        | PlanStep::EvictHotPartitions {
            step_id,
            depends_on,
            ..
        } => (step_id.as_str(), depends_on.as_slice()),
        PlanStep::RunFullRefresh(s) => (s.step_id.as_str(), s.depends_on.as_slice()),
        PlanStep::RunIntervalBatch(s) => (s.step_id.as_str(), s.depends_on.as_slice()),
    }
}

pub(crate) fn cmd_explain(root: &Path, flags: &[String]) {
    let mut env_override: Option<String> = None;
    let mut vars: BTreeMap<String, String> = BTreeMap::new();
    let mut state_path: Option<String> = None;
    let mut model_selectors: Vec<String> = Vec::new();
    let mut start_override: Option<String> = None;
    let mut end_override: Option<String> = None;
    let mut cutoff_override: Option<String> = None;
    let mut restate = false;
    let mut task_queue = "karst-env-apply".to_string();
    let mut json_output = false;
    let mut plan_mode = PlanModeCliOpts::default();

    let mut i = 0;
    while i < flags.len() {
        if let Some(consumed) = plan_mode.try_consume(flags[i].as_str(), &flags[i..]) {
            i += consumed;
            continue;
        }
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
            "--select" => {
                if let Some(v) = flags.get(i + 1) {
                    model_selectors.push(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--select` requires a selector value");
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
                    start_override = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--start` requires a value");
                    process::exit(2);
                }
            }
            "--end" => {
                if let Some(v) = flags.get(i + 1) {
                    end_override = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--end` requires a value");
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
            "--task-queue" => {
                if let Some(v) = flags.get(i + 1) {
                    task_queue = v.clone();
                    i += 2;
                } else {
                    eprintln!("error: `--task-queue` requires a queue name");
                    process::exit(2);
                }
            }
            "--restate" => {
                restate = true;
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
    let mut ctx = MacroContext::default_for_env(&env_name, "");
    if let Some(v) = start_override {
        ctx.start_ts = v.clone();
        ctx.start_ds = v.chars().take(10).collect();
    }
    if let Some(v) = end_override {
        ctx.end_ts = v.clone();
        ctx.end_ds = v.chars().take(10).collect();
    }

    let mut plan_opts = PlanOptions {
        model_selectors,
        ..PlanOptions::default()
    };
    plan_mode.apply_to(&env_name, &mut plan_opts);
    let opened_store = state_path.as_deref().map(|spec| {
        open_state_store(spec).unwrap_or_else(|e| {
            eprintln!("state error: {e}");
            process::exit(1);
        })
    });
    let mut expected_env_epoch = 0i64;
    if let Some(ref store) = opened_store {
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
        expected_env_epoch = store
            .get_environment(&env_name)
            .ok()
            .flatten()
            .map_or(0, |r| r.env_epoch);
    }
    if let Some(ref c) = cutoff_override {
        plan_opts.view_cutoffs.insert("*".to_string(), c.clone());
    }
    let cutoff = cutoff_override.unwrap_or_else(|| ctx.end_ts.clone());

    let plan = match build_dry_run_plan_with_options(&project, &env_name, &ctx, None, &plan_opts) {
        Ok(p) => p,
        Err(errs) => {
            for e in errs {
                eprintln!("explain plan error: {e}");
            }
            process::exit(1);
        }
    };

    let deps_by_step: BTreeMap<&str, &[String]> = plan.steps.iter().map(plan_step_deps).collect();
    let mut depths: BTreeMap<&str, usize> = BTreeMap::new();
    let mut max_depth = 0usize;
    for step in &plan.steps {
        let (sid, deps) = plan_step_deps(step);
        let d = deps
            .iter()
            .filter_map(|dep| depths.get(dep.as_str()).copied())
            .max()
            .unwrap_or(0)
            + 1;
        depths.insert(sid, d);
        if d > max_depth {
            max_depth = d;
        }
    }

    let doris_profile = project
        .config
        .environments
        .get(&env_name)
        .and_then(|e| e.doris_profile.clone());
    let workflow_id = format!("env-apply-{env_name}");
    let reqs = extract_temporal_step_requests(
        &project,
        &plan,
        &workflow_id,
        expected_env_epoch,
        &cutoff,
        &task_queue,
        doris_profile.as_deref(),
    );

    let mut kind_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut queues: BTreeSet<String> = BTreeSet::new();
    let mut non_retry_safe_count = 0usize;
    for r in &reqs {
        *kind_counts.entry(r.step_kind.clone()).or_default() += 1;
        queues.insert(r.task_queue.clone());
        if !r.retry_safe {
            non_retry_safe_count += 1;
        }
    }

    if json_output {
        let mut kind_obj = BTreeMap::new();
        for (k, v) in &kind_counts {
            kind_obj.insert(k.clone(), JsonValue::Int(*v as i64));
        }
        let step_objs: Vec<JsonValue> = reqs
            .iter()
            .enumerate()
            .map(|(idx, r)| {
                let deps: Vec<JsonValue> = deps_by_step
                    .get(r.step_id.as_str())
                    .copied()
                    .unwrap_or(&[])
                    .iter()
                    .cloned()
                    .map(JsonValue::String)
                    .collect();
                let mut so = BTreeMap::new();
                so.insert("index".to_string(), JsonValue::Int(idx as i64));
                so.insert("step_id".to_string(), JsonValue::String(r.step_id.clone()));
                so.insert(
                    "step_kind".to_string(),
                    JsonValue::String(r.step_kind.clone()),
                );
                so.insert("model".to_string(), JsonValue::String(r.model.clone()));
                so.insert(
                    "task_queue".to_string(),
                    JsonValue::String(r.task_queue.clone()),
                );
                so.insert(
                    "write_semantics".to_string(),
                    JsonValue::String(r.write_semantics.clone()),
                );
                so.insert("retry_safe".to_string(), JsonValue::Bool(r.retry_safe));
                so.insert(
                    "physical_table".to_string(),
                    r.physical_table
                        .as_deref()
                        .map_or(JsonValue::Null, |t| JsonValue::String(t.to_string())),
                );
                so.insert("depends_on".to_string(), JsonValue::Array(deps));
                JsonValue::Object(so)
            })
            .collect();

        let mut root_obj = BTreeMap::new();
        root_obj.insert(
            "project".to_string(),
            JsonValue::String(project.config.project_name),
        );
        root_obj.insert("env".to_string(), JsonValue::String(env_name));
        root_obj.insert("plan_id".to_string(), JsonValue::String(plan.plan_id));
        root_obj.insert(
            "model_count".to_string(),
            JsonValue::Int(plan.models.len() as i64),
        );
        root_obj.insert("step_count".to_string(), JsonValue::Int(reqs.len() as i64));
        root_obj.insert(
            "non_retry_safe_count".to_string(),
            JsonValue::Int(non_retry_safe_count as i64),
        );
        root_obj.insert(
            "critical_path_depth".to_string(),
            JsonValue::Int(max_depth as i64),
        );
        root_obj.insert(
            "task_queues".to_string(),
            JsonValue::Array(queues.into_iter().map(JsonValue::String).collect()),
        );
        root_obj.insert("step_kind_counts".to_string(), JsonValue::Object(kind_obj));
        root_obj.insert("steps".to_string(), JsonValue::Array(step_objs));
        println!("{}", JsonValue::Object(root_obj).to_json_string());
        return;
    }

    println!(
        "Explain Plan: {} (env={env_name}, models={}, steps={}, critical_path={max_depth}, non_retry_safe={non_retry_safe_count})",
        project.config.project_name,
        plan.models.len(),
        reqs.len(),
    );
    let q_list: Vec<String> = queues.into_iter().collect();
    println!("Task queues: {}", q_list.join(", "));
    let kc: Vec<String> = kind_counts
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    println!("Step kinds: {}", kc.join(", "));
    for (idx, r) in reqs.iter().enumerate() {
        let deps = deps_by_step.get(r.step_id.as_str()).copied().unwrap_or(&[]);
        println!(
            "  [{idx}] {} ({}) model={} queue={} semantics={} retry_safe={} deps=[{}]",
            r.step_id,
            r.step_kind,
            r.model,
            r.task_queue,
            r.write_semantics,
            r.retry_safe,
            deps.join(", ")
        );
    }
    let _ = project.macros.len();
}
