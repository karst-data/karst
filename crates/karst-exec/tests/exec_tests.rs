use std::path::PathBuf;

use karst_adapter_doris::{AlterPollConfig, MockSqlExecutor, QueryResult};
use karst_core::{build_dry_run_plan, load_project, MacroContext};
use karst_exec::{
    cancel_temporal_step, compile_audit_sql, execute_plan_locally, execute_temporal_step,
    extract_temporal_step_requests, is_retry_safe, load_project_tests,
    populate_online_alters_from_ddl_dir, populate_state_plan_options, render_model_test_sql,
    rollback_environment, run_model_test, task_queue_for_step, EnvStrategyKind, ExecutionConfig,
    RollbackConfig, StepStatus, TemporalStepRequest,
};
use karst_state::{SnapshotRecord, SqliteStateStore, StateStore};
use karst_syntax::parse_file;

fn lakehouse_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/lakehouse")
}

#[test]
fn local_executor_runs_lakehouse_plan_and_promotes_state() {
    let project = load_project(&lakehouse_root()).expect("lakehouse project loads");
    let mut ctx = MacroContext::default_for_env("dev", "");
    ctx.start_ts = "2026-10-30 00:00:00".to_string();
    ctx.end_ts = "2026-10-31 00:00:00".to_string();

    let plan = build_dry_run_plan(&project, "dev", &ctx).expect("plan succeeds");
    let mut mock_sql = MockSqlExecutor::new();
    let state = SqliteStateStore::open_in_memory().expect("in-memory state store");

    let cfg = ExecutionConfig {
        env_name: "dev".to_string(),
        view_cutoff_ts: "2026-10-31 00:00:00".to_string(),
        strategy: EnvStrategyKind::DorisView,
        fail_fast_on_audit: true,
        now_ts: 1_793_404_800,
        expires_at: None,
        temporal_workflow_id: None,
        preserve_unselected_bindings: false,
        alter_poll: None,
    };

    let report = execute_plan_locally(&project, &plan, &mut mock_sql, &state, &cfg)
        .expect("execute_plan_locally succeeds");
    assert!(report.succeeded);
    assert_eq!(report.new_env_epoch, Some(1));
    assert!(report
        .steps
        .iter()
        .all(|s| s.status == StepStatus::Succeeded));

    // Verify all executed statements carry karst attribution comments
    assert!(mock_sql
        .executed_sql()
        .iter()
        .any(|s| s.contains("/* karst: plan=")));
    // PromoteEnvironment ran DorisViewEnv creating the virtual views
    assert!(mock_sql
        .executed_sql()
        .iter()
        .any(|s| s.contains("CREATE OR REPLACE VIEW") && s.contains("UNION ALL")));

    let env = state.get_environment("dev").unwrap().unwrap();
    assert_eq!(env.env_epoch, 1);
    let bindings = state.get_environment_bindings("dev").unwrap();
    assert_eq!(bindings.len(), 3);
}

#[test]
fn audit_failure_halts_before_promotion_leaving_env_untouched() {
    let project = load_project(&lakehouse_root()).expect("lakehouse project loads");
    let ctx = MacroContext::default_for_env("prod", "");
    let plan = build_dry_run_plan(&project, "prod", &ctx).expect("plan succeeds");

    let mut ordered_exec = MockSqlExecutor::new();
    let audit_pos = plan
        .steps
        .iter()
        .position(|s| {
            matches!(
                s,
                karst_core::PlanStep::RunAudit { audit_expr, .. } if audit_expr.contains("not_null")
            )
        })
        .expect("plan contains RunAudit step");

    // Note: CreatePhysicalTable / RunIntervalBatch may emit 1 SQL statement per step.
    for _ in 0..audit_pos {
        ordered_exec.push_response(QueryResult::default());
    }
    ordered_exec.push_response(QueryResult {
        columns: vec!["order_id".to_string()],
        rows: vec![vec![None]],
        ..QueryResult::default()
    });

    let state = SqliteStateStore::open_in_memory().unwrap();
    let cfg = ExecutionConfig {
        env_name: "prod".to_string(),
        view_cutoff_ts: "2026-10-31 00:00:00".to_string(),
        strategy: EnvStrategyKind::DorisView,
        fail_fast_on_audit: true,
        now_ts: 1_793_404_800,
        expires_at: None,
        temporal_workflow_id: Some("env-apply-prod".to_string()),
        preserve_unselected_bindings: false,
        alter_poll: None,
    };

    let report = execute_plan_locally(&project, &plan, &mut ordered_exec, &state, &cfg).unwrap();
    assert!(!report.succeeded);
    assert_eq!(report.new_env_epoch, None);
    assert!(report.steps.iter().any(|s| s.status == StepStatus::Failed));
    assert!(report.steps.iter().any(|s| s.status == StepStatus::Skipped));
    // Environment `prod` must NOT have been created or promoted!
    assert!(state.get_environment("prod").unwrap().is_none());
    let stored_plan = state.get_plan(&plan.plan_id).unwrap().unwrap();
    assert_eq!(stored_plan.status, "failed");
}

#[test]
fn cte_injected_unit_test_rewrites_model_and_verifies_rows() {
    let project = load_project(&lakehouse_root()).expect("lakehouse project loads");
    let specs = load_project_tests(&lakehouse_root()).expect("test specs load");
    assert!(!specs.is_empty(), "expected at least one test spec");

    let spec = &specs[0];
    let rendered = render_model_test_sql(&project, spec).expect("render CTE test SQL");
    assert!(rendered.contains("__karst_mock_lakehouse_bronze_orders_raw"));
    assert!(rendered.contains("UNION ALL"));
    assert!(rendered.contains("CASE WHEN item_count = 0 OR item_count IS NULL"));
    assert!(!rendered.contains("lakehouse.bronze.orders_raw"));

    let parsed = parse_file(&rendered);
    assert!(
        parsed.diagnostics.is_empty(),
        "CTE-injected test SQL must parse cleanly: {:?}",
        parsed.diagnostics
    );

    let mut mock_sql = MockSqlExecutor::new();
    mock_sql.push_response(QueryResult {
        columns: spec.expected.columns.clone(),
        rows: spec.expected.rows.clone(),
        ..QueryResult::default()
    });
    let outcome = run_model_test(&mut mock_sql, &project, spec).unwrap();
    assert!(outcome.passed, "diff: {:?}", outcome.diff_message);
}

