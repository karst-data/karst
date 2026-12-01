use std::path::PathBuf;

use karst_adapter_doris::{MockSqlExecutor, QueryResult};
use karst_core::{build_dry_run_plan, load_project, MacroContext};
use karst_exec::{
    cancel_temporal_step, compile_audit_sql, execute_plan_locally, execute_temporal_step,
    extract_temporal_step_requests, is_retry_safe, load_project_tests, render_model_test_sql,
    run_model_test, task_queue_for_step, EnvStrategyKind, ExecutionConfig, StepStatus,
    TemporalStepRequest,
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
        task_queue: "karst-env-apply".to_string(),
        write_semantics: "ddl".to_string(),
        retry_safe: true,
        sql: String::new(),
        physical_table: None,
        audit_expr: None,
        tier: Some("3".to_string()),
        start_ts: None,
        end_ts: None,
        snapshot_id: None,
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