#[test]
fn temporal_step_payload_round_trip_task_queue_and_cancel() {
    let project = load_project(&lakehouse_root()).expect("lakehouse project loads");
    let ctx = MacroContext::default_for_env("prod", "");
    let plan = build_dry_run_plan(&project, "prod", &ctx).expect("plan succeeds");

    let reqs = extract_temporal_step_requests(
        &project,
        &plan,
        "env-apply-prod",
        3,
        "2026-10-31 00:00:00",
        "karst-exec",
        Some("doris_prod"),
    );
    assert_eq!(reqs.len(), plan.steps.len());

    let silver_interval = reqs
        .iter()
        .find(|r| r.step_kind == "RunIntervalBatch" && r.model.ends_with("silver.orders"))
        .expect("silver interval step present");
    assert_eq!(
        task_queue_for_step("karst-exec", Some("etl_cg")),
        "karst-exec-etl_cg"
    );
    assert_eq!(silver_interval.task_queue, "karst-exec-etl_cg");
    assert_eq!(silver_interval.doris_profile.as_deref(), Some("doris_prod"));
    assert!(silver_interval.retry_safe);
    assert!(!is_retry_safe(karst_core::WriteSemantics::AppendMerge));

    let json = silver_interval.to_json();
    // Zero secrets invariant: only profile name, never credentials
    assert!(!json.contains("password"));
    let parsed = TemporalStepRequest::from_json(&json).expect("round-trip TemporalStepRequest");
    assert_eq!(&parsed, silver_interval);

    let state = SqliteStateStore::open_in_memory().unwrap();
    let snap_id = parsed.snapshot_id.as_deref().unwrap();
    let pm = plan
        .models
        .iter()
        .find(|m| m.fingerprints.snapshot_id == snap_id)
        .unwrap();
    state
        .put_snapshot(&karst_state::SnapshotRecord {
            snapshot_id: snap_id.to_string(),
            model_name: pm.name.clone(),
            data_hash: pm.fingerprints.data_hash.clone(),
            physical_hash: pm.fingerprints.physical_hash.clone(),
            meta_hash: pm.fingerprints.meta_hash.clone(),
            storage_kind: "iceberg".to_string(),
            physical_targets_json: String::new(),
            schema_json: String::new(),
            upstream_ids_json: String::new(),
            created_at: 1_793_404_800,
        })
        .unwrap();

    let mut mock_sql = MockSqlExecutor::new().with_connection_id(9123);
    let resp = execute_temporal_step(
        &parsed,
        &mut mock_sql,
        Some(&state),
        &project.audits,
        1_793_404_800,
    );
    assert_eq!(resp.status, "ok", "unexpected error: {:?}", resp.error);
    assert_eq!(resp.connection_id, Some(9123));
    assert!(mock_sql.executed_sql()[0].contains("wf=env-apply-prod"));

    // State interval recorded by execute_temporal_step
    let ivs = state.get_intervals(snap_id, "primary").unwrap();
    assert_eq!(ivs.ranges().len(), 1);

    // Cancel running step sends KILL QUERY
    cancel_temporal_step(&mut mock_sql, 9123).unwrap();
    assert_eq!(mock_sql.killed_ids(), &[9123]);
}

#[test]
fn custom_audit_definition_compiles_with_this_model() {
    let project = load_project(&lakehouse_root()).expect("lakehouse project loads");
    assert!(
        project
            .audits
            .iter()
            .any(|a| a.name.value == "positive_revenue"),
        "expected example positive_revenue custom audit"
    );

    let sql = compile_audit_sql(
        "lakehouse.mesh__silver.orders__abc",
        "positive_revenue()",
        &project.audits,
    )
    .expect("custom audit compiles");
    assert!(sql.contains("FROM lakehouse.mesh__silver.orders__abc"));
    assert!(sql.contains("avg_item_price < 0"));
    assert!(!sql.contains("@this_model"));

    let built_in = compile_audit_sql(
        "lakehouse.mesh__silver.orders__abc",
        "accepted_values(status, 'ok', 'paid')",
        &project.audits,
    )
    .unwrap();
    assert!(built_in.contains("status NOT IN ('ok', 'paid')"));
}

#[test]
fn temporal_gc_sweep_drops_expired_unreferenced_snapshots() {
    let state = SqliteStateStore::open_in_memory().expect("in-memory sqlite");
    state
        .put_snapshot(&SnapshotRecord {
            snapshot_id: "deadbeef_old".to_string(),
            model_name: "gold.old_tbl".to_string(),
            data_hash: "d0".to_string(),
            physical_hash: "p0".to_string(),
            meta_hash: "m0".to_string(),
            storage_kind: "doris_internal".to_string(),
            physical_targets_json: "primary:doris_internal:internal.mesh__gold.old_tbl__deadbeef"
                .to_string(),
            schema_json: String::new(),
            upstream_ids_json: String::new(),
            created_at: 1_000,
        })
        .unwrap();

    let mut mock_sql = MockSqlExecutor::new();
    let req = TemporalStepRequest {
        plan_id: "gc_plan".to_string(),
        workflow_id: "wf-gc-dev".to_string(),
        env_name: "dev".to_string(),
        expected_env_epoch: 0,
        step_id: "gc-dev".to_string(),
        step_kind: "gc_sweep".to_string(),
        model: String::new(),
        doris_profile: None,
        compute_group: None,
        concurrency_group: None,
        task_queue: "karst-env-apply".to_string(),
        depends_on: Vec::new(),
        write_semantics: "ddl".to_string(),
        retry_safe: true,
        sql: String::new(),
        physical_table: None,
        audit_expr: None,
        tier: Some("3".to_string()),
        start_ts: None,
        end_ts: None,
        snapshot_id: None,
        plan_json: None,
    };

    let resp = execute_temporal_step(&req, &mut mock_sql, Some(&state), &[], 1_793_404_800);
    assert_eq!(resp.status, "ok");
    assert_eq!(resp.rows_affected, 1);
    let executed = mock_sql.executed_sql();
    assert!(executed
        .iter()
        .any(|s| s.contains("DROP TABLE IF EXISTS internal.mesh__gold.old_tbl__deadbeef;")));
}

#[test]
fn evict_hot_partitions_enforces_watermark_invariant_in_local_and_temporal() {
    let project = load_project(&lakehouse_root()).expect("lakehouse project loads");
    let mut ctx = MacroContext::default_for_env("prod", "");
    ctx.start_ts = "2026-10-30 00:00:00".to_string();
    ctx.end_ts = "2026-10-31 00:00:00".to_string();

    let mut opts = karst_core::PlanOptions {
        evict_hot_before: Some("2026-10-31 00:00:00".to_string()),
        ..karst_core::PlanOptions::default()
    };
    opts.view_cutoffs.insert(
        "prod_ml.lakehouse.analytics.events".to_string(),
        "2026-10-31 00:00:00".to_string(),
    );

    let plan = karst_core::build_dry_run_plan_with_options(&project, "prod", &ctx, None, &opts)
        .expect("plan with eviction succeeds");
    let state = SqliteStateStore::open_in_memory().expect("in-memory sqlite");
    let mut mock_sql = MockSqlExecutor::new();
    let cfg = ExecutionConfig {
        env_name: "prod".to_string(),
        view_cutoff_ts: "2026-10-31 00:00:00".to_string(),
        strategy: EnvStrategyKind::DorisView,
        fail_fast_on_audit: true,
        now_ts: 1_793_404_800,
        expires_at: None,
        temporal_workflow_id: None,
        preserve_unselected_bindings: false,
        alter_poll: None,
    };

    let report = execute_plan_locally(&project, &plan, &mut mock_sql, &state, &cfg)
        .expect("valid eviction succeeds");
    assert!(report.succeeded);
    assert!(mock_sql.executed_sql().iter().any(|s| s
        .contains("DELETE FROM internal.mesh__analytics.events__")
        && s.contains("WHERE event_ts < '2026-10-31 00:00:00';")));

    // Premature eviction past view_cutoff_ts must fail in both LocalExecutor and Temporal runner
    let mut bad_opts = opts;
    bad_opts.evict_hot_before = Some("2026-11-05 00:00:00".to_string());
    let bad_plan =
        karst_core::build_dry_run_plan_with_options(&project, "prod", &ctx, None, &bad_opts)
            .expect("plan builds");

    let mut bad_sql = MockSqlExecutor::new();
    let err = execute_plan_locally(&project, &bad_plan, &mut bad_sql, &state, &cfg).unwrap_err();
    assert!(err.contains("exceeds view_cutoff_ts"));
    assert!(!bad_sql
        .executed_sql()
        .iter()
        .any(|s| s.contains("DELETE FROM internal.mesh__analytics.events__")));

    let step_reqs = extract_temporal_step_requests(
        &project,
        &bad_plan,
        "wf-evict-test",
        report.new_env_epoch.unwrap(),
        "2026-10-31 00:00:00",
        "karst-env-apply",
        None,
    );
    let evict_req = step_reqs
        .iter()
        .find(|r| r.step_kind == "EvictHotPartitions")
        .expect("EvictHotPartitions request present");
    let mut t_sql = MockSqlExecutor::new();
    let t_resp = execute_temporal_step(evict_req, &mut t_sql, Some(&state), &[], 1_793_404_900);
    assert_eq!(t_resp.status, "non_retryable");
    assert!(t_resp
        .error
        .as_deref()
        .unwrap_or("")
        .contains("exceeds view_cutoff_ts"));
    assert!(t_sql.executed_sql().is_empty());
}

#[test]
fn rollback_environment_swaps_views_and_advances_epoch_to_previous_plan() {
    let mut project = load_project(&lakehouse_root()).expect("lakehouse project loads");
    let mut ctx = MacroContext::default_for_env("prod", "");
    ctx.start_ts = "2026-10-30 00:00:00".to_string();
    ctx.end_ts = "2026-10-31 00:00:00".to_string();

    let state = SqliteStateStore::open_in_memory().expect("in-memory sqlite");

    // Apply v1 -> env_epoch 1
    let plan_v1 = build_dry_run_plan(&project, "prod", &ctx).expect("v1 plan succeeds");
    let v1_bindings: std::collections::BTreeMap<String, String> = plan_v1
        .models
        .iter()
        .map(|m| (m.name.clone(), m.fingerprints.snapshot_id.clone()))
        .collect();
    let v1_gold_tbl = plan_v1
        .models
        .iter()
        .find(|m| m.name.ends_with("orders_daily_mv"))
        .unwrap()
        .physical_targets[0]
        .table_fqn
        .clone();

    let mut mock_v1 = MockSqlExecutor::new();
    let r1 = execute_plan_locally(
        &project,
        &plan_v1,
        &mut mock_v1,
        &state,
        &ExecutionConfig {
            env_name: "prod".to_string(),
            view_cutoff_ts: "2026-10-31 00:00:00".to_string(),
            strategy: EnvStrategyKind::DorisView,
            fail_fast_on_audit: true,
            now_ts: 1_793_404_800,
            expires_at: None,
            temporal_workflow_id: None,
            preserve_unselected_bindings: false,
            alter_poll: None,
        },
    )
    .expect("v1 apply succeeds");
    assert_eq!(r1.new_env_epoch, Some(1));

    // Mutate gold_orders_mv query -> v2 with a distinct snapshot_id -> env_epoch 2
    let gold_idx = project
        .models
        .iter()
        .position(|m| m.canonical_name.table == "orders_daily_mv")
        .unwrap();
    let mutated_sql = std::fs::read_to_string(&project.models[gold_idx].path)
        .unwrap()
        .replace("'confirmed' AS status", "'shipped' AS status");
    let parsed_v2 = parse_file(&mutated_sql);
    assert!(parsed_v2.diagnostics.is_empty());
    if let karst_syntax::ast::FileItem::Model(mdef) = parsed_v2.value.into_iter().next().unwrap() {
        project.models[gold_idx].def = *mdef;
    }

    let plan_v2 = build_dry_run_plan(&project, "prod", &ctx).expect("v2 plan succeeds");
    assert_ne!(plan_v2.plan_id, plan_v1.plan_id);
    let mut mock_v2 = MockSqlExecutor::new();
    let r2 = execute_plan_locally(
        &project,
        &plan_v2,
        &mut mock_v2,
        &state,
        &ExecutionConfig {
            env_name: "prod".to_string(),
            view_cutoff_ts: "2026-10-31 00:00:00".to_string(),
            strategy: EnvStrategyKind::DorisView,
            fail_fast_on_audit: true,
            now_ts: 1_793_404_900,
            expires_at: None,
            temporal_workflow_id: None,
            preserve_unselected_bindings: false,
            alter_poll: None,
        },
    )
    .expect("v2 apply succeeds");
    assert_eq!(r2.new_env_epoch, Some(2));

    // Rollback without specifying --to-plan selects plan_v1 and advances epoch to 3
    let mut mock_rb = MockSqlExecutor::new();
    let rb = rollback_environment(
        &mut mock_rb,
        &state,
        &RollbackConfig {
            env_name: "prod".to_string(),
            target_plan_id: None,
            strategy: EnvStrategyKind::DorisView,
            now_ts: 1_793_405_000,
        },
    )
    .expect("rollback succeeds");

    assert_eq!(rb.to_plan_id, plan_v1.plan_id);
    assert_eq!(rb.new_env_epoch, 3);
    assert_eq!(rb.bindings_restored, plan_v1.models.len());
    assert!(mock_rb
        .executed_sql()
        .iter()
        .any(|s| s.contains("CREATE OR REPLACE VIEW") && s.contains(&v1_gold_tbl)));

    let restored_bindings = state.get_environment_bindings("prod").unwrap();
    for b in restored_bindings {
        assert_eq!(v1_bindings.get(&b.model_name), Some(&b.snapshot_id));
    }
}

#[test]
fn state_aware_incremental_planning_skips_filled_intervals_and_applies_lookback() {
    let project = load_project(&lakehouse_root()).expect("lakehouse project loads");
    let state = SqliteStateStore::open_in_memory().expect("in-memory sqlite");

    let silver_fqn = "prod_ml.lakehouse.silver.orders";
    let events_fqn = "prod_ml.lakehouse.analytics.events";

    // 1. Plan & execute [2026-10-28, 2026-10-30): silver_orders=2 daily batches, analytics.events=48 hourly batches
    let mut ctx_initial = MacroContext::default_for_env("prod", "");
    ctx_initial.start_ts = "2026-10-28 00:00:00".to_string();
    ctx_initial.end_ts = "2026-10-30 00:00:00".to_string();

    let mut opts1 = karst_core::PlanOptions::default();
    populate_state_plan_options(
        &project,
        "prod",
        &ctx_initial,
        None,
        &state,
        false,
        &mut opts1,
    )
    .expect("populate initial opts");
    let plan1 =
        karst_core::build_dry_run_plan_with_options(&project, "prod", &ctx_initial, None, &opts1)
            .expect("plan1 builds");

    let count_batches = |plan: &karst_core::ExecutionPlan, model: &str| -> usize {
        plan.steps
            .iter()
            .filter(|s| matches!(s, karst_core::PlanStep::RunIntervalBatch(b) if b.model == model))
            .count()
    };
    assert_eq!(count_batches(&plan1, silver_fqn), 2);
    assert_eq!(count_batches(&plan1, events_fqn), 48);

    let mut mock_sql = MockSqlExecutor::new();
    let report = execute_plan_locally(
        &project,
        &plan1,
        &mut mock_sql,
        &state,
        &ExecutionConfig {
            env_name: "prod".to_string(),
            view_cutoff_ts: "2026-10-30 00:00:00".to_string(),
            strategy: EnvStrategyKind::DorisView,
            fail_fast_on_audit: true,
            now_ts: 1_793_404_800,
            expires_at: None,
            temporal_workflow_id: None,
            preserve_unselected_bindings: false,
            alter_poll: None,
        },
    )
    .expect("plan1 execution succeeds");
    assert!(report.succeeded);

    // 2. Re-plan identical window -> analytics.events (lookback=0) emits 0 batches
    let mut opts_same = karst_core::PlanOptions::default();
    populate_state_plan_options(
        &project,
        "prod",
        &ctx_initial,
        None,
        &state,
        false,
        &mut opts_same,
    )
    .expect("populate repeat opts");
    let plan_same = karst_core::build_dry_run_plan_with_options(
        &project,
        "prod",
        &ctx_initial,
        None,
        &opts_same,
    )
    .expect("repeat plan builds");
    assert_eq!(count_batches(&plan_same, events_fqn), 0);

    // 3. Extend window by 1 day [2026-10-28, 2026-10-31):
    //    - analytics.events skips filled 48h and emits only the 24 new hours
    //    - silver_orders (lookback 2) emits 2 batches (Oct 29..30 lookback + Oct 30..31 new), skipping Oct 28..29
    let mut ctx_ext = MacroContext::default_for_env("prod", "");
    ctx_ext.start_ts = "2026-10-28 00:00:00".to_string();
    ctx_ext.end_ts = "2026-10-31 00:00:00".to_string();

    let mut opts_ext = karst_core::PlanOptions::default();
    populate_state_plan_options(
        &project,
        "prod",
        &ctx_ext,
        None,
        &state,
        false,
        &mut opts_ext,
    )
    .expect("populate extended opts");
    let plan_ext =
        karst_core::build_dry_run_plan_with_options(&project, "prod", &ctx_ext, None, &opts_ext)
            .expect("extended plan builds");
    assert_eq!(count_batches(&plan_ext, events_fqn), 24);
    assert_eq!(count_batches(&plan_ext, silver_fqn), 2);

    // 4. --restate over [2026-10-28, 2026-10-30) re-emits all 48 hourly batches for analytics.events
    let mut opts_restate = karst_core::PlanOptions::default();
    populate_state_plan_options(
        &project,
        "prod",
        &ctx_initial,
        None,
        &state,
        true,
        &mut opts_restate,
    )
    .expect("populate restate opts");
    let plan_restate = karst_core::build_dry_run_plan_with_options(
        &project,
        "prod",
        &ctx_initial,
        None,
        &opts_restate,
    )
    .expect("restate plan builds");
    assert_eq!(count_batches(&plan_restate, events_fqn), 48);
}

#[test]
fn partial_apply_with_preserve_unselected_bindings_keeps_other_env_models_intact() {
    let project = load_project(&lakehouse_root()).expect("lakehouse project loads");
    let ctx = MacroContext::default_for_env("dev", "");
    let state = SqliteStateStore::open_in_memory().expect("in-memory sqlite");

    // 1. Full apply -> epoch 1 with all 3 models
    let full_plan = build_dry_run_plan(&project, "dev", &ctx).expect("full plan builds");
    let mut mock_sql = MockSqlExecutor::new();
    let r1 = execute_plan_locally(
        &project,
        &full_plan,
        &mut mock_sql,
        &state,
        &ExecutionConfig {
            env_name: "dev".to_string(),
            view_cutoff_ts: "2026-10-31 00:00:00".to_string(),
            strategy: EnvStrategyKind::DorisView,
            fail_fast_on_audit: true,
            now_ts: 1_793_404_800,
            expires_at: None,
            temporal_workflow_id: None,
            preserve_unselected_bindings: false,
            alter_poll: None,
        },
    )
    .expect("full apply succeeds");
    assert_eq!(r1.new_env_epoch, Some(1));
    assert_eq!(state.get_environment_bindings("dev").unwrap().len(), 3);

    // 2. Partial `--select orders_daily_mv` apply with preserve_unselected_bindings=true -> epoch 2 keeps all 3 bindings
    let sel_opts = karst_core::PlanOptions {
        model_selectors: vec!["orders_daily_mv".to_string()],
        ..karst_core::PlanOptions::default()
    };
    let partial_plan =
        karst_core::build_dry_run_plan_with_options(&project, "dev", &ctx, None, &sel_opts)
            .expect("partial plan builds");
    assert_eq!(partial_plan.models.len(), 1);

    let r2 = execute_plan_locally(
        &project,
        &partial_plan,
        &mut mock_sql,
        &state,
        &ExecutionConfig {
            env_name: "dev".to_string(),
            view_cutoff_ts: "2026-10-31 00:00:00".to_string(),
            strategy: EnvStrategyKind::DorisView,
            fail_fast_on_audit: true,
            now_ts: 1_793_404_900,
            expires_at: None,
            temporal_workflow_id: None,
            preserve_unselected_bindings: true,
            alter_poll: None,
        },
    )
    .expect("partial apply succeeds");
    assert_eq!(r2.new_env_epoch, Some(2));
    let bindings = state.get_environment_bindings("dev").unwrap();
    assert_eq!(bindings.len(), 3);
    assert!(bindings
        .iter()
        .any(|b| b.model_name == "prod_ml.lakehouse.analytics.events"));
}

#[test]
fn temporal_promote_environment_enforces_expected_env_epoch_fencing() {
    let project = load_project(&lakehouse_root()).expect("lakehouse project loads");
    let ctx = MacroContext::default_for_env("prod", "");
    let plan = build_dry_run_plan(&project, "prod", &ctx).expect("plan builds");
    let state = SqliteStateStore::open_in_memory().expect("in-memory sqlite");

    let mut init_sql = MockSqlExecutor::new();
    let report = execute_plan_locally(
        &project,
        &plan,
        &mut init_sql,
        &state,
        &ExecutionConfig {
            env_name: "prod".to_string(),
            view_cutoff_ts: "2026-10-31 00:00:00".to_string(),
            strategy: EnvStrategyKind::DorisView,
            fail_fast_on_audit: true,
            now_ts: 1_793_404_800,
            expires_at: None,
            temporal_workflow_id: None,
            preserve_unselected_bindings: false,
            alter_poll: None,
        },
    )
    .expect("initial apply succeeds");
    assert_eq!(report.new_env_epoch, Some(1));

    let stale_reqs = extract_temporal_step_requests(
        &project,
        &plan,
        "wf-stale-promote",
        0,
        "2026-10-31 00:00:00",
        "karst-env-apply",
        None,
    );
    let stale_promote = stale_reqs
        .iter()
        .find(|r| r.step_kind == "PromoteEnvironment")
        .expect("PromoteEnvironment request");
    let mut blocked_sql = MockSqlExecutor::new();
    let resp_stale = execute_temporal_step(
        stale_promote,
        &mut blocked_sql,
        Some(&state),
        &[],
        1_793_404_900,
    );
    assert_eq!(resp_stale.status, "non_retryable");
    assert!(resp_stale
        .error
        .as_deref()
        .unwrap_or("")
        .contains("epoch mismatch"));
    assert!(blocked_sql.executed_sql().is_empty());

    let fresh_reqs = extract_temporal_step_requests(
        &project,
        &plan,
        "wf-fresh-promote",
        1,
        "2026-10-31 00:00:00",
        "karst-env-apply",
        None,
    );
    let fresh_promote = fresh_reqs
        .iter()
        .find(|r| r.step_kind == "PromoteEnvironment")
        .expect("PromoteEnvironment request");
    let mut ok_sql = MockSqlExecutor::new();
    let resp_ok =
        execute_temporal_step(fresh_promote, &mut ok_sql, Some(&state), &[], 1_793_404_900);
    assert_eq!(
        resp_ok.status, "ok",
        "unexpected error: {:?}",
        resp_ok.error
    );
    assert!(!ok_sql.executed_sql().is_empty());
}

#[test]
fn online_alter_from_ddl_dir_emits_alter_step_and_polls_doris_until_finished() {
    let parsed = parse_file(
        r#"
MODEL (
  name lakehouse.raw.items,
  kind FULL,
  storage DORIS (
    key DUPLICATE (id),
    distributed_by HASH(id) BUCKETS 4,
    indexes (INDEX idx_tag (tag) USING INVERTED)
  )
);

SELECT
  CAST(1 AS BIGINT) AS id,
  CASE WHEN 1 = 1 THEN 'ok' END AS tag
FROM lakehouse.bronze.orders_raw;
"#,
    );
    assert!(parsed.diagnostics.is_empty());
    let karst_syntax::ast::FileItem::Model(model_def) = parsed.value.into_iter().next().unwrap()
    else {
        panic!("expected Model");
    };
    let canonical_name =
        karst_semantics::CanonicalTableRef::resolve(&model_def.header.name, Some("ml"), None, None)
            .unwrap();
    let loaded = karst_core::LoadedModel {
        path: PathBuf::from("models/items.sql"),
        canonical_name,
        def: *model_def,
        source: String::new(),
    };
    let project = karst_core::LoadedProject {
        root: PathBuf::from("."),
        config: karst_core::ProjectConfig::default(),
        catalog: karst_semantics::CatalogSnapshot::default(),
        macros: karst_core::MacroRegistry::default(),
        models: vec![loaded],
        audits: Vec::new(),
        effective_vars: std::collections::BTreeMap::new(),
    };

    let tmp_dir = std::env::temp_dir().join(format!("karst_exec_ddl_dir_{}", std::process::id()));
    std::fs::create_dir_all(&tmp_dir).unwrap();
    std::fs::write(
        tmp_dir.join("items.sql"),
        "CREATE TABLE lakehouse.raw.items (\n\
           id BIGINT\n\
         )\n\
         DUPLICATE KEY(id)\n\
         DISTRIBUTED BY HASH(id) BUCKETS 4;\n",
    )
    .unwrap();

    let ctx = MacroContext::default_for_env("dev", "");
    let baseline = build_dry_run_plan(&project, "dev", &ctx).expect("baseline plan succeeds");
    let mut opts = karst_core::PlanOptions::default();
    let warnings =
        populate_online_alters_from_ddl_dir(&project, &baseline, &tmp_dir, &mut opts).unwrap();
    assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");

    let model_fqn = "ml.lakehouse.raw.items";
    let alters = opts.online_alters.get(model_fqn).expect("online alters");
    assert!(alters
        .iter()
        .any(|s| s.contains("ADD COLUMN tag STRING NULL")));
    assert!(alters.iter().any(|s| s.contains("ADD INDEX idx_tag")));

    let plan = karst_core::build_dry_run_plan_with_options(&project, "dev", &ctx, None, &opts)
        .expect("plan with online alters succeeds");
    let alter_pos = plan
        .steps
        .iter()
        .position(|s| matches!(s, karst_core::PlanStep::AlterPhysicalTable { .. }))
        .unwrap();
    let refresh_pos = plan
        .steps
        .iter()
        .position(|s| matches!(s, karst_core::PlanStep::RunFullRefresh(_)))
        .unwrap();
    assert!(alter_pos < refresh_pos);

    let poll_cfg = AlterPollConfig {
        max_attempts: 3,
        poll_interval_ms: 0,
    };

    // 1. Poll transitions RUNNING -> FINISHED and succeeds
    let mut mock_ok = MockSqlExecutor::new();
    mock_ok.push_response(QueryResult::default()); // CREATE TABLE
    mock_ok.push_response(QueryResult::default()); // ALTER TABLE ADD COLUMN
    mock_ok.push_response(QueryResult {
        columns: vec!["State".to_string(), "Msg".to_string()],
        rows: vec![vec![Some("RUNNING".to_string()), Some(String::new())]],
        ..QueryResult::default()
    });
    mock_ok.push_response(QueryResult {
        columns: vec!["State".to_string(), "Msg".to_string()],
        rows: vec![vec![Some("FINISHED".to_string()), Some(String::new())]],
        ..QueryResult::default()
    });

    let state = SqliteStateStore::open_in_memory().unwrap();
    let report = execute_plan_locally(
        &project,
        &plan,
        &mut mock_ok,
        &state,
        &ExecutionConfig {
            env_name: "dev".to_string(),
            view_cutoff_ts: "2026-10-31 00:00:00".to_string(),
            strategy: EnvStrategyKind::DorisView,
            fail_fast_on_audit: true,
            now_ts: 1_793_404_800,
            expires_at: None,
            temporal_workflow_id: None,
            preserve_unselected_bindings: false,
            alter_poll: Some(poll_cfg),
        },
    )
    .expect("execution with ALTER polling succeeds");
    assert!(report.succeeded);
    assert!(mock_ok
        .executed_sql()
        .iter()
        .any(|s| s.contains("SHOW ALTER TABLE COLUMN")));

    // 2. CANCELLED ALTER job aborts before PromoteEnvironment runs
    let mut mock_cancel = MockSqlExecutor::new();
    mock_cancel.push_response(QueryResult::default());
    mock_cancel.push_response(QueryResult::default());
    mock_cancel.push_response(QueryResult {
        columns: vec!["State".to_string(), "Msg".to_string()],
        rows: vec![vec![
            Some("CANCELLED".to_string()),
            Some("aborted by user".to_string()),
        ]],
        ..QueryResult::default()
    });
    let state2 = SqliteStateStore::open_in_memory().unwrap();
    let err = execute_plan_locally(
        &project,
        &plan,
        &mut mock_cancel,
        &state2,
        &ExecutionConfig {
            env_name: "dev".to_string(),
            view_cutoff_ts: "2026-10-31 00:00:00".to_string(),
            strategy: EnvStrategyKind::DorisView,
            fail_fast_on_audit: true,
            now_ts: 1_793_404_800,
            expires_at: None,
            temporal_workflow_id: None,
            preserve_unselected_bindings: false,
            alter_poll: Some(poll_cfg),
        },
    )
    .unwrap_err();
    assert!(err.contains("cancelled"), "unexpected error: {err}");
    assert!(state2.get_environment("dev").unwrap().is_none());

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn temporal_export_and_exec_all_steps_promotes_fresh_state_store_end_to_end() {
    let project = load_project(&lakehouse_root()).expect("lakehouse project loads");
    let ctx = MacroContext::default_for_env("prod", "");
    let plan = build_dry_run_plan(&project, "prod", &ctx).expect("plan builds");
    let step_reqs = extract_temporal_step_requests(
        &project,
        &plan,
        "wf-e2e-prod",
        0,
        "2026-10-31 00:00:00",
        "karst-env-apply",
        None,
    );

    let state = SqliteStateStore::open_in_memory().expect("in-memory sqlite");
    let mut mock_sql = MockSqlExecutor::new();

    for req in &step_reqs {
        let wire = req.to_json();
        let decoded =
            TemporalStepRequest::from_json(&wire).expect("TemporalStepRequest JSON round-trip");
        let resp = execute_temporal_step(
            &decoded,
            &mut mock_sql,
            Some(&state),
            &project.audits,
            1_793_404_800,
        );
        assert_eq!(
            resp.status, "ok",
            "step `{}` ({}) failed: {:?}",
            decoded.step_id, decoded.step_kind, resp.error
        );
    }

    let env_rec = state
        .get_environment("prod")
        .unwrap()
        .expect("prod environment created");
    assert_eq!(env_rec.env_epoch, 1);
    assert_eq!(
        env_rec.active_plan_id.as_deref(),
        Some(plan.plan_id.as_str())
    );

    let bindings = state.get_environment_bindings("prod").unwrap();
    assert_eq!(bindings.len(), 3);
    for b in &bindings {
        let snap = state
            .get_snapshot(&b.snapshot_id)
            .unwrap()
            .expect("full snapshot stored");
        assert!(!snap.data_hash.is_empty());
        assert!(!snap.schema_json.is_empty());
    }

    let plan_rec = state
        .get_plan(&plan.plan_id)
        .unwrap()
        .expect("plan recorded");
    assert_eq!(plan_rec.status, "applied");
    assert_eq!(
        plan_rec.temporal_workflow_id.as_deref(),
        Some("wf-e2e-prod")
    );

    let silver_snap = &plan
        .models
        .iter()
        .find(|m| m.name.ends_with("silver.orders"))
        .unwrap()
        .fingerprints
        .snapshot_id;
    let events_snap = &plan
        .models
        .iter()
        .find(|m| m.name.ends_with("analytics.events"))
        .unwrap()
        .fingerprints
        .snapshot_id;
    assert!(!state
        .get_intervals(silver_snap, "primary")
        .unwrap()
        .is_empty());
    assert!(!state.get_intervals(events_snap, "hot").unwrap().is_empty());
}

#[test]
fn temporal_custom_audit_executes_standalone_without_project_context() {
    let mut project = load_project(&lakehouse_root()).expect("lakehouse project loads");
    let custom_model_src = "MODEL (\n\
          name lakehouse.silver.orders,\n\
          kind FULL,\n\
          audits (positive_revenue())\n\
        );\n\
        SELECT 1 AS order_id, 10.0 AS avg_item_price;";
    let parsed_item = parse_file(custom_model_src)
        .value
        .into_iter()
        .next()
        .expect("parsed model");
    let karst_syntax::FileItem::Model(mdef) = parsed_item else {
        panic!("expected Model");
    };
    let silver = project
        .models
        .iter_mut()
        .find(|m| m.canonical_name.display_fqn().ends_with("silver.orders"))
        .expect("silver.orders model");
    silver.def.header.audits = mdef.header.audits;

    let ctx = MacroContext::default_for_env("dev", "");
    let plan = build_dry_run_plan(&project, "dev", &ctx).expect("plan builds");
    let step_reqs = extract_temporal_step_requests(
        &project,
        &plan,
        "wf-custom-audit",
        0,
        "2026-10-31 00:00:00",
        "karst-env-apply",
        None,
    );
    let audit_req = step_reqs
        .iter()
        .find(|r| {
            r.step_kind == "RunAudit" && r.audit_expr.as_deref() == Some("positive_revenue()")
        })
        .expect("custom RunAudit step exported");
    assert!(
        audit_req.sql.contains("avg_item_price < 0"),
        "expected pre-compiled custom audit SQL, got: {}",
        audit_req.sql
    );
    let wire = audit_req.to_json();
    let decoded = TemporalStepRequest::from_json(&wire).expect("decode audit request");

    // 1. Standalone execution with custom_audits = &[] passes when 0 violating rows returned
    let mut mock_pass = MockSqlExecutor::new();
    let pass_resp = execute_temporal_step(&decoded, &mut mock_pass, None, &[], 1_793_404_800);
    assert_eq!(pass_resp.status, "ok", "err: {:?}", pass_resp.error);
    assert_eq!(pass_resp.audit_passed, Some(true));
    assert!(
        mock_pass
            .executed_sql()
            .iter()
            .any(|s| s.contains("avg_item_price < 0")),
        "executed SQL missing compiled audit predicate: {:?}",
        mock_pass.executed_sql()
    );

    // 2. Standalone execution marks violating rows as non_retryable failure
    let mut mock_fail = MockSqlExecutor::new();
    mock_fail.push_response(QueryResult {
        columns: vec!["order_id".to_string(), "avg_item_price".to_string()],
        rows: vec![vec![Some("42".to_string()), Some("-5.0".to_string())]],
        ..QueryResult::default()
    });
    let fail_resp = execute_temporal_step(&decoded, &mut mock_fail, None, &[], 1_793_404_800);
    assert_eq!(fail_resp.status, "non_retryable");
    assert_eq!(fail_resp.audit_passed, Some(false));
    assert_eq!(fail_resp.rows_affected, 1);
}

#[test]
fn templated_unit_tests_and_live_ddl_dir_interpolate_project_vars() {
    use std::collections::BTreeMap;

    use karst_core::load_project_with_vars;
    use karst_exec::load_project_tests_with_vars;

    let mt_root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/multi_tenant");
    let mut vars = BTreeMap::new();
    vars.insert("TENANT_SLUG".to_string(), "acme".to_string());
    vars.insert("TENANT_BUCKETS".to_string(), "16".to_string());

    let project = load_project_with_vars(&mt_root, Some("dev"), &vars)
        .expect("multi_tenant project loads with vars");
    let specs = load_project_tests_with_vars(&mt_root, &project.effective_vars)
        .expect("templated test spec loads");
    assert_eq!(specs.len(), 1);
    assert_eq!(specs[0].model, "internal.tenant_acme.silver_patients");

    let sql = render_model_test_sql(&project, &specs[0]).expect("render templated unit test");
    assert!(
        sql.contains("internal_tenant_acme_patients"),
        "expected CTE alias for tenant_acme.patients: {sql}"
    );
    assert!(sql.contains("MRN-001"), "expected mock row in SQL: {sql}");

    let tmp_dir = std::env::temp_dir().join(format!("karst_exec_tpl_ddl_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();
    std::fs::write(
        tmp_dir.join("silver_patients.sql"),
        "CREATE TABLE internal.tenant_${TENANT_SLUG}.silver_patients (\n\
           patient_id VARCHAR(64) NOT NULL,\n\
           mrn VARCHAR(64) NOT NULL,\n\
           patient_status VARCHAR(32) NOT NULL,\n\
           updated_at DATETIME(3) NOT NULL\n\
         ) ENGINE=OLAP\n\
         UNIQUE KEY(patient_id)\n\
         DISTRIBUTED BY HASH(patient_id) BUCKETS ${TENANT_BUCKETS};\n",
    )
    .unwrap();

    let ctx = MacroContext::default_for_env("dev", "");
    let baseline = build_dry_run_plan(&project, "dev", &ctx).expect("baseline plan succeeds");
    let mut opts = karst_core::PlanOptions::default();
    let warnings =
        populate_online_alters_from_ddl_dir(&project, &baseline, &tmp_dir, &mut opts).unwrap();
    assert!(warnings.is_empty(), "expected NoDrift match: {warnings:?}");
    assert!(opts.online_alters.is_empty());

    // Mismatched templated column triggers interpolated drift warning on `internal.tenant_acme.silver_patients`
    std::fs::write(
        tmp_dir.join("silver_patients.sql"),
        "CREATE TABLE internal.tenant_${TENANT_SLUG}.silver_patients (\n\
           patient_id VARCHAR(64) NOT NULL,\n\
           mrn VARCHAR(64) NOT NULL,\n\
           patient_status VARCHAR(32) NOT NULL\n\
         ) ENGINE=OLAP\n\
         UNIQUE KEY(patient_id)\n\
         DISTRIBUTED BY HASH(patient_id) BUCKETS ${TENANT_BUCKETS};\n",
    )
    .unwrap();
    let drift_warnings =
        populate_online_alters_from_ddl_dir(&project, &baseline, &tmp_dir, &mut opts).unwrap();
    let _ = std::fs::remove_dir_all(&tmp_dir);
    assert_eq!(drift_warnings.len(), 1);
    assert!(
        drift_warnings[0].contains("internal.tenant_acme.silver_patients")
            && drift_warnings[0].contains("updated_at"),
        "got {drift_warnings:?}"
    );
}

#[test]
fn temporal_step_requests_preserve_depends_on_and_cancel_by_tag_kills_matching_queries() {
    use karst_exec::{cancel_temporal_step_by_tag, format_connected_event};

    let project = load_project(&lakehouse_root()).expect("lakehouse project loads");
    let ctx = MacroContext::default_for_env("prod", "");
    let plan = build_dry_run_plan(&project, "prod", &ctx).expect("plan succeeds");
    let requests = extract_temporal_step_requests(
        &project,
        &plan,
        "env-apply-prod",
        0,
        "2026-10-31 00:00:00",
        "karst-env-apply",
        None,
    );

    let promote = requests
        .iter()
        .find(|r| r.step_kind == "PromoteEnvironment")
        .expect("promote step");
    assert!(!promote.depends_on.is_empty());
    let round_trip = TemporalStepRequest::from_json(&promote.to_json()).unwrap();
    assert_eq!(round_trip.depends_on, promote.depends_on);

    let evt = format_connected_event("s1", Some(4242), "/* karst: wf=w1 step=s1 */");
    assert!(evt.contains("\"event\":\"connected\""));
    assert!(evt.contains("\"connection_id\":4242"));

    let mut mock = MockSqlExecutor::new();
    mock.push_response(QueryResult {
        columns: vec!["Id".to_string(), "User".to_string(), "Info".to_string()],
        rows: vec![
            vec![
                Some("101".to_string()),
                Some("karst".to_string()),
                Some("/* karst: wf=w1 step=s1 */ INSERT INTO t SELECT * FROM src".to_string()),
            ],
            vec![
                Some("102".to_string()),
                Some("karst".to_string()),
                Some("/* karst: wf=w1 step=s1 */ SHOW FULL PROCESSLIST".to_string()),
            ],
            vec![
                Some("103".to_string()),
                Some("other".to_string()),
                Some("SELECT 1".to_string()),
            ],
        ],
        ..QueryResult::default()
    });

    let killed = cancel_temporal_step_by_tag(&mut mock, "wf=w1 step=s1").unwrap();
    assert_eq!(killed, vec![101]);
    assert_eq!(mock.killed_ids(), vec![101]);
}

fn single_model_project(sql: &str, path: &str) -> karst_core::LoadedProject {
    let parsed = parse_file(sql);
    assert!(
        parsed.diagnostics.is_empty(),
        "model parse errors: {:?}",
        parsed.diagnostics
    );
    let karst_syntax::ast::FileItem::Model(model_def) = parsed.value.into_iter().next().unwrap()
    else {
        panic!("expected Model");
    };
    let canonical_name =
        karst_semantics::CanonicalTableRef::resolve(&model_def.header.name, Some("ml"), None, None)
            .unwrap();
    let loaded = karst_core::LoadedModel {
        path: PathBuf::from(path),
        canonical_name,
        def: *model_def,
        source: sql.to_string(),
    };
    let mut project = karst_core::LoadedProject {
        root: PathBuf::from("."),
        config: karst_core::ProjectConfig::default(),
        catalog: karst_semantics::CatalogSnapshot::default(),
        macros: karst_core::MacroRegistry::default(),
        models: vec![loaded],
        audits: Vec::new(),
        effective_vars: std::collections::BTreeMap::new(),
    };
    project.config.default_metalake = Some("ml".to_string());
    project
}

#[test]
fn forward_only_reuses_physical_table_carries_intervals_and_only_runs_new_windows() {
    use karst_state::parse_utc_timestamp;

    let sql_v1 = r#"
MODEL (
  name lakehouse.silver.events,
  kind INCREMENTAL_BY_TIME_RANGE (time_column ds, batch_size '1 DAY'),
  storage DORIS (
    key DUPLICATE (id),
    distributed_by HASH(id) BUCKETS 4
  )
);

SELECT
  CAST(id AS BIGINT) AS id,
  CAST(ds AS DATETIME) AS ds
FROM lakehouse.bronze.events_raw
WHERE ds >= @start_ts AND ds < @end_ts;
"#;

    let project_v1 = single_model_project(sql_v1, "models/events.sql");
    let mut ctx_v1 = MacroContext::default_for_env("dev", "");
    ctx_v1.start_ts = "2026-10-01 00:00:00".to_string();
    ctx_v1.end_ts = "2026-10-03 00:00:00".to_string();

    let state = SqliteStateStore::open_in_memory().expect("in-memory state store");
    let mut opts_v1 = karst_core::PlanOptions::default();
    populate_state_plan_options(
        &project_v1,
        "dev",
        &ctx_v1,
        None,
        &state,
        false,
        &mut opts_v1,
    )
    .unwrap();
    let plan_v1 =
        karst_core::build_dry_run_plan_with_options(&project_v1, "dev", &ctx_v1, None, &opts_v1)
            .expect("v1 plan");
    let v1_snap_id = plan_v1.models[0].fingerprints.snapshot_id.clone();
    let v1_phys_table = plan_v1.models[0].physical_targets[0].table_fqn.clone();

    let mut mock_sql = MockSqlExecutor::new();
    let cfg = ExecutionConfig {
        env_name: "dev".to_string(),
        view_cutoff_ts: "2026-10-03 00:00:00".to_string(),
        strategy: EnvStrategyKind::DorisView,
        fail_fast_on_audit: true,
        now_ts: 1_793_404_800,
        expires_at: None,
        temporal_workflow_id: None,
        preserve_unselected_bindings: false,
        alter_poll: None,
    };
    let rep1 = execute_plan_locally(&project_v1, &plan_v1, &mut mock_sql, &state, &cfg).unwrap();
    assert!(rep1.succeeded);

    // v2 changes query logic & adds non-nullable literal column (normally BreakingBackfill),
    // but physical layout stays compatible. Under forward_only = true, it reuses physical table.
    let sql_v2 = r#"
MODEL (
  name lakehouse.silver.events,
  kind INCREMENTAL_BY_TIME_RANGE (time_column ds, batch_size '1 DAY'),
  storage DORIS (
    key DUPLICATE (id),
    distributed_by HASH(id) BUCKETS 4
  )
);

SELECT
  CAST(id AS BIGINT) AS id,
  CAST(ds AS DATETIME) AS ds,
  'v2' AS note
FROM lakehouse.bronze.events_raw
WHERE ds >= @start_ts AND ds < @end_ts;
"#;

    let project_v2 = single_model_project(sql_v2, "models/events.sql");
    let mut ctx_v2 = MacroContext::default_for_env("dev", "");
    ctx_v2.start_ts = "2026-10-01 00:00:00".to_string();
    ctx_v2.end_ts = "2026-10-04 00:00:00".to_string();

    let mut opts_v2 = karst_core::PlanOptions {
        forward_only: true,
        ..karst_core::PlanOptions::default()
    };
    populate_state_plan_options(
        &project_v2,
        "dev",
        &ctx_v2,
        None,
        &state,
        false,
        &mut opts_v2,
    )
    .unwrap();

    let model_fqn = "ml.lakehouse.silver.events";
    assert_eq!(
        opts_v2.change_categories.get(model_fqn).map(String::as_str),
        Some("forward_only")
    );
    assert_eq!(
        opts_v2.parent_snapshot_ids.get(model_fqn),
        Some(&v1_snap_id)
    );
    assert_eq!(
        opts_v2.interval_batches.get(model_fqn),
        Some(&vec![(
            "2026-10-03 00:00:00".to_string(),
            "2026-10-04 00:00:00".to_string()
        )])
    );

    let plan_v2 =
        karst_core::build_dry_run_plan_with_options(&project_v2, "dev", &ctx_v2, None, &opts_v2)
            .expect("v2 plan");
    assert!(!plan_v2
        .steps
        .iter()
        .any(|s| matches!(s, karst_core::PlanStep::CreatePhysicalTable { .. })));
    assert_eq!(
        plan_v2.models[0].physical_targets[0].table_fqn,
        v1_phys_table
    );

    let rep2 = execute_plan_locally(&project_v2, &plan_v2, &mut mock_sql, &state, &cfg).unwrap();
    assert!(rep2.succeeded);

    let v2_snap_id = &plan_v2.models[0].fingerprints.snapshot_id;
    assert_eq!(
        state.get_snapshot_change_meta(v2_snap_id).unwrap(),
        (Some("forward_only".to_string()), Some(v1_snap_id))
    );
    let ivs = state.get_intervals(v2_snap_id, "primary").unwrap();
    let expected = karst_state::TimeInterval::new(
        parse_utc_timestamp("2026-10-01 00:00:00").unwrap(),
        parse_utc_timestamp("2026-10-04 00:00:00").unwrap(),
    )
    .unwrap();
    assert_eq!(ivs.ranges(), &[expected], "intervals={ivs:?}");
}

#[test]
fn forward_only_rejects_immutable_physical_layout_mutation() {
    let sql_v1 = r#"
MODEL (
  name lakehouse.silver.events,
  kind FULL,
  storage DORIS (
    key DUPLICATE (id),
    distributed_by HASH(id) BUCKETS 4
  )
);
SELECT CAST(1 AS BIGINT) AS id FROM lakehouse.bronze.events_raw;
"#;
    let project_v1 = single_model_project(sql_v1, "models/events.sql");
    let ctx = MacroContext::default_for_env("dev", "");
    let state = SqliteStateStore::open_in_memory().unwrap();
    let plan_v1 = build_dry_run_plan(&project_v1, "dev", &ctx).unwrap();
    let mut mock_sql = MockSqlExecutor::new();
    let cfg = ExecutionConfig {
        env_name: "dev".to_string(),
        view_cutoff_ts: "2026-10-31 00:00:00".to_string(),
        strategy: EnvStrategyKind::DorisView,
        fail_fast_on_audit: true,
        now_ts: 1_793_404_800,
        expires_at: None,
        temporal_workflow_id: None,
        preserve_unselected_bindings: false,
        alter_poll: None,
    };
    execute_plan_locally(&project_v1, &plan_v1, &mut mock_sql, &state, &cfg).unwrap();

    // Changing bucket count (`distributed_by`) is an immutable physical layout mutation.
    let sql_v2 = r#"
MODEL (
  name lakehouse.silver.events,
  kind FULL,
  storage DORIS (
    key DUPLICATE (id),
    distributed_by HASH(id) BUCKETS 8
  )
);
SELECT CAST(1 AS BIGINT) AS id FROM lakehouse.bronze.events_raw;
"#;
    let project_v2 = single_model_project(sql_v2, "models/events.sql");
    let mut opts = karst_core::PlanOptions {
        forward_only: true,
        ..karst_core::PlanOptions::default()
    };
    let err = populate_state_plan_options(&project_v2, "dev", &ctx, None, &state, false, &mut opts)
        .expect_err("expected forward-only to reject immutable physical change");
    assert!(
        err.contains("forward-only rejected immutable physical change")
            && err.contains("distributed_by"),
        "unexpected error: {err}"
    );
}

#[test]
fn iceberg_branch_wap_prod_workflow_prepares_branch_audits_branch_and_fast_forwards() {
    let sql = r#"
MODEL (
  name lakehouse.silver.orders_wap,
  kind FULL,
  storage ICEBERG (catalog lakehouse),
  audits (not_null(id))
);
SELECT CAST(1 AS BIGINT) AS id FROM lakehouse.bronze.orders_raw;
"#;
    let project = single_model_project(sql, "models/orders_wap.sql");
    let ctx = MacroContext::default_for_env("prod", "");
    let opts = karst_core::PlanOptions {
        wap_branch: Some("wap_prod".to_string()),
        ..karst_core::PlanOptions::default()
    };
    let plan = karst_core::build_dry_run_plan_with_options(&project, "prod", &ctx, None, &opts)
        .expect("wap plan");

    let mut mock_sql = MockSqlExecutor::new();
    let state = SqliteStateStore::open_in_memory().unwrap();
    let cfg = ExecutionConfig {
        env_name: "prod".to_string(),
        view_cutoff_ts: "2026-10-31 00:00:00".to_string(),
        strategy: EnvStrategyKind::IcebergBranchWap {
            branch_prefix: "wap".to_string(),
        },
        fail_fast_on_audit: true,
        now_ts: 1_793_404_800,
        expires_at: None,
        temporal_workflow_id: None,
        preserve_unselected_bindings: false,
        alter_poll: None,
    };
    let report = execute_plan_locally(&project, &plan, &mut mock_sql, &state, &cfg).unwrap();
    assert!(report.succeeded);
    assert_eq!(report.new_env_epoch, Some(1));

    let executed = mock_sql.executed_sql().join("\n");
    assert!(
        executed.contains("CREATE OR REPLACE BRANCH wap_prod"),
        "missing PrepareWapBranch:\n{executed}"
    );
    assert!(
        executed.contains("INSERT OVERWRITE") && executed.contains("FOR BRANCH wap_prod"),
        "missing FOR BRANCH insert:\n{executed}"
    );
    assert!(
        executed.contains("@branch(wap_prod)"),
        "missing branch-scoped audit:\n{executed}"
    );
    assert!(
        executed.contains("FAST FORWARD 'main' TO 'wap_prod'"),
        "missing FAST FORWARD:\n{executed}"
    );
    assert!(
        executed.contains("CREATE OR REPLACE TAG wap_prod_epoch_1"),
        "missing rollback tag:\n{executed}"
    );
}
