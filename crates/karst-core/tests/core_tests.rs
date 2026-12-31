use std::collections::BTreeMap;
use std::path::PathBuf;

use karst_core::{
    build_dag, build_dry_run_plan, build_dry_run_plan_with_options, build_project_lineage,
    compute_fingerprints, expand_query, load_project, parse_batch_size_secs, render_plan_sql,
    sha256_hex, trace_column_lineage, validate_project, LoadedModel, LoadedProject, MacroContext,
    MacroRegistry, PlanOptions, PlanStep, ProjectConfig, WriteSemantics,
};
use karst_semantics::{CanonicalTableRef, CatalogSnapshot};
use karst_syntax::ast::FileItem;
use karst_syntax::{parse_file, parse_query};

fn make_loaded_model(sql: &str, default_catalog: Option<&str>) -> LoadedModel {
    let parsed = parse_file(sql);
    assert!(
        parsed.diagnostics.is_empty(),
        "unexpected parse diagnostics: {:?}",
        parsed.diagnostics
    );
    let FileItem::Model(def) = parsed.value.into_iter().next().expect("expected model") else {
        panic!("expected FileItem::Model");
    };
    let canonical_name =
        CanonicalTableRef::resolve(&def.header.name, Some("ml"), default_catalog, None).unwrap();
    LoadedModel {
        path: PathBuf::from("inline.sql"),
        canonical_name,
        def: *def,
        source: sql.to_string(),
    }
}

#[test]
fn sha256_matches_nist_abc_vector() {
    assert_eq!(
        sha256_hex(b"abc"),
        "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
}

#[test]
fn plans_lakehouse_example_end_to_end() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/lakehouse");
    let project = load_project(&root).expect("example lakehouse should load cleanly");
    assert_eq!(project.config.project_name, "lakehouse");
    assert_eq!(project.models.len(), 3);
    assert_eq!(project.macros.len(), 1);

    let ctx = MacroContext::default_for_env("prod", "");
    let plan = build_dry_run_plan(&project, "prod", &ctx).expect("dry run plan should succeed");

    // Topological order: silver_orders must appear before orders_daily_mv
    let silver_idx = plan
        .topo_order
        .iter()
        .position(|n| n.ends_with("lakehouse.silver.orders"))
        .expect("silver_orders in topo_order");
    let mv_idx = plan
        .topo_order
        .iter()
        .position(|n| n.ends_with("internal.gold.orders_daily_mv"))
        .expect("orders_daily_mv in topo_order");
    assert!(silver_idx < mv_idx);

    // Macro @safe_div expanded inside silver_orders
    let silver_model = plan
        .models
        .iter()
        .find(|m| m.name.ends_with("lakehouse.silver.orders"))
        .unwrap();
    let expanded_sql = silver_model.expanded_sql.as_deref().unwrap();
    assert!(expanded_sql.contains("CASE WHEN item_count = 0 OR item_count IS NULL"));
    assert!(!expanded_sql.contains("@safe_div"));
    assert!(!expanded_sql.contains("@start_ts"));
    assert_eq!(silver_model.compute_group.as_deref(), Some("etl_cg"));

    // Expected step types: OffloadHotToCold, RefreshMaterializedView, RunAudit before PromoteEnvironment
    assert!(plan
        .steps
        .iter()
        .any(|s| matches!(s, PlanStep::OffloadHotToCold { .. })));
    assert!(plan
        .steps
        .iter()
        .any(|s| matches!(s, PlanStep::RefreshMaterializedView { .. })));

    let last_audit = plan
        .steps
        .iter()
        .rposition(|s| matches!(s, PlanStep::RunAudit { .. }))
        .expect("expected RunAudit step");
    let promote_pos = plan
        .steps
        .iter()
        .position(|s| matches!(s, PlanStep::PromoteEnvironment { .. }))
        .expect("expected PromoteEnvironment step");
    assert!(last_audit < promote_pos);

    let json = plan.to_json();
    assert!(json.contains("\"plan_id\":"));
    assert!(json.contains("\"topo_order\":"));
    assert!(json.contains("\"steps\":"));
}

#[test]
fn execution_only_hint_leaves_data_hash_and_snapshot_unchanged() {
    let base_sql = r#"
MODEL (name lakehouse.silver.m, kind FULL, storage ICEBERG (partition_by (days(ts))));
SELECT /*+ SET_VAR(exec_mem_limit = '4G') */ id, ts FROM raw.t;
"#;
    let tuned_sql = r#"
MODEL (name lakehouse.silver.m, kind FULL, storage ICEBERG (partition_by (days(ts))));
SELECT /*+ SET_VAR(exec_mem_limit = '16G'), BROADCAST */ id, ts FROM raw.t;
"#;
    let semantic_sql = r#"
MODEL (name lakehouse.silver.m, kind FULL, storage ICEBERG (partition_by (days(ts))));
SELECT /*+ SET_VAR(time_zone = 'UTC') */ id, ts FROM raw.t;
"#;

    let m_base = make_loaded_model(base_sql, Some("lakehouse"));
    let m_tuned = make_loaded_model(tuned_sql, Some("lakehouse"));
    let m_sem = make_loaded_model(semantic_sql, Some("lakehouse"));

    let regs = MacroRegistry::default();
    let up = BTreeMap::new();

    let fp_base = compute_fingerprints(&m_base, m_base.def.query.as_ref(), &[], &regs, &up);
    let fp_tuned = compute_fingerprints(&m_tuned, m_tuned.def.query.as_ref(), &[], &regs, &up);
    let fp_sem = compute_fingerprints(&m_sem, m_sem.def.query.as_ref(), &[], &regs, &up);

    assert_eq!(fp_base.data_hash, fp_tuned.data_hash);
    assert_eq!(fp_base.snapshot_id, fp_tuned.snapshot_id);
    assert_ne!(fp_base.meta_hash, fp_tuned.meta_hash);

    assert_ne!(fp_base.data_hash, fp_sem.data_hash);
    assert_ne!(fp_base.snapshot_id, fp_sem.snapshot_id);
}

#[test]
fn transitive_upstream_hash_propagates_downstream() {
    let m_up_v1 = make_loaded_model(
        "MODEL (name lakehouse.bronze.up, kind FULL); SELECT 1 AS id;",
        Some("lakehouse"),
    );
    let m_up_v2 = make_loaded_model(
        "MODEL (name lakehouse.bronze.up, kind FULL); SELECT 2 AS id;",
        Some("lakehouse"),
    );
    let m_down = make_loaded_model(
        "MODEL (name lakehouse.silver.down, kind FULL); SELECT id FROM lakehouse.bronze.up;",
        Some("lakehouse"),
    );

    let regs = MacroRegistry::default();
    let fp_up1 = compute_fingerprints(
        &m_up_v1,
        m_up_v1.def.query.as_ref(),
        &[],
        &regs,
        &BTreeMap::new(),
    );
    let fp_up2 = compute_fingerprints(
        &m_up_v2,
        m_up_v2.def.query.as_ref(),
        &[],
        &regs,
        &BTreeMap::new(),
    );

    let mut map1 = BTreeMap::new();
    map1.insert(m_up_v1.canonical_name.clone(), fp_up1.data_hash);
    let mut map2 = BTreeMap::new();
    map2.insert(m_up_v2.canonical_name.clone(), fp_up2.data_hash);

    let fp_down1 = compute_fingerprints(&m_down, m_down.def.query.as_ref(), &[], &regs, &map1);
    let fp_down2 = compute_fingerprints(&m_down, m_down.def.query.as_ref(), &[], &regs, &map2);

    assert_ne!(fp_down1.data_hash, fp_down2.data_hash);
    assert_ne!(fp_down1.snapshot_id, fp_down2.snapshot_id);
}

#[test]
fn conditional_if_macro_expands_by_environment() {
    let q = parse_query("SELECT @if(@env = 'prod', 100, 10) AS sample_pct FROM raw.events;")
        .value
        .unwrap();
    let regs = MacroRegistry::default();

    let (prod_q, _) = expand_query(&q, &regs, &MacroContext::default_for_env("prod", "m")).unwrap();
    let (dev_q, _) = expand_query(&q, &regs, &MacroContext::default_for_env("dev", "m")).unwrap();

    assert_ne!(prod_q, dev_q);
}

#[test]
fn detects_dependency_cycles() {
    let a = make_loaded_model(
        "MODEL (name lakehouse.s.a, kind VIEW); SELECT * FROM lakehouse.s.b;",
        Some("lakehouse"),
    );
    let b = make_loaded_model(
        "MODEL (name lakehouse.s.b, kind VIEW); SELECT * FROM lakehouse.s.a;",
        Some("lakehouse"),
    );
    let config = ProjectConfig {
        default_metalake: Some("ml".to_string()),
        default_catalog: Some("lakehouse".to_string()),
        ..ProjectConfig::default()
    };
    let project = LoadedProject {
        root: PathBuf::from("."),
        config,
        catalog: CatalogSnapshot::default(),
        macros: MacroRegistry::default(),
        models: vec![a, b],
        audits: Vec::new(),
        effective_vars: BTreeMap::new(),
    };
    let err = build_dag(&project).unwrap_err();
    assert!(err[0].contains("cycle"));
}

#[test]
fn validates_iceberg_overwrite_alignment_and_hybrid_retention() {
    let unsafe_iceberg = make_loaded_model(
        r#"
MODEL (
  name lakehouse.s.bad_ice,
  kind INCREMENTAL_BY_TIME_RANGE (time_column ts, batch_size 1 HOUR),
  storage ICEBERG (partition_by (days(ts)))
);
SELECT ts FROM raw.t;
"#,
        Some("lakehouse"),
    );
    let safe_iceberg = make_loaded_model(
        r#"
MODEL (
  name lakehouse.s.good_ice,
  kind INCREMENTAL_BY_TIME_RANGE (time_column ts, batch_size 1 DAY),
  storage ICEBERG (partition_by (days(ts)))
);
SELECT ts FROM raw.t;
"#,
        Some("lakehouse"),
    );
    let safe_hybrid = make_loaded_model(
        r#"
MODEL (
  name lakehouse.s.good_hyb,
  kind INCREMENTAL_BY_TIME_RANGE (time_column ts, batch_size 1 HOUR),
  storage HYBRID_TIERED (
    watermark_column ts,
    write_mode HOT_FIRST,
    offload_after 1 DAY,
    retain_hot 30 DAYS,
    hot DORIS (key DUPLICATE (ts), distributed_by HASH(ts) BUCKETS AUTO),
    cold ICEBERG (partition_by (days(ts)))
  )
);
SELECT ts FROM raw.t;
"#,
        Some("lakehouse"),
    );
    let bad_retention_hybrid = make_loaded_model(
        r#"
MODEL (
  name lakehouse.s.bad_ret,
  kind INCREMENTAL_BY_TIME_RANGE (time_column ts, batch_size 1 HOUR),
  storage HYBRID_TIERED (
    watermark_column ts,
    write_mode HOT_FIRST,
    offload_after 1 DAY,
    retain_hot 12 HOURS,
    hot DORIS (key DUPLICATE (ts), distributed_by HASH(ts) BUCKETS AUTO),
    cold ICEBERG (partition_by (days(ts)))
  )
);
SELECT ts FROM raw.t;
"#,
        Some("lakehouse"),
    );

    let p_bad = LoadedProject {
        root: PathBuf::from("."),
        config: ProjectConfig::default(),
        catalog: CatalogSnapshot::default(),
        macros: MacroRegistry::default(),
        models: vec![unsafe_iceberg],
        audits: Vec::new(),
        effective_vars: BTreeMap::new(),
    };
    assert!(!validate_project(&p_bad).is_empty());

    let p_good = LoadedProject {
        root: PathBuf::from("."),
        config: ProjectConfig::default(),
        catalog: CatalogSnapshot::default(),
        macros: MacroRegistry::default(),
        models: vec![safe_iceberg, safe_hybrid],
        audits: Vec::new(),
        effective_vars: BTreeMap::new(),
    };
    assert!(validate_project(&p_good).is_empty());

    let p_ret = LoadedProject {
        root: PathBuf::from("."),
        config: ProjectConfig::default(),
        catalog: CatalogSnapshot::default(),
        macros: MacroRegistry::default(),
        models: vec![bad_retention_hybrid],
        audits: Vec::new(),
        effective_vars: BTreeMap::new(),
    };
    assert!(!validate_project(&p_ret).is_empty());
}

#[test]
fn validates_colocate_with_bucket_and_key_consistency() {
    let m1 = make_loaded_model(
        r#"
MODEL (
  name internal.gold.a,
  kind FULL,
  storage DORIS (
    key DUPLICATE (user_id),
    distributed_by HASH(user_id) BUCKETS 16,
    colocate_with 'grp_user'
  )
);
SELECT 1 AS user_id;
"#,
        Some("internal"),
    );
    let m2 = make_loaded_model(
        r#"
MODEL (
  name internal.gold.b,
  kind FULL,
  storage DORIS (
    key DUPLICATE (user_id),
    distributed_by HASH(user_id) BUCKETS 32,
    colocate_with 'grp_user'
  )
);
SELECT 1 AS user_id;
"#,
        Some("internal"),
    );

    let project = LoadedProject {
        root: PathBuf::from("."),
        config: ProjectConfig::default(),
        catalog: CatalogSnapshot::default(),
        macros: MacroRegistry::default(),
        models: vec![m1, m2],
        audits: Vec::new(),
        effective_vars: BTreeMap::new(),
    };
    let errs = validate_project(&project);
    assert_eq!(errs.len(), 1);
    assert!(errs[0].contains("grp_user"));
}

#[test]
fn aggregate_key_incremental_uses_append_merge_write_semantics() {
    let agg = make_loaded_model(
        r#"
MODEL (
  name internal.gold.metrics_agg,
  kind INCREMENTAL_BY_TIME_RANGE (time_column dt, batch_size 1 DAY),
  storage DORIS (
    key AGGREGATE (dt, user_id),
    distributed_by HASH(user_id) BUCKETS AUTO
  )
);
SELECT dt, user_id, SUM(cnt) AS cnt FROM raw.events GROUP BY dt, user_id;
"#,
        Some("internal"),
    );
    let project = LoadedProject {
        root: PathBuf::from("."),
        config: ProjectConfig::default(),
        catalog: CatalogSnapshot::default(),
        macros: MacroRegistry::default(),
        models: vec![agg],
        audits: Vec::new(),
        effective_vars: BTreeMap::new(),
    };
    let plan =
        build_dry_run_plan(&project, "dev", &MacroContext::default_for_env("dev", "")).unwrap();
    assert_eq!(plan.models[0].write_semantics, WriteSemantics::AppendMerge);
}

#[test]
fn multi_hop_column_lineage_across_lakehouse_example() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/lakehouse");
    let project = load_project(&root).expect("lakehouse project should load");
    assert_eq!(project.catalog.tables.len(), 2);

    let dag = build_dag(&project).unwrap();
    let mut expanded = BTreeMap::new();
    for m in &project.models {
        if let Some(q) = &m.def.query {
            let ctx = MacroContext::default_for_env("prod", &m.canonical_name.display_fqn());
            let (eq, _) = expand_query(q, &project.macros, &ctx).unwrap();
            expanded.insert(m.canonical_name.clone(), eq);
        }
    }

    let lineage = build_project_lineage(&project, &dag, &expanded);
    let mv_ref = CanonicalTableRef {
        metalake: Some("prod_ml".to_string()),
        catalog: Some("internal".to_string()),
        schema: Some("gold".to_string()),
        table: "orders_daily_mv".to_string(),
    };
    let hops = trace_column_lineage(&lineage, &mv_ref, "total_avg_price");
    let sources: Vec<String> = hops
        .iter()
        .map(|h| format!("{}.{}", h.from_table.display_fqn(), h.from_column))
        .collect();

    assert!(sources.contains(&"prod_ml.lakehouse.silver.orders.avg_item_price".to_string()));
    assert!(sources.contains(&"prod_ml.lakehouse.bronze.orders_raw.net_revenue".to_string()));
    assert!(sources.contains(&"prod_ml.lakehouse.bronze.orders_raw.item_count".to_string()));

    let plan =
        build_dry_run_plan(&project, "prod", &MacroContext::default_for_env("prod", "")).unwrap();
    let silver = plan
        .models
        .iter()
        .find(|m| m.name == "prod_ml.lakehouse.silver.orders")
        .unwrap();
    assert_eq!(silver.output_columns.len(), 4);
    assert_eq!(
        silver.output_columns[0].data_type.as_deref(),
        Some("BIGINT")
    );
    assert!(plan.to_json().contains("\"output_columns\":"));
}

#[test]
fn select_star_expands_from_upstream_model_schema() {
    let up = make_loaded_model(
        "MODEL (name lakehouse.silver.up, kind FULL); SELECT CAST(1 AS BIGINT) AS id, 'ok' AS label;",
        Some("lakehouse"),
    );
    let down = make_loaded_model(
        "MODEL (name lakehouse.gold.down, kind FULL); SELECT * FROM lakehouse.silver.up;",
        Some("lakehouse"),
    );
    let config = ProjectConfig {
        default_metalake: Some("ml".to_string()),
        default_catalog: Some("lakehouse".to_string()),
        ..ProjectConfig::default()
    };
    let project = LoadedProject {
        root: PathBuf::from("."),
        config,
        catalog: CatalogSnapshot::default(),
        macros: MacroRegistry::default(),
        models: vec![up, down],
        audits: Vec::new(),
        effective_vars: BTreeMap::new(),
    };

    let plan =
        build_dry_run_plan(&project, "dev", &MacroContext::default_for_env("dev", "")).unwrap();
    let down_model = plan
        .models
        .iter()
        .find(|m| m.name == "ml.lakehouse.gold.down")
        .unwrap();
    let sql = down_model.expanded_sql.as_deref().unwrap();
    assert!(!sql.contains("SELECT\n  *"));
    assert!(sql.contains("id"));
    assert!(sql.contains("label"));
    assert_eq!(down_model.output_columns.len(), 2);
}

#[test]
fn rejects_illegal_inferred_output_type_for_iceberg_target() {
    let bad = make_loaded_model(
        r#"
MODEL (
  name lakehouse.silver.bad_types,
  kind FULL,
  storage ICEBERG (properties ('format-version' = '2'))
);
SELECT CAST(1 AS LARGEINT) AS big_id, BITMAP_UNION(b) AS bm FROM raw.t;
"#,
        Some("lakehouse"),
    );
    let project = LoadedProject {
        root: PathBuf::from("."),
        config: ProjectConfig::default(),
        catalog: CatalogSnapshot::default(),
        macros: MacroRegistry::default(),
        models: vec![bad],
        audits: Vec::new(),
        effective_vars: BTreeMap::new(),
    };
    let errs =
        build_dry_run_plan(&project, "dev", &MacroContext::default_for_env("dev", "")).unwrap_err();
    assert!(errs.iter().any(|e| e.contains("LARGEINT")));
    assert!(errs.iter().any(|e| e.contains("BITMAP")));
}

#[test]
fn renders_lakehouse_plan_and_round_trips_through_doris_parser() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/lakehouse");
    let project = load_project(&root).expect("lakehouse project should load");
    let plan =
        build_dry_run_plan(&project, "prod", &MacroContext::default_for_env("prod", "")).unwrap();
    let rendered = render_plan_sql(&project, &plan, "2026-10-31 00:00:00");
    assert!(!rendered.is_empty());

    let combined: String = rendered
        .iter()
        .map(|s| s.sql.as_str())
        .collect::<Vec<_>>()
        .join("\n");

    assert!(combined.contains("INSERT OVERWRITE TABLE"));
    assert!(combined.contains("WITH LABEL karst_"));
    assert!(combined.contains("(order_id, customer_id, order_ts, avg_item_price)"));
    assert!(combined.contains("CREATE MATERIALIZED VIEW IF NOT EXISTS"));
    assert!(combined.contains("REFRESH MATERIALIZED VIEW"));
    assert!(combined.contains("CREATE OR REPLACE VIEW"));
    assert!(combined.contains("UNION ALL"));
    assert!(combined.contains("WHERE event_ts >= '2026-10-31 00:00:00'"));

    let reparsed = parse_file(&combined);
    assert!(
        reparsed.diagnostics.is_empty(),
        "rendered SQL failed round-trip parse: {:?}\nSQL:\n{combined}",
        reparsed.diagnostics
    );
}

#[test]
fn scd_type_2_synthesizes_lifecycle_columns_and_renders_close_and_insert_sql() {
    let scd = make_loaded_model(
        r#"
MODEL (
  name analytics.dim_customers,
  kind SCD_TYPE_2 (unique_key (customer_id), updated_at updated_at),
  storage DORIS (
    key DUPLICATE (customer_id, valid_from),
    distributed_by HASH(customer_id) BUCKETS 4
  )
);
SELECT
  CAST(1 AS BIGINT) AS customer_id,
  'alice' AS customer_name,
  CAST('2026-11-30 00:00:00' AS DATETIME(6)) AS updated_at
FROM raw.customers;
"#,
        Some("internal"),
    );
    let project = LoadedProject {
        root: PathBuf::from("."),
        config: ProjectConfig::default(),
        catalog: CatalogSnapshot::default(),
        macros: MacroRegistry::default(),
        models: vec![scd],
        audits: Vec::new(),
        effective_vars: BTreeMap::new(),
    };

    let ctx = MacroContext::default_for_env("prod", "");
    let plan = build_dry_run_plan(&project, "prod", &ctx).expect("SCD_TYPE_2 plan succeeds");
    assert_eq!(plan.models[0].write_semantics, WriteSemantics::UpsertMoW);
    let col_names: Vec<&str> = plan.models[0]
        .output_columns
        .iter()
        .map(|c| c.name.as_str())
        .collect();
    assert_eq!(
        col_names,
        vec![
            "customer_id",
            "customer_name",
            "updated_at",
            "valid_from",
            "valid_to",
            "is_current"
        ]
    );

    let rendered = render_plan_sql(&project, &plan, "2026-11-30 00:00:00");
    let refresh_sql: String = rendered
        .iter()
        .filter(|r| r.step_id.starts_with("refresh_"))
        .map(|r| r.sql.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(refresh_sql.contains(
        "_close (customer_id, customer_name, updated_at, valid_from, valid_to, is_current)"
    ));
    assert!(refresh_sql.contains("JOIN ("));
    assert!(refresh_sql.contains("tgt.customer_id = src.customer_id"));
    assert!(refresh_sql.contains("WHERE tgt.is_current = TRUE"));
    assert!(refresh_sql.contains(
        "_insert (customer_id, customer_name, updated_at, valid_from, valid_to, is_current)"
    ));
    assert!(refresh_sql.contains("src.updated_at AS valid_from"));
    assert!(refresh_sql.contains("NULL AS valid_to"));
    assert!(refresh_sql.contains("TRUE AS is_current"));

    let reparsed = parse_file(&refresh_sql);
    assert!(
        reparsed.diagnostics.is_empty(),
        "SCD_TYPE_2 SQL failed round-trip parse: {:?}\nSQL:\n{refresh_sql}",
        reparsed.diagnostics
    );
}

#[test]
fn hybrid_tiered_backfill_routes_before_cutoff_to_cold_and_splits_straddling_intervals() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/lakehouse");
    let project = load_project(&root).expect("lakehouse project loads");
    let events_fqn = "prod_ml.lakehouse.analytics.events".to_string();

    // Case 1: entire backfill window sits strictly before view_cutoff_ts -> cold tier only, no offload
    let mut cold_only_ctx = MacroContext::default_for_env("prod", "");
    cold_only_ctx.start_ts = "2026-10-25 00:00:00".to_string();
    cold_only_ctx.end_ts = "2026-10-28 00:00:00".to_string();
    let mut opts = PlanOptions::default();
    opts.view_cutoffs
        .insert(events_fqn.clone(), "2026-10-30 00:00:00".to_string());

    let cold_plan = build_dry_run_plan_with_options(&project, "prod", &cold_only_ctx, None, &opts)
        .expect("cold-only backfill plan succeeds");
    let events_batches: Vec<_> = cold_plan
        .steps
        .iter()
        .filter_map(|s| match s {
            PlanStep::RunIntervalBatch(b) if b.model == events_fqn => Some(b),
            _ => None,
        })
        .collect();
    assert_eq!(events_batches.len(), 1);
    assert_eq!(events_batches[0].tier, "cold");
    assert_eq!(events_batches[0].start_ts, "2026-10-25 00:00:00");
    assert_eq!(events_batches[0].end_ts, "2026-10-28 00:00:00");
    assert!(!cold_plan
        .steps
        .iter()
        .any(|s| matches!(s, PlanStep::OffloadHotToCold { .. })));

    // Case 2: straddling window [2026-10-29, 2026-11-01) across cutoff 2026-10-30 -> splits cold + hot + offload + evict
    let mut split_ctx = MacroContext::default_for_env("prod", "");
    split_ctx.start_ts = "2026-10-29 00:00:00".to_string();
    split_ctx.end_ts = "2026-11-01 00:00:00".to_string();
    opts.evict_hot_before = Some("2026-10-30 00:00:00".to_string());

    let split_plan = build_dry_run_plan_with_options(&project, "prod", &split_ctx, None, &opts)
        .expect("split backfill plan succeeds");
    let split_batches: Vec<_> = split_plan
        .steps
        .iter()
        .filter_map(|s| match s {
            PlanStep::RunIntervalBatch(b) if b.model == events_fqn => Some(b),
            _ => None,
        })
        .collect();
    assert_eq!(split_batches.len(), 2);
    assert_eq!(split_batches[0].tier, "cold");
    assert_eq!(split_batches[0].start_ts, "2026-10-29 00:00:00");
    assert_eq!(split_batches[0].end_ts, "2026-10-30 00:00:00");
    assert!(split_batches[0].sql.contains("2026-10-29 00:00:00"));
    assert!(split_batches[0].sql.contains("2026-10-30 00:00:00"));
    assert_eq!(split_batches[1].tier, "hot");
    assert_eq!(split_batches[1].start_ts, "2026-10-30 00:00:00");
    assert_eq!(split_batches[1].end_ts, "2026-11-01 00:00:00");
    assert!(split_plan
        .steps
        .iter()
        .any(|s| matches!(s, PlanStep::OffloadHotToCold { .. })));

    let promote_pos = split_plan
        .steps
        .iter()
        .position(|s| matches!(s, PlanStep::PromoteEnvironment { .. }))
        .unwrap();
    let evict_pos = split_plan
        .steps
        .iter()
        .position(|s| matches!(s, PlanStep::EvictHotPartitions { .. }))
        .unwrap();
    assert!(promote_pos < evict_pos);
}

#[test]
fn seed_model_infers_csv_schema_hashes_contents_and_renders_sql() {
    let tmp = std::env::temp_dir().join(format!("karst_seed_test_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("seeds")).unwrap();
    let csv_path = tmp.join("seeds/rates.csv");
    std::fs::write(
        &csv_path,
        "currency,rate,active,note\nUSD,1.0,true,\"Base, USD\"\nEUR,0.92,true,\"Euro \"\"area\"\"\"\nJPY,150,false,\n",
    )
    .unwrap();

    let model_sql = r#"
MODEL (
  name lakehouse.raw.rates,
  kind SEED,
  path 'seeds/rates.csv',
  storage DORIS (
    key DUPLICATE (currency),
    distributed_by HASH(currency) BUCKETS 4
  )
);
"#;
    let model = make_loaded_model(model_sql, Some("lakehouse"));
    let project = LoadedProject {
        root: tmp.clone(),
        config: ProjectConfig::default(),
        catalog: CatalogSnapshot::default(),
        macros: MacroRegistry::default(),
        models: vec![model],
        audits: Vec::new(),
        effective_vars: BTreeMap::new(),
    };

    let ctx = MacroContext::default_for_env("dev", "");
    let plan1 = build_dry_run_plan(&project, "dev", &ctx).expect("seed plan succeeds");
    assert_eq!(plan1.models[0].write_semantics, WriteSemantics::FullReplace);
    let cols: Vec<(&str, Option<&str>, bool)> = plan1.models[0]
        .output_columns
        .iter()
        .map(|c| (c.name.as_str(), c.data_type.as_deref(), c.nullable))
        .collect();
    assert_eq!(
        cols,
        vec![
            ("currency", Some("STRING"), false),
            ("rate", Some("DOUBLE"), false),
            ("active", Some("BOOLEAN"), false),
            ("note", Some("STRING"), true),
        ]
    );
    assert!(plan1
        .steps
        .iter()
        .any(|s| matches!(s, PlanStep::LoadSeed { row_count: 3, .. })));

    let rendered = render_plan_sql(&project, &plan1, "");
    let seed_sql = rendered
        .iter()
        .find(|r| r.step_id.starts_with("seed_"))
        .expect("rendered seed SQL")
        .sql
        .clone();
    assert!(seed_sql.contains("INSERT OVERWRITE TABLE"));
    assert!(seed_sql.contains("WITH LABEL karst_"));
    assert!(seed_sql.contains("'Base, USD'"));
    assert!(seed_sql.contains("'Euro \"area\"'"));
    assert!(seed_sql.contains("NULL"));
    assert!(seed_sql.contains("UNION ALL"));
    let reparsed = parse_file(&seed_sql);
    assert!(
        reparsed.diagnostics.is_empty(),
        "seed SQL failed round-trip parse: {:?}\nSQL:\n{seed_sql}",
        reparsed.diagnostics
    );

    // Changing CSV rows changes data_hash and snapshot_id
    std::fs::write(
        &csv_path,
        "currency,rate,active,note\nUSD,1.0,true,\"Base, USD\"\n",
    )
    .unwrap();
    let plan2 = build_dry_run_plan(&project, "dev", &ctx).expect("updated seed plan succeeds");
    assert_ne!(
        plan1.models[0].fingerprints.data_hash,
        plan2.models[0].fingerprints.data_hash
    );
    assert_ne!(
        plan1.models[0].fingerprints.snapshot_id,
        plan2.models[0].fingerprints.snapshot_id
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn project_dag_renders_graphviz_dot_and_json() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/lakehouse");
    let project = load_project(&root).expect("lakehouse project loads");
    let dag = build_dag(&project).expect("DAG builds");

    let dot = dag.to_dot(&project);
    assert!(dot.starts_with("digraph karst_dag {"));
    assert!(dot.contains("shape=cylinder"));
    assert!(dot.contains(
        "\"prod_ml.lakehouse.bronze.orders_raw\" -> \"prod_ml.lakehouse.silver.orders\";"
    ));
    assert!(dot.contains(
        "\"prod_ml.lakehouse.silver.orders\" -> \"prod_ml.internal.gold.orders_daily_mv\";"
    ));

    let json = dag.to_json();
    assert!(json.contains("\"topo_order\": ["));
    assert!(json.contains("\"upstream_models\":"));
    assert!(json.contains("\"external_sources\":"));
}

#[test]
fn seed_schema_propagates_types_and_lineage_to_downstream_models() {
    let tmp = std::env::temp_dir().join(format!("karst_seed_lin_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(tmp.join("seeds")).unwrap();
    std::fs::write(
        tmp.join("seeds/tiers.csv"),
        "tier_id,multiplier\ngold,1.5\n",
    )
    .unwrap();

    let mut seed_model = make_loaded_model(
        r#"
MODEL (
  name lakehouse.raw.tiers,
  kind SEED,
  path 'seeds/tiers.csv',
  storage DORIS (key DUPLICATE (tier_id), distributed_by HASH(tier_id) BUCKETS 4)
);
"#,
        Some("lakehouse"),
    );
    seed_model.path = tmp.join("models/tiers.sql");

    let downstream = make_loaded_model(
        r#"
MODEL (
  name lakehouse.gold.tier_weights,
  kind FULL,
  storage DORIS (key DUPLICATE (tier_id), distributed_by HASH(tier_id) BUCKETS 4)
);
SELECT * FROM lakehouse.raw.tiers;
"#,
        Some("lakehouse"),
    );

    let config = ProjectConfig {
        default_metalake: Some("ml".to_string()),
        default_catalog: Some("lakehouse".to_string()),
        ..ProjectConfig::default()
    };
    let project = LoadedProject {
        root: tmp.clone(),
        config,
        catalog: CatalogSnapshot::default(),
        macros: MacroRegistry::default(),
        models: vec![seed_model, downstream],
        audits: Vec::new(),
        effective_vars: BTreeMap::new(),
    };

    let ctx = MacroContext::default_for_env("prod", "");
    let plan = build_dry_run_plan(&project, "prod", &ctx).expect("downstream seed plan succeeds");
    let gold = plan
        .models
        .iter()
        .find(|m| m.name == "ml.lakehouse.gold.tier_weights")
        .unwrap();
    assert!(gold.expanded_sql.as_deref().unwrap().contains("tier_id"));
    assert!(gold.expanded_sql.as_deref().unwrap().contains("multiplier"));
    assert_eq!(gold.output_columns.len(), 2);
    assert_eq!(gold.output_columns[0].data_type.as_deref(), Some("STRING"));
    assert_eq!(gold.output_columns[1].data_type.as_deref(), Some("DOUBLE"));

    let dag = build_dag(&project).unwrap();
    let lineage = build_project_lineage(&project, &dag, &BTreeMap::new());
    let gold_ref = CanonicalTableRef {
        metalake: Some("ml".to_string()),
        catalog: Some("lakehouse".to_string()),
        schema: Some("gold".to_string()),
        table: "tier_weights".to_string(),
    };
    let hops = trace_column_lineage(&lineage, &gold_ref, "multiplier");
    assert_eq!(hops.len(), 1);
    assert_eq!(hops[0].from_table.display_fqn(), "ml.lakehouse.raw.tiers");
    assert_eq!(hops[0].from_column, "multiplier");

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn online_alters_emit_alter_physical_table_step_before_refresh() {
    let model = make_loaded_model(
        r#"
MODEL (
  name lakehouse.gold.summary,
  kind FULL,
  storage DORIS (key DUPLICATE (id), distributed_by HASH(id) BUCKETS 4)
);
SELECT CAST(1 AS BIGINT) AS id;
"#,
        Some("lakehouse"),
    );
    let fqn = model.canonical_name.display_fqn();
    let project = LoadedProject {
        root: PathBuf::from("."),
        config: ProjectConfig::default(),
        catalog: CatalogSnapshot::default(),
        macros: MacroRegistry::default(),
        models: vec![model],
        audits: Vec::new(),
        effective_vars: BTreeMap::new(),
    };

    let mut opts = PlanOptions::default();
    opts.online_alters.insert(
        fqn.clone(),
        vec!["ALTER TABLE ml.lakehouse.gold.summary ADD COLUMN extra STRING".to_string()],
    );

    let plan = build_dry_run_plan_with_options(
        &project,
        "dev",
        &MacroContext::default_for_env("dev", ""),
        None,
        &opts,
    )
    .expect("plan with online alter builds");
    let alter_pos = plan
        .steps
        .iter()
        .position(|s| matches!(s, PlanStep::AlterPhysicalTable { .. }))
        .expect("AlterPhysicalTable step emitted");
    let refresh_pos = plan
        .steps
        .iter()
        .position(|s| matches!(s, PlanStep::RunFullRefresh(_)))
        .expect("RunFullRefresh step emitted");
    assert!(alter_pos < refresh_pos);
    assert!(plan.to_json().contains("\"type\": \"AlterPhysicalTable\""));

    let rendered = render_plan_sql(&project, &plan, "");
    assert!(rendered.iter().any(|r| {
        r.step_id.starts_with("alter_")
            && r.sql == "ALTER TABLE ml.lakehouse.gold.summary ADD COLUMN extra STRING;"
    }));
}

#[test]
fn incremental_snapshot_is_invariant_across_time_windows_and_splits_explicit_batches() {
    assert_eq!(parse_batch_size_secs("1 DAY"), Some(86_400));
    assert_eq!(parse_batch_size_secs("1 HOUR"), Some(3_600));
    assert_eq!(parse_batch_size_secs("15 MINUTES"), Some(900));
    assert_eq!(parse_batch_size_secs("2 WEEKS"), Some(1_209_600));
    assert_eq!(parse_batch_size_secs("30 SECONDS"), Some(30));
    assert_eq!(parse_batch_size_secs("0 DAY"), None);
    assert_eq!(parse_batch_size_secs("1 CENTURY"), None);

    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/lakehouse");
    let project = load_project(&root).expect("lakehouse project loads");

    let mut ctx1 = MacroContext::default_for_env("prod", "");
    ctx1.start_ts = "2026-10-28 00:00:00".to_string();
    ctx1.end_ts = "2026-10-29 00:00:00".to_string();

    let mut ctx2 = MacroContext::default_for_env("prod", "");
    ctx2.start_ts = "2026-10-29 00:00:00".to_string();
    ctx2.end_ts = "2026-10-30 00:00:00".to_string();

    let p1 = build_dry_run_plan(&project, "prod", &ctx1).expect("plan 1 succeeds");
    let p2 = build_dry_run_plan(&project, "prod", &ctx2).expect("plan 2 succeeds");
    assert_ne!(p1.plan_id, p2.plan_id);

    for model_name in [
        "prod_ml.lakehouse.silver.orders",
        "prod_ml.lakehouse.analytics.events",
    ] {
        let m1 = p1.models.iter().find(|m| m.name == model_name).unwrap();
        let m2 = p2.models.iter().find(|m| m.name == model_name).unwrap();
        assert_eq!(m1.fingerprints.data_hash, m2.fingerprints.data_hash);
        assert_eq!(m1.fingerprints.snapshot_id, m2.fingerprints.snapshot_id);
    }

    let mut opts = PlanOptions::default();
    opts.interval_batches.insert(
        "prod_ml.lakehouse.silver.orders".to_string(),
        vec![
            (
                "2026-10-28 00:00:00".to_string(),
                "2026-10-29 00:00:00".to_string(),
            ),
            (
                "2026-10-29 00:00:00".to_string(),
                "2026-10-30 00:00:00".to_string(),
            ),
        ],
    );
    opts.interval_batches
        .insert("prod_ml.lakehouse.analytics.events".to_string(), Vec::new());

    let batch_plan = build_dry_run_plan_with_options(&project, "prod", &ctx1, None, &opts)
        .expect("multi-batch plan succeeds");
    let silver_batches: Vec<_> = batch_plan
        .steps
        .iter()
        .filter_map(|s| match s {
            PlanStep::RunIntervalBatch(b) if b.model == "prod_ml.lakehouse.silver.orders" => {
                Some(b)
            }
            _ => None,
        })
        .collect();
    assert_eq!(silver_batches.len(), 2);
    assert!(silver_batches[0].sql.contains("2026-10-28 00:00:00"));
    assert!(silver_batches[1].sql.contains("2026-10-29 00:00:00"));
    assert!(silver_batches[1].sql.contains("2026-10-30 00:00:00"));

    let event_batches = batch_plan
        .steps
        .iter()
        .filter(|s| {
            matches!(
                s,
                PlanStep::RunIntervalBatch(b) if b.model == "prod_ml.lakehouse.analytics.events"
            )
        })
        .count();
    assert_eq!(event_batches, 0);
}

#[test]
fn model_subgraph_selection_preserves_upstream_hashes_and_filters_steps() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/lakehouse");
    let project = load_project(&root).expect("lakehouse project loads");
    let dag = build_dag(&project).expect("dag builds");

    let up_sel = dag
        .select_models(&["+orders_daily_mv".to_string()])
        .expect("+orders_daily_mv selects");
    let up_fqns: Vec<String> = dag
        .filter_subset(&up_sel)
        .topo_order
        .iter()
        .map(CanonicalTableRef::display_fqn)
        .collect();
    assert_eq!(
        up_fqns,
        vec![
            "prod_ml.lakehouse.silver.orders",
            "prod_ml.internal.gold.orders_daily_mv",
        ]
    );

    let down_sel = dag
        .select_models(&["silver.orders+".to_string()])
        .expect("silver.orders+ selects");
    assert_eq!(down_sel.len(), 2);
    assert!(dag.select_models(&["does_not_exist".to_string()]).is_err());

    let ctx = MacroContext::default_for_env("prod", "");
    let full_plan = build_dry_run_plan(&project, "prod", &ctx).expect("full plan succeeds");
    let full_mv = full_plan
        .models
        .iter()
        .find(|m| m.name == "prod_ml.internal.gold.orders_daily_mv")
        .unwrap();

    let sel_opts = PlanOptions {
        model_selectors: vec!["orders_daily_mv".to_string()],
        ..PlanOptions::default()
    };
    let sel_plan = build_dry_run_plan_with_options(&project, "prod", &ctx, None, &sel_opts)
        .expect("selected plan succeeds");
    assert_eq!(sel_plan.models.len(), 1);
    assert_eq!(
        sel_plan.models[0].name,
        "prod_ml.internal.gold.orders_daily_mv"
    );
    assert_eq!(
        sel_plan.models[0].fingerprints.data_hash,
        full_mv.fingerprints.data_hash
    );
    assert_eq!(
        sel_plan.models[0].fingerprints.snapshot_id,
        full_mv.fingerprints.snapshot_id
    );
    assert!(!sel_plan.steps.iter().any(|s| matches!(
        s,
        PlanStep::RunIntervalBatch(b)
            if b.model == "prod_ml.lakehouse.silver.orders"
                || b.model == "prod_ml.lakehouse.analytics.events"
    )));
}

#[test]
fn downstream_column_lineage_traces_impact_from_bronze_to_gold_mv() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/lakehouse");
    let project = load_project(&root).expect("lakehouse project loads");
    let dag = build_dag(&project).expect("dag builds");
    let mut expanded = BTreeMap::new();
    for m in &project.models {
        if let Some(q) = &m.def.query {
            let ctx = MacroContext::default_for_env("prod", &m.canonical_name.display_fqn());
            let (eq, _) = karst_core::expand_query(q, &project.macros, &ctx).expect("expand query");
            expanded.insert(m.canonical_name.clone(), eq);
        }
    }
    let lineage = build_project_lineage(&project, &dag, &expanded);
    let bronze_ref = CanonicalTableRef {
        metalake: Some("prod_ml".to_string()),
        catalog: Some("lakehouse".to_string()),
        schema: Some("bronze".to_string()),
        table: "orders_raw".to_string(),
    };
    let hops = karst_core::trace_downstream_column_lineage(&lineage, &bronze_ref, "net_revenue");
    assert!(
        hops.iter().any(|h| {
            h.from_table == bronze_ref
                && h.from_column.eq_ignore_ascii_case("net_revenue")
                && h.to_table.display_fqn() == "prod_ml.lakehouse.silver.orders"
                && h.to_column.eq_ignore_ascii_case("avg_item_price")
        }),
        "missing silver hop in {hops:?}"
    );
    assert!(
        hops.iter().any(|h| {
            h.from_table.display_fqn() == "prod_ml.lakehouse.silver.orders"
                && h.from_column.eq_ignore_ascii_case("avg_item_price")
                && h.to_table.display_fqn() == "prod_ml.internal.gold.orders_daily_mv"
                && h.to_column.eq_ignore_ascii_case("total_avg_price")
        }),
        "missing gold MV hop in {hops:?}"
    );
}

#[test]
fn project_vars_precedence_and_tenant_fingerprint_isolation() {
    use karst_core::load_project_with_vars;

    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/multi_tenant");

    // 1. Default (`dev`): TENANT_SLUG=demo, TENANT_BUCKETS=8
    let p_dev = load_project(&root).expect("dev multi_tenant loads");
    let ctx_dev = MacroContext::default_for_env("dev", "");
    let plan_dev = build_dry_run_plan(&p_dev, "dev", &ctx_dev).expect("dev plan succeeds");
    assert!(plan_dev
        .models
        .iter()
        .any(|m| m.name == "internal.tenant_demo.silver_patients"));
    let sql_dev = render_plan_sql(&p_dev, &plan_dev, "2026-12-01 00:00:00");
    assert!(sql_dev
        .iter()
        .any(|s| s.sql.contains("tenant_demo") && s.sql.contains("BUCKETS 8")));

    // 2. Prod environment override (`[environments.prod.vars]`): TENANT_SLUG=demo, TENANT_BUCKETS=32
    let no_cli = BTreeMap::new();
    let p_prod =
        load_project_with_vars(&root, Some("prod"), &no_cli).expect("prod multi_tenant loads");
    let ctx_prod = MacroContext::default_for_env("prod", "");
    let plan_prod = build_dry_run_plan(&p_prod, "prod", &ctx_prod).expect("prod plan succeeds");
    let sql_prod = render_plan_sql(&p_prod, &plan_prod, "2026-12-01 00:00:00");
    assert!(sql_prod
        .iter()
        .any(|s| s.sql.contains("tenant_demo") && s.sql.contains("BUCKETS 32")));

    // 3. CLI `--var` overrides `[vars]` and `[environments.<env>.vars]`: acme, buckets 16
    let mut cli_vars = BTreeMap::new();
    cli_vars.insert("TENANT_SLUG".to_string(), "acme".to_string());
    cli_vars.insert("TENANT_BUCKETS".to_string(), "16".to_string());
    let p_acme =
        load_project_with_vars(&root, Some("prod"), &cli_vars).expect("acme multi_tenant loads");
    let plan_acme = build_dry_run_plan(&p_acme, "prod", &ctx_prod).expect("acme plan succeeds");
    let m_demo = plan_dev
        .models
        .iter()
        .find(|m| m.name == "internal.tenant_demo.silver_patients")
        .unwrap();
    let m_acme = plan_acme
        .models
        .iter()
        .find(|m| m.name == "internal.tenant_acme.silver_patients")
        .unwrap();
    assert_ne!(
        m_demo.fingerprints.snapshot_id,
        m_acme.fingerprints.snapshot_id
    );
    let sql_acme = render_plan_sql(&p_acme, &plan_acme, "2026-12-01 00:00:00");
    assert!(sql_acme
        .iter()
        .any(|s| s.sql.contains("tenant_acme") && s.sql.contains("BUCKETS 16")));
}

#[test]
fn atlas_hcl_catalog_sync_parses_pg_tables_and_arrays() {
    use karst_core::{sync_catalog_from_atlas_hcl_str, AtlasHclSyncOptions};
    use karst_semantics::{DataType, StorageKind};

    let hcl = r#"
schema "tenant" {}
schema "modelregistry" {}

table "tenantservice__entitlements" {
  schema = schema.tenant
  column "singleton" {
    type    = boolean
    null    = false
    default = true
  }
  column "scopes" {
    type = sql("text[]")
    null = false
  }
  column "external_id" {
    type = uuid
    null = true
  }
  primary_key {
    columns = [column.singleton]
  }
  check "one_row" {
    expr = "singleton"
  }
}

table "model_versions" {
  schema = schema.modelregistry
  column "program_type_key" {
    null = false
    type = text
  }
  column "released_at" {
    null    = false
    type    = timestamptz
    default = sql("now()")
  }
}
"#;

    let mut vars = BTreeMap::new();
    vars.insert("TENANT_SLUG".to_string(), "acme".to_string());
    let opts = AtlasHclSyncOptions::default();
    let snap = sync_catalog_from_atlas_hcl_str(hcl, &vars, &opts).expect("atlas hcl parses");

    assert_eq!(snap.tables.len(), 2);
    let ent_key = CanonicalTableRef {
        metalake: None,
        catalog: Some("clinical_oltp".to_string()),
        schema: Some("tenant_acme".to_string()),
        table: "tenantservice__entitlements".to_string(),
    };
    let ent = snap.tables.get(&ent_key).expect("entitlements table");
    assert_eq!(ent.storage, StorageKind::Jdbc);
    assert!(ent.tags.contains("source:atlas_hcl"));
    assert_eq!(ent.columns.len(), 3);
    assert_eq!(ent.columns[0].name, "singleton");
    assert_eq!(ent.columns[0].data_type, DataType::Boolean);
    assert!(!ent.columns[0].nullable);
    assert_eq!(ent.columns[1].name, "scopes");
    assert_eq!(
        ent.columns[1].data_type,
        DataType::Array(Box::new(DataType::String))
    );
    assert_eq!(ent.columns[2].name, "external_id");
    assert_eq!(ent.columns[2].data_type, DataType::Uuid);
    assert!(ent.columns[2].nullable);

    let mv_key = CanonicalTableRef {
        metalake: None,
        catalog: Some("clinical_oltp".to_string()),
        schema: Some("modelregistry".to_string()),
        table: "model_versions".to_string(),
    };
    assert!(snap.tables.contains_key(&mv_key));
}

#[test]
fn proto_schema_catalog_sync_flattens_inline_nested_and_emits_dual_catalogs() {
    use karst_core::{sync_catalog_from_proto_sources, ProtoCatalogSyncOptions};
    use karst_semantics::{DataType, StorageKind};

    let common_proto = r#"
syntax = "proto3";
package azra.clinical.eligibility.v1;

message SkillProvenance {
  string skill_name = 1 [(azra.common.v1.column_meta) = {
    doris_type: "VARCHAR(64)"
    iceberg_type: "STRING"
  }];
  optional float skill_confidence = 2 [(azra.common.v1.column_meta) = {
    doris_type: "FLOAT"
    iceberg_type: "FLOAT"
  }];
}
"#;

    let table_proto = r#"
syntax = "proto3";
package azra.clinical.eligibility.v1;

message EligibilityCriterionResult {
  option (azra.common.v1.table_meta) = {
    table_name: "eligibility_criterion_results"
    database_scope: LAKEHOUSE_DATABASE_SCOPE_TENANT
    sync_tier: LAKEHOUSE_SYNC_TIER_WHOLE_TABLE
    partition_by_columns: ["event_month"]
    writer_service: "eligibility-worker"
    reader_services: ["cohort-explorer-wk", "shell-bff"]
  };

  string patient_id = 1 [
    (buf.validate.field) = { string: { min_len: 1 } },
    (azra.common.v1.column_meta) = {
      doris_type: "VARCHAR(64)"
      iceberg_type: "STRING"
      nullable: false
    }
  ];
  string subword_count = 2 [(azra.common.v1.column_meta) = {
    doris_type: "INT"
    iceberg_type: "INT"
    column_name: "token_count"
  }];
  SkillProvenance skill_provenance = 3 [(azra.common.v1.column_meta) = {
    inline_nested: true
  }];
  string event_month = 4 [(azra.common.v1.column_meta) = {
    doris_type: "DATEV2"
    iceberg_type: "DATE"
    is_partition_key: true
  }];
}

message ClinicalConceptSearch {
  option (azra.common.v1.table_meta) = {
    table_name: "clinical_concept_search"
    database_scope: LAKEHOUSE_DATABASE_SCOPE_GLOBAL_TERMINOLOGY_RAG
    sync_tier: LAKEHOUSE_SYNC_TIER_INTERNAL_ONLY
  };
  string concept_id = 1 [(azra.common.v1.column_meta) = {
    doris_type: "VARCHAR(64)"
    nullable: false
  }];
}
"#;

    let mut vars = BTreeMap::new();
    vars.insert("TENANT_SLUG".to_string(), "acme".to_string());
    let opts = ProtoCatalogSyncOptions::default();
    let snap = sync_catalog_from_proto_sources(&[common_proto, table_proto], &vars, &opts)
        .expect("proto sources sync");

    let doris_key = CanonicalTableRef {
        metalake: None,
        catalog: Some("internal".to_string()),
        schema: Some("tenant_acme".to_string()),
        table: "eligibility_criterion_results".to_string(),
    };
    let ice_key = CanonicalTableRef {
        metalake: None,
        catalog: Some("azra_lake".to_string()),
        schema: Some("tenant_acme".to_string()),
        table: "eligibility_criterion_results".to_string(),
    };
    let rag_key = CanonicalTableRef {
        metalake: None,
        catalog: Some("internal".to_string()),
        schema: Some("terminology_rag".to_string()),
        table: "clinical_concept_search".to_string(),
    };

    let doris_tbl = snap.tables.get(&doris_key).expect("doris proto table");
    assert_eq!(doris_tbl.storage, StorageKind::DorisInternal);
    assert_eq!(doris_tbl.partition_keys, vec!["event_month".to_string()]);
    assert!(doris_tbl.tags.contains("source:proto"));
    assert!(doris_tbl.tags.contains("writer:eligibility-worker"));
    assert!(doris_tbl.tags.contains("reader:cohort-explorer-wk"));
    let col_names: Vec<&str> = doris_tbl.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(
        col_names,
        vec![
            "patient_id",
            "token_count",
            "skill_name",
            "skill_confidence",
            "event_month"
        ]
    );
    assert_eq!(doris_tbl.columns[0].data_type, DataType::VarChar(64));
    assert!(!doris_tbl.columns[0].nullable);
    assert_eq!(doris_tbl.columns[4].data_type, DataType::Date);

    let ice_tbl = snap.tables.get(&ice_key).expect("iceberg proto table");
    assert_eq!(ice_tbl.storage, StorageKind::Iceberg);
    assert_eq!(ice_tbl.columns[0].data_type, DataType::String);

    let rag_tbl = snap.tables.get(&rag_key).expect("rag proto table");
    assert_eq!(rag_tbl.storage, StorageKind::DorisInternal);
    assert!(!snap.tables.contains_key(&CanonicalTableRef {
        metalake: None,
        catalog: Some("azra_lake".to_string()),
        schema: Some("terminology_rag".to_string()),
        table: "clinical_concept_search".to_string(),
    }));
}

#[test]
fn contract_drift_detects_missing_tables_type_mismatches_and_iceberg_widening() {
    use karst_core::{diff_catalog_snapshots, diff_table_against_contract};
    use karst_semantics::{ColumnMeta, DataType, StorageKind, TableMeta};
    use std::collections::BTreeSet;

    let mut expected = CatalogSnapshot::default();
    let mut actual = CatalogSnapshot::default();

    // 1. Iceberg lossless widening: SmallInt/VarChar vs Int/String should be clean
    let ice_ref = CanonicalTableRef {
        metalake: None,
        catalog: Some("azra_lake".to_string()),
        schema: Some("tenant_acme".to_string()),
        table: "events".to_string(),
    };
    expected.tables.insert(
        ice_ref.clone(),
        TableMeta {
            table: ice_ref.clone(),
            storage: StorageKind::Iceberg,
            columns: vec![
                ColumnMeta {
                    name: "id".to_string(),
                    data_type: DataType::VarChar(64),
                    nullable: false,
                    comment: None,
                    field_id: None,
                },
                ColumnMeta {
                    name: "sev".to_string(),
                    data_type: DataType::SmallInt,
                    nullable: true,
                    comment: None,
                    field_id: None,
                },
            ],
            partition_keys: Vec::new(),
            properties: BTreeMap::new(),
            tags: BTreeSet::new(),
            upstream_version: None,
        },
    );
    actual.tables.insert(
        ice_ref.clone(),
        TableMeta {
            table: ice_ref,
            storage: StorageKind::Iceberg,
            columns: vec![
                ColumnMeta {
                    name: "id".to_string(),
                    data_type: DataType::String,
                    nullable: false,
                    comment: None,
                    field_id: None,
                },
                ColumnMeta {
                    name: "sev".to_string(),
                    data_type: DataType::Int,
                    nullable: true,
                    comment: None,
                    field_id: None,
                },
            ],
            partition_keys: Vec::new(),
            properties: BTreeMap::new(),
            tags: BTreeSet::new(),
            upstream_version: None,
        },
    );

    // 2. Doris table with missing column and type mismatch
    let doris_ref = CanonicalTableRef {
        metalake: None,
        catalog: Some("internal".to_string()),
        schema: Some("tenant_acme".to_string()),
        table: "patients".to_string(),
    };
    expected.tables.insert(
        doris_ref.clone(),
        TableMeta {
            table: doris_ref.clone(),
            storage: StorageKind::DorisInternal,
            columns: vec![
                ColumnMeta {
                    name: "patient_id".to_string(),
                    data_type: DataType::VarChar(64),
                    nullable: false,
                    comment: None,
                    field_id: None,
                },
                ColumnMeta {
                    name: "age".to_string(),
                    data_type: DataType::Int,
                    nullable: true,
                    comment: None,
                    field_id: None,
                },
            ],
            partition_keys: Vec::new(),
            properties: BTreeMap::new(),
            tags: BTreeSet::new(),
            upstream_version: None,
        },
    );
    actual.tables.insert(
        doris_ref.clone(),
        TableMeta {
            table: doris_ref,
            storage: StorageKind::DorisInternal,
            columns: vec![
                ColumnMeta {
                    name: "patient_id".to_string(),
                    data_type: DataType::BigInt,
                    nullable: false,
                    comment: None,
                    field_id: None,
                },
                ColumnMeta {
                    name: "extra_note".to_string(),
                    data_type: DataType::String,
                    nullable: true,
                    comment: None,
                    field_id: None,
                },
            ],
            partition_keys: Vec::new(),
            properties: BTreeMap::new(),
            tags: BTreeSet::new(),
            upstream_version: None,
        },
    );

    // 3. Missing table in actual & extra table in actual
    let missing_ref = CanonicalTableRef {
        metalake: None,
        catalog: Some("internal".to_string()),
        schema: Some("tenant_acme".to_string()),
        table: "absent_tbl".to_string(),
    };
    expected.tables.insert(
        missing_ref.clone(),
        TableMeta {
            table: missing_ref,
            storage: StorageKind::DorisInternal,
            columns: Vec::new(),
            partition_keys: Vec::new(),
            properties: BTreeMap::new(),
            tags: BTreeSet::new(),
            upstream_version: None,
        },
    );
    let extra_ref = CanonicalTableRef {
        metalake: None,
        catalog: Some("internal".to_string()),
        schema: Some("tenant_acme".to_string()),
        table: "scratch_tbl".to_string(),
    };
    actual.tables.insert(
        extra_ref.clone(),
        TableMeta {
            table: extra_ref,
            storage: StorageKind::DorisInternal,
            columns: Vec::new(),
            partition_keys: Vec::new(),
            properties: BTreeMap::new(),
            tags: BTreeSet::new(),
            upstream_version: None,
        },
    );

    let report = diff_catalog_snapshots(&expected, &actual);
    assert_eq!(report.matched_tables, 1);
    assert!(report.has_breaking_drift());
    assert!(!report.is_clean());
    assert_eq!(
        report.missing_tables,
        vec!["internal.tenant_acme.absent_tbl".to_string()]
    );
    assert_eq!(
        report.extra_tables,
        vec!["internal.tenant_acme.scratch_tbl".to_string()]
    );
    assert_eq!(report.table_diffs.len(), 1);
    let td = &report.table_diffs[0];
    assert_eq!(td.table, "internal.tenant_acme.patients");
    assert_eq!(td.missing_columns, vec!["age".to_string()]);
    assert_eq!(td.extra_columns, vec!["extra_note".to_string()]);
    assert_eq!(td.type_mismatches.len(), 1);
    assert_eq!(td.type_mismatches[0].column, "patient_id");

    // Non-breaking diff check (extra column + nullability mismatch only -> has_breaking_drift == false)
    let non_breaking = diff_table_against_contract(
        "t",
        StorageKind::DorisInternal,
        &[ColumnMeta {
            name: "id".to_string(),
            data_type: DataType::Int,
            nullable: false,
            comment: None,
            field_id: None,
        }],
        &[
            ColumnMeta {
                name: "id".to_string(),
                data_type: DataType::Int,
                nullable: true,
                comment: None,
                field_id: None,
            },
            ColumnMeta {
                name: "note".to_string(),
                data_type: DataType::String,
                nullable: true,
                comment: None,
                field_id: None,
            },
        ],
    );
    assert!(!non_breaking.is_empty());
    assert!(!non_breaking.has_breaking_drift());

    let json = report.to_json();
    assert!(json.contains("\"matched_tables\": 1"));
    assert!(json.contains("\"has_breaking_drift\": true"));
    assert!(json.contains("\"missing_columns\": [\"age\"]"));
}

#[test]
fn proto_schema_infers_proto3_timestamp_date_nullability_and_buf_required() {
    use karst_core::{sync_catalog_from_proto_sources, ProtoCatalogSyncOptions};

    let proto = r#"
syntax = "proto3";
package azra.clinical.v1;

message EventTimingRecord {
  option (azra.common.v1.table_meta) = {
    table_name: "event_timing_records"
    database_scope: LAKEHOUSE_DATABASE_SCOPE_TENANT
    sync_tier: LAKEHOUSE_SYNC_TIER_WHOLE_TABLE
    unique_key_columns: ["patient_id", "event_date"]
  };

  string patient_id = 1 [(azra.common.v1.column_meta) = {
    doris_type: "VARCHAR(64)"
    iceberg_type: "STRING"
  }];
  google.type.Date event_date = 2 [(azra.common.v1.column_meta) = {
    doris_type: "DATEV2"
    iceberg_type: "DATE"
  }];
  google.type.Date optional_followup_date = 3 [(azra.common.v1.column_meta) = {
    doris_type: "DATEV2"
    iceberg_type: "DATE"
  }];
  google.protobuf.Timestamp observed_at = 4 [(azra.common.v1.column_meta) = {
    doris_type: "DATETIMEV2(6)"
    iceberg_type: "TIMESTAMPTZ"
  }];
  google.protobuf.Timestamp ingested_at = 5 [
    (buf.validate.field).required = true,
    (azra.common.v1.column_meta) = {
      doris_type: "DATETIMEV2(6)"
      iceberg_type: "TIMESTAMPTZ"
    }
  ];
  google.protobuf.Timestamp recorded_at = 6 [
    (buf.validate.field) = { required: true },
    (azra.common.v1.column_meta) = {
      doris_type: "DATETIMEV2(6)"
      iceberg_type: "TIMESTAMPTZ"
    }
  ];
  google.type.Date key_date = 7 [(azra.common.v1.column_meta) = {
    doris_type: "DATEV2"
    iceberg_type: "DATE"
    is_unique_key: true
  }];
  optional string note = 8 [(azra.common.v1.column_meta) = {
    doris_type: "VARCHAR(128)"
    iceberg_type: "STRING"
  }];
  google.protobuf.Timestamp forced_non_null = 9 [(azra.common.v1.column_meta) = {
    doris_type: "DATETIMEV2(6)"
    iceberg_type: "TIMESTAMPTZ"
    nullable: false
  }];
}
"#;

    let mut vars = BTreeMap::new();
    vars.insert("TENANT_SLUG".to_string(), "acme".to_string());
    let opts = ProtoCatalogSyncOptions::default();
    let snap = sync_catalog_from_proto_sources(&[proto], &vars, &opts).expect("proto parses");

    let doris_key = CanonicalTableRef {
        metalake: None,
        catalog: Some("internal".to_string()),
        schema: Some("tenant_acme".to_string()),
        table: "event_timing_records".to_string(),
    };
    let tbl = snap.tables.get(&doris_key).expect("event_timing_records");
    let null_of = |name: &str| {
        tbl.columns
            .iter()
            .find(|c| c.name == name)
            .unwrap()
            .nullable
    };

    assert!(!null_of("patient_id"));
    assert!(!null_of("event_date"));
    assert!(null_of("optional_followup_date"));
    assert!(null_of("observed_at"));
    assert!(!null_of("ingested_at"));
    assert!(!null_of("recorded_at"));
    assert!(!null_of("key_date"));
    assert!(null_of("note"));
    assert!(!null_of("forced_non_null"));
}

#[test]
fn matches_table_pattern_globs_and_case() {
    use karst_core::matches_table_pattern;

    assert!(matches_table_pattern(
        "internal.tenant_acme.patients",
        "patients",
        "patients"
    ));
    assert!(matches_table_pattern(
        "internal.tenant_acme.patients",
        "patients",
        "PAT*"
    ));
    assert!(matches_table_pattern(
        "azra_lake.terminology.cvx_codes",
        "cvx_codes",
        "cvx_?odes"
    ));
    assert!(matches_table_pattern(
        "azra_lake.terminology.cvx_codes",
        "cvx_codes",
        "azra_lake.terminology.cvx_*"
    ));
    assert!(!matches_table_pattern(
        "internal.terminology.cvx_codes",
        "cvx_codes",
        "azra_lake.terminology.*"
    ));
    assert!(matches_table_pattern(
        "internal.terminology.azra_value_sets",
        "azra_value_sets",
        "*.terminology.*"
    ));
    assert!(!matches_table_pattern(
        "internal.tenant_acme.patients",
        "patients",
        "   "
    ));
}

#[test]
fn diff_catalog_snapshots_with_ignore_filters_all_buckets() {
    use karst_core::{diff_catalog_snapshots_with_ignore, TableContractDiff};
    use karst_semantics::{ColumnMeta, DataType, StorageKind, TableMeta};
    use std::collections::BTreeSet;

    let mut expected = CatalogSnapshot::default();
    let mut actual = CatalogSnapshot::default();

    let clean_ref = CanonicalTableRef {
        metalake: None,
        catalog: Some("internal".to_string()),
        schema: Some("tenant_acme".to_string()),
        table: "clean_tbl".to_string(),
    };
    let clean_meta = TableMeta {
        table: clean_ref.clone(),
        storage: StorageKind::DorisInternal,
        columns: vec![ColumnMeta {
            name: "id".to_string(),
            data_type: DataType::BigInt,
            nullable: false,
            comment: None,
            field_id: None,
        }],
        partition_keys: Vec::new(),
        properties: BTreeMap::new(),
        tags: BTreeSet::new(),
        upstream_version: None,
    };
    expected
        .tables
        .insert(clean_ref.clone(), clean_meta.clone());
    actual.tables.insert(clean_ref, clean_meta);

    let drifted_ref = CanonicalTableRef {
        metalake: None,
        catalog: Some("internal".to_string()),
        schema: Some("tenant_acme".to_string()),
        table: "cohort_assessments".to_string(),
    };
    expected.tables.insert(
        drifted_ref.clone(),
        TableMeta {
            table: drifted_ref.clone(),
            storage: StorageKind::DorisInternal,
            columns: vec![ColumnMeta {
                name: "old_col".to_string(),
                data_type: DataType::Int,
                nullable: false,
                comment: None,
                field_id: None,
            }],
            partition_keys: Vec::new(),
            properties: BTreeMap::new(),
            tags: BTreeSet::new(),
            upstream_version: None,
        },
    );
    actual.tables.insert(
        drifted_ref.clone(),
        TableMeta {
            table: drifted_ref,
            storage: StorageKind::DorisInternal,
            columns: vec![ColumnMeta {
                name: "new_col".to_string(),
                data_type: DataType::Int,
                nullable: false,
                comment: None,
                field_id: None,
            }],
            partition_keys: Vec::new(),
            properties: BTreeMap::new(),
            tags: BTreeSet::new(),
            upstream_version: None,
        },
    );

    let missing_ref = CanonicalTableRef {
        metalake: None,
        catalog: Some("internal".to_string()),
        schema: Some("tenant_acme".to_string()),
        table: "absent_ignored".to_string(),
    };
    expected.tables.insert(
        missing_ref.clone(),
        TableMeta {
            table: missing_ref,
            storage: StorageKind::DorisInternal,
            columns: Vec::new(),
            partition_keys: Vec::new(),
            properties: BTreeMap::new(),
            tags: BTreeSet::new(),
            upstream_version: None,
        },
    );

    let extra_ignored_ref = CanonicalTableRef {
        metalake: None,
        catalog: Some("azra_lake".to_string()),
        schema: Some("tenant_acme".to_string()),
        table: "part2_consents".to_string(),
    };
    let extra_kept_ref = CanonicalTableRef {
        metalake: None,
        catalog: Some("internal".to_string()),
        schema: Some("tenant_acme".to_string()),
        table: "unexpected_tbl".to_string(),
    };
    for er in [extra_ignored_ref, extra_kept_ref] {
        actual.tables.insert(
            er.clone(),
            TableMeta {
                table: er,
                storage: StorageKind::DorisInternal,
                columns: Vec::new(),
                partition_keys: Vec::new(),
                properties: BTreeMap::new(),
                tags: BTreeSet::new(),
                upstream_version: None,
            },
        );
    }

    let full = diff_catalog_snapshots_with_ignore(&expected, &actual, &[]);
    assert_eq!(full.matched_tables, 1);
    assert_eq!(full.missing_tables.len(), 1);
    assert_eq!(full.extra_tables.len(), 2);
    assert_eq!(full.table_diffs.len(), 1);
    let _diff_check: &TableContractDiff = &full.table_diffs[0];

    let filtered = diff_catalog_snapshots_with_ignore(
        &expected,
        &actual,
        &[
            "cohort_*".to_string(),
            "absent_*".to_string(),
            "azra_lake.tenant_acme.part2_consents".to_string(),
        ],
    );
    assert_eq!(filtered.matched_tables, 1);
    assert!(filtered.missing_tables.is_empty());
    assert!(filtered.table_diffs.is_empty());
    assert_eq!(
        filtered.extra_tables,
        vec!["internal.tenant_acme.unexpected_tbl".to_string()]
    );

    let clean = diff_catalog_snapshots_with_ignore(
        &expected,
        &actual,
        &[
            "cohort_*".to_string(),
            "absent_*".to_string(),
            "azra_lake.tenant_acme.part2_consents".to_string(),
            "unexpected_tbl".to_string(),
        ],
    );
    assert!(clean.is_clean());
}

#[test]
fn proto_schema_infers_documented_repeated_struct_columns_and_skips_hydrated_repeated_fields() {
    use karst_core::{sync_catalog_from_proto_sources, ProtoCatalogSyncOptions};
    use karst_semantics::{DataType, TimestampTz};

    let proto = r#"
syntax = "proto3";
package azra.identity.v1;

message GoldenOverrideEntry {
  string field_name = 1;
  string field_value = 2;
}

message HydratedItem {
  string label = 1;
}

message PatientRecord {
  option (azra.common.v1.table_meta) = {
    table_name: "patients"
    database_scope: LAKEHOUSE_DATABASE_SCOPE_TENANT
    sync_tier: LAKEHOUSE_SYNC_TIER_WHOLE_TABLE
    unique_key_columns: ["patient_id"]
  };

  string patient_id = 1 [(azra.common.v1.column_meta) = {
    doris_type: "VARCHAR(64)"
    iceberg_type: "STRING"
    is_unique_key: true
  }];
  // Doris/Iceberg storage column mapped in platform/schemas:
  //   doris: ARRAY<STRUCT<field_name:VARCHAR(64),field_value:VARCHAR(512),effective_at:DATETIMEV2(6)>>
  //   iceberg: LIST<STRUCT<field_name:STRING,field_value:STRING,effective_at:TIMESTAMPTZ>>
  // Note: column_meta omitted because proto2type@v0.13.0 rejects repeated message fields.
  repeated GoldenOverrideEntry golden_overrides = 2;
  // Hydrated at read time; not a physical column.
  repeated HydratedItem extra_items = 3;
}
"#;

    let mut vars = BTreeMap::new();
    vars.insert("TENANT_SLUG".to_string(), "demo".to_string());
    let snap =
        sync_catalog_from_proto_sources(&[proto], &vars, &ProtoCatalogSyncOptions::default())
            .expect("proto parses");

    let doris = snap
        .tables
        .get(&CanonicalTableRef {
            metalake: None,
            catalog: Some("internal".to_string()),
            schema: Some("tenant_demo".to_string()),
            table: "patients".to_string(),
        })
        .expect("doris table present");
    assert_eq!(
        doris
            .properties
            .get("unique_key_columns")
            .map(String::as_str),
        Some("patient_id")
    );
    let doris_names: Vec<&str> = doris.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(doris_names, vec!["patient_id", "golden_overrides"]);
    assert_eq!(
        doris.columns[1].data_type,
        DataType::Array(Box::new(DataType::Struct(vec![
            ("field_name".to_string(), DataType::VarChar(64)),
            ("field_value".to_string(), DataType::VarChar(512)),
            (
                "effective_at".to_string(),
                DataType::Timestamp {
                    precision: 6,
                    tz: TimestampTz::Ntz,
                }
            ),
        ])))
    );

    let iceberg = snap
        .tables
        .get(&CanonicalTableRef {
            metalake: None,
            catalog: Some("azra_lake".to_string()),
            schema: Some("tenant_demo".to_string()),
            table: "patients".to_string(),
        })
        .expect("iceberg table present");
    assert_eq!(
        iceberg.columns[1].data_type,
        DataType::Array(Box::new(DataType::Struct(vec![
            ("field_name".to_string(), DataType::String),
            ("field_value".to_string(), DataType::String),
            (
                "effective_at".to_string(),
                DataType::Timestamp {
                    precision: 6,
                    tz: TimestampTz::Utc,
                }
            ),
        ])))
    );
}

#[test]
fn drift_allows_iceberg_and_complex_evolution_nullability_but_flags_tightening_and_keys() {
    use karst_core::{diff_catalog_snapshots, diff_table_against_contract};
    use karst_semantics::{ColumnMeta, DataType, StorageKind, TableMeta};
    use std::collections::BTreeSet;

    let make_col = |name: &str, ty: DataType, nullable: bool| ColumnMeta {
        name: name.to_string(),
        data_type: ty,
        nullable,
        comment: None,
        field_id: None,
    };

    // 1. Iceberg non-key evolution: expected NOT NULL vs actual NULL -> clean
    let iceberg_ref = CanonicalTableRef {
        metalake: None,
        catalog: Some("azra_lake".to_string()),
        schema: Some("tenant_demo".to_string()),
        table: "patients".to_string(),
    };
    let mut exp = CatalogSnapshot::default();
    let mut exp_props = BTreeMap::new();
    exp_props.insert("unique_key_columns".to_string(), "patient_id".to_string());
    exp.tables.insert(
        iceberg_ref.clone(),
        TableMeta {
            table: iceberg_ref.clone(),
            storage: StorageKind::Iceberg,
            columns: vec![
                make_col("patient_id", DataType::String, false),
                make_col("lifecycle_state", DataType::String, false),
            ],
            partition_keys: Vec::new(),
            properties: exp_props,
            tags: BTreeSet::new(),
            upstream_version: None,
        },
    );
    let mut act = CatalogSnapshot::default();
    act.tables.insert(
        iceberg_ref.clone(),
        TableMeta {
            table: iceberg_ref.clone(),
            storage: StorageKind::Iceberg,
            columns: vec![
                make_col("patient_id", DataType::String, false),
                make_col("lifecycle_state", DataType::String, true),
            ],
            partition_keys: Vec::new(),
            properties: BTreeMap::new(),
            tags: BTreeSet::new(),
            upstream_version: None,
        },
    );
    let ok_report = diff_catalog_snapshots(&exp, &act);
    assert!(
        ok_report.is_clean(),
        "expected Iceberg non-key nullable evolution to pass: {ok_report:?}"
    );

    // 2. Iceberg key column made NULL -> still flagged
    act.tables.get_mut(&iceberg_ref).unwrap().columns[0].nullable = true;
    let key_report = diff_catalog_snapshots(&exp, &act);
    assert_eq!(key_report.table_diffs.len(), 1);
    assert_eq!(
        key_report.table_diffs[0].nullability_mismatches[0].column,
        "patient_id"
    );

    // 3. Doris complex (ARRAY<STRUCT<...>>) non-key NOT NULL -> NULL allowed
    let doris_complex = diff_table_against_contract(
        "internal.tenant_demo.patients",
        StorageKind::DorisInternal,
        &[make_col(
            "golden_overrides",
            DataType::Array(Box::new(DataType::Struct(vec![(
                "field_name".to_string(),
                DataType::VarChar(64),
            )]))),
            false,
        )],
        &[make_col(
            "golden_overrides",
            DataType::Array(Box::new(DataType::Struct(vec![(
                "field_name".to_string(),
                DataType::VarChar(64),
            )]))),
            true,
        )],
    );
    assert!(doris_complex.is_empty());

    // 4. Nullability tightening (expected NULL -> actual NOT NULL) flagged on both Iceberg and Doris
    let iceberg_tighten = diff_table_against_contract(
        "azra_lake.terminology.cvx_mvx_map",
        StorageKind::Iceberg,
        &[make_col("cdc_product_name", DataType::String, true)],
        &[make_col("cdc_product_name", DataType::String, false)],
    );
    assert_eq!(iceberg_tighten.nullability_mismatches.len(), 1);
}

#[test]
fn parse_karst_toml_reads_non_secret_doris_and_gravitino_profiles_and_rejects_secrets() {
    use karst_core::parse_karst_toml;

    let raw = r#"
[project]
name = "lakehouse"
default_env = "prod"

[environments.prod]
virtual_strategy = "doris_view"
doris_profile = "doris_prod"
gravitino_profile = "grav_prod"

[profiles.doris.doris_prod]
host = "doris-fe.internal"
port = 9030
user = "karst_svc"
database = "silver"
tls_mode = "verify-full"
ca_cert = "/etc/karst/doris-ca.pem"
auth_method = "sha2"

[profiles.gravitino.grav_prod]
url = "https://gravitino.internal:8090"
tls_mode = "verify-full"
ca_cert = "/etc/karst/grav-ca.pem"
auth_mode = "oauth2"
oauth_token_url = "https://idp.internal/oauth/token"
oauth_scope = "catalog:write"
"#;

    let cfg = parse_karst_toml(raw).expect("parse profiles");
    let dp = &cfg.doris_profiles["doris_prod"];
    assert_eq!(dp.host.as_deref(), Some("doris-fe.internal"));
    assert_eq!(dp.port, Some(9030));
    assert_eq!(dp.tls_mode.as_deref(), Some("verify-full"));
    assert_eq!(dp.auth_method.as_deref(), Some("sha2"));

    let gp = &cfg.gravitino_profiles["grav_prod"];
    assert_eq!(gp.url.as_deref(), Some("https://gravitino.internal:8090"));
    assert_eq!(gp.auth_mode.as_deref(), Some("oauth2"));
    assert_eq!(gp.oauth_scope.as_deref(), Some("catalog:write"));

    let bad = r#"
[profiles.doris.bad]
host = "127.0.0.1"
password = "oops"
"#;
    let err = parse_karst_toml(bad).unwrap_err();
    assert!(err.contains("secrets are forbidden"), "{err}");
}

#[test]
fn execution_plan_layers_groups_independent_models_and_enforces_dag_order() {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/lakehouse");
    let loaded = load_project(&root).expect("lakehouse project loads");
    let ctx = MacroContext::default_for_env("dev", "");
    let plan = build_dry_run_plan(&loaded, "dev", &ctx).expect("plan succeeds");
    let layers = plan.execution_layers().expect("acyclic layers");

    assert!(layers.len() >= 3);
    // Wave 0 must contain steps with zero dependencies (e.g. root table creation)
    assert!(layers[0].iter().all(|s| s.depends_on().is_empty()));
    // Final wave must contain PromoteEnvironment (after all audits/executions)
    let last_wave = layers.last().unwrap();
    assert!(last_wave
        .iter()
        .any(|s| matches!(s, PlanStep::PromoteEnvironment { .. })));

    // Every step's dependencies must strictly appear in an earlier wave
    let mut wave_by_id = std::collections::BTreeMap::new();
    for (wave_idx, wave) in layers.iter().enumerate() {
        for step in wave {
            wave_by_id.insert(step.step_id(), wave_idx);
        }
    }
    for (wave_idx, wave) in layers.iter().enumerate() {
        for step in wave {
            for dep in step.depends_on() {
                assert!(
                    wave_by_id[dep.as_str()] < wave_idx,
                    "dep {dep} must precede {} in wave {wave_idx}",
                    step.step_id()
                );
            }
        }
    }
}

#[test]
fn forward_only_overrides_and_wap_branch_render_isolated_branch_writes() {
    use karst_core::{render_plan_sql, PhysicalTarget};

    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/lakehouse");
    let loaded = load_project(&root).expect("lakehouse project loads");
    let mut ctx = MacroContext::default_for_env("dev", "");
    ctx.start_ts = "2026-10-30 00:00:00".to_string();
    ctx.end_ts = "2026-10-31 00:00:00".to_string();

    let mut opts = PlanOptions {
        wap_branch: Some("wap_pr_42".to_string()),
        ..PlanOptions::default()
    };
    let model_fqn = "prod_ml.lakehouse.silver.orders".to_string();
    opts.physical_table_overrides.insert(
        model_fqn.clone(),
        vec![PhysicalTarget {
            tier: "primary".to_string(),
            storage_kind: "iceberg".to_string(),
            table_fqn: "lakehouse.mesh__silver.orders__reused".to_string(),
        }],
    );
    opts.change_categories
        .insert(model_fqn.clone(), "forward_only".to_string());
    opts.parent_snapshot_ids
        .insert(model_fqn.clone(), "snap_prev".to_string());

    let plan =
        build_dry_run_plan_with_options(&loaded, "dev", &ctx, None, &opts).expect("plan succeeds");
    assert_eq!(plan.wap_branch.as_deref(), Some("wap_pr_42"));

    let orders = plan.models.iter().find(|m| m.name == model_fqn).unwrap();
    assert_eq!(orders.change_category.as_deref(), Some("forward_only"));
    assert_eq!(orders.parent_snapshot_id.as_deref(), Some("snap_prev"));
    assert_eq!(
        orders.physical_targets[0].table_fqn,
        "lakehouse.mesh__silver.orders__reused"
    );

    // Overridden model skips CreatePhysicalTable, emits PrepareWapBranch before writes
    assert!(!plan.steps.iter().any(|s| matches!(
        s,
        PlanStep::CreatePhysicalTable { model, .. } if model == &model_fqn
    )));
    assert!(plan.steps.iter().any(|s| matches!(
        s,
        PlanStep::PrepareWapBranch { model, branch, .. }
            if model == &model_fqn && branch == "wap_pr_42"
    )));

    let rendered = render_plan_sql(&loaded, &plan, "2026-10-31 00:00:00");
    let orders_sql: Vec<&str> = rendered
        .iter()
        .filter(|r| r.model == model_fqn)
        .map(|r| r.sql.as_str())
        .collect();
    assert!(orders_sql.iter().any(|s| {
        s.contains(
            "ALTER TABLE lakehouse.mesh__silver.orders__reused CREATE OR REPLACE BRANCH wap_pr_42;",
        )
    }));
    assert!(orders_sql
        .iter()
        .any(|s| { s.contains("FOR BRANCH wap_pr_42 WITH LABEL") }));
}

#[test]
fn proto2type_options_short_scopes_doris_nullable_and_inline_nested_sync() {
    use karst_core::{sync_catalog_from_proto_sources, ProtoCatalogSyncOptions};
    use karst_semantics::{DataType, StorageKind, TimestampTz};

    let proto = r#"
syntax = "proto3";
package flint.doris.v1;

message PatientEnvelope {
  string patient_id = 1 [(proto2type.field).column = {
    doris_type: "VARCHAR(64)"
    iceberg_type: "STRING"
    is_unique_key: true
  }];
  google.protobuf.Timestamp last_updated = 2 [(proto2type.field).column = {
    doris_type: "DATETIMEV2(6)"
    iceberg_type: "TIMESTAMPTZ"
    doris_nullable: false
  }];
}

message FhirPatientRow {
  option (proto2type.message).table = {
    table_name: "fhir_patient"
    database_scope: "TENANT"
    sync_tier: "WHOLE_TABLE"
    unique_key_columns: ["patient_id"]
  };
  PatientEnvelope env = 1 [(proto2type.field).column = {inline_nested: true}];
  optional string gender = 2 [(proto2type.field) = {
    column: {
      doris_type: "VARCHAR(32)"
      nullable: OPTIONAL_BOOL_FALSE
    }
  }];
}

message InternalLedgerRow {
  option (proto2type.message) = {
    table: {
      table_name: "fhir_internal_ledger"
      database_scope: "TENANT"
      sync_tier: "INTERNAL_ONLY"
      unique_key_columns: ["id"]
    }
  };
  string id = 1 [(proto2type.field).column = {
    doris_type: "VARCHAR(64)"
    is_unique_key: true
  }];
}
"#;

    let mut vars = BTreeMap::new();
    vars.insert("TENANT_SLUG".to_string(), "acme".to_string());
    let snap =
        sync_catalog_from_proto_sources(&[proto], &vars, &ProtoCatalogSyncOptions::default())
            .expect("proto2type proto syncs cleanly");

    let doris_patient = snap
        .tables
        .get(&CanonicalTableRef {
            metalake: None,
            catalog: Some("internal".to_string()),
            schema: Some("tenant_acme".to_string()),
            table: "fhir_patient".to_string(),
        })
        .expect("doris fhir_patient present");
    let iceberg_patient = snap
        .tables
        .get(&CanonicalTableRef {
            metalake: None,
            catalog: Some("azra_lake".to_string()),
            schema: Some("tenant_acme".to_string()),
            table: "fhir_patient".to_string(),
        })
        .expect("iceberg fhir_patient present");
    assert_eq!(doris_patient.storage, StorageKind::DorisInternal);
    assert_eq!(iceberg_patient.storage, StorageKind::Iceberg);

    let last_updated = doris_patient
        .columns
        .iter()
        .find(|c| c.name == "last_updated")
        .expect("inlined last_updated column");
    assert_eq!(
        last_updated.data_type,
        DataType::Timestamp {
            precision: 6,
            tz: TimestampTz::Ntz
        }
    );
    assert!(!last_updated.nullable, "doris_nullable: false must hold");

    let gender = doris_patient
        .columns
        .iter()
        .find(|c| c.name == "gender")
        .expect("gender column");
    assert!(!gender.nullable, "OPTIONAL_BOOL_FALSE must set non-null");

    assert!(snap.tables.contains_key(&CanonicalTableRef {
        metalake: None,
        catalog: Some("internal".to_string()),
        schema: Some("tenant_acme".to_string()),
        table: "fhir_internal_ledger".to_string(),
    }));
    assert!(!snap.tables.contains_key(&CanonicalTableRef {
        metalake: None,
        catalog: Some("azra_lake".to_string()),
        schema: Some("tenant_acme".to_string()),
        table: "fhir_internal_ledger".to_string(),
    }));
}

#[test]
fn phase7_bundle_compile_preserves_vars_topo_sorts_splits_mtmv_hashes_and_computes_requires_chains()
{
    use std::collections::BTreeSet;
    use std::fs;

    use karst_core::{
        compile_bundle, load_project_with_options, parse_core_json, parse_retired_toml,
        BundleCompileOptions, MigrationProvenance, TableMigrationProvenance,
    };
    use karst_semantics::{ColumnMeta, DataType, StorageKind, TableMeta};

    let tmp_dir = std::env::temp_dir().join(format!("karst_phase7_bundle_{}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp_dir);
    fs::create_dir_all(tmp_dir.join("models")).unwrap();
    fs::write(
        tmp_dir.join("karst.toml"),
        r#"[project]
name = "app_views"
default_env = "dev"

[defaults]
catalog = "internal"
schema = "tenant_${TENANT_SLUG}"

[vars]
TENANT_SLUG = "demo"
TENANT_BUCKETS = "8"

[bundle]
name = "app-views"
tier = "app"
plane = "product"
preserve_vars = "TENANT_SLUG,TENANT_BUCKETS"
"#,
    )
    .unwrap();
    fs::write(
        tmp_dir.join("models/01_mv_summary.sql"),
        r#"-- @karst.owner: clinical-service
-- @karst.refresh_schedule: hourly
MODEL (
  name internal.tenant_${TENANT_SLUG}.mv_patient_counts,
  kind MATERIALIZED_VIEW (refresh MANUAL),
  storage DORIS (
    distributed_by HASH(patient_id) BUCKETS ${TENANT_BUCKETS},
    colocate_with 'azra_patient_group',
    properties ('grace_period' = '300')
  )
);

SELECT
  p.patient_id,
  COUNT(*) AS obs_count
FROM internal.tenant_${TENANT_SLUG}.patients AS p
JOIN internal.tenant_${TENANT_SLUG}.observations AS o
  ON o.patient_id = p.patient_id
WHERE o.secondary_flag = 'Y'
GROUP BY p.patient_id;
"#,
    )
    .unwrap();
    fs::write(
        tmp_dir.join("models/02_vw_summary.sql"),
        r#"-- @karst.owner: clinical-service
MODEL (
  name internal.tenant_${TENANT_SLUG}.vw_patient_counts,
  kind VIEW
);

SELECT
  m.patient_id,
  m.obs_count
FROM internal.tenant_${TENANT_SLUG}.mv_patient_counts AS m;
"#,
    )
    .unwrap();

    let mut preserve = BTreeSet::new();
    preserve.insert("TENANT_SLUG".to_string());
    preserve.insert("TENANT_BUCKETS".to_string());

    let project = load_project_with_options(&tmp_dir, None, &BTreeMap::new(), &preserve)
        .expect("project loads preserving vars");
    assert!(
        !project.effective_vars.contains_key("TENANT_SLUG"),
        "preserved vars must not be interpolated"
    );

    let mut extra_cat = CatalogSnapshot::default();
    let patients_ref = CanonicalTableRef {
        metalake: None,
        catalog: Some("internal".to_string()),
        schema: Some("tenant_${TENANT_SLUG}".to_string()),
        table: "patients".to_string(),
    };
    let obs_ref = CanonicalTableRef {
        metalake: None,
        catalog: Some("internal".to_string()),
        schema: Some("tenant_${TENANT_SLUG}".to_string()),
        table: "observations".to_string(),
    };
    extra_cat.tables.insert(
        patients_ref.clone(),
        TableMeta {
            table: patients_ref.clone(),
            storage: StorageKind::DorisInternal,
            columns: vec![ColumnMeta {
                name: "patient_id".to_string(),
                data_type: DataType::VarChar(64),
                nullable: false,
                comment: None,
                field_id: None,
            }],
            partition_keys: Vec::new(),
            properties: BTreeMap::new(),
            tags: BTreeSet::new(),
            upstream_version: None,
        },
    );
    extra_cat.tables.insert(
        obs_ref.clone(),
        TableMeta {
            table: obs_ref.clone(),
            storage: StorageKind::DorisInternal,
            columns: vec![
                ColumnMeta {
                    name: "patient_id".to_string(),
                    data_type: DataType::VarChar(64),
                    nullable: false,
                    comment: None,
                    field_id: None,
                },
                ColumnMeta {
                    name: "secondary_flag".to_string(),
                    data_type: DataType::VarChar(8),
                    nullable: true,
                    comment: None,
                    field_id: None,
                },
            ],
            partition_keys: Vec::new(),
            properties: BTreeMap::new(),
            tags: BTreeSet::new(),
            upstream_version: None,
        },
    );

    let mut prov = MigrationProvenance::default();
    prov.tables.insert(
        patients_ref,
        TableMigrationProvenance {
            chain: "hl7-ingest-worker".to_string(),
            table_version: "20261027000000".to_string(),
            column_versions: BTreeMap::from([(
                "patient_id".to_string(),
                "20261027000000".to_string(),
            )]),
        },
    );
    prov.tables.insert(
        obs_ref,
        TableMigrationProvenance {
            chain: "hl7-ingest-worker".to_string(),
            table_version: "20261027000000".to_string(),
            column_versions: BTreeMap::from([
                ("patient_id".to_string(), "20261027000000".to_string()),
                ("secondary_flag".to_string(), "20261210020000".to_string()),
                (
                    "unrelated_new_col".to_string(),
                    "20261299999999".to_string(),
                ),
            ]),
        },
    );

    let retired = parse_retired_toml(
        "[[retired]]\nname = \"vw_old\"\nkind = \"view\"\ncatalog = \"internal\"\nretired_after = \"2026-12-01\"\n",
    )
    .unwrap();
    let opts = BundleCompileOptions {
        preserve_vars: preserve.clone(),
        retired,
        ..BundleCompileOptions::default()
    };

    let compiled = compile_bundle(&project, Some(&extra_cat), Some(&prov), &opts)
        .expect("bundle compiles cleanly");
    assert_eq!(compiled.manifest.objects.len(), 2);
    assert_eq!(
        compiled.manifest.objects[0].sql_file,
        "001_mv_patient_counts.sql"
    );
    assert_eq!(
        compiled.manifest.objects[1].sql_file,
        "002_vw_patient_counts.sql"
    );
    assert_eq!(
        compiled.manifest.objects[1].depends_on_objects,
        vec!["internal.tenant_${TENANT_SLUG}.mv_patient_counts".to_string()]
    );
    assert_eq!(
        compiled
            .manifest
            .requires_chains
            .get("hl7-ingest-worker")
            .map(String::as_str),
        Some("20261210020000"),
        "WHERE-clause column must advance requires_chains while unreferenced newer column must not"
    );
    assert!(compiled.files[0].content.contains("tenant_${TENANT_SLUG}"));
    assert!(compiled.files[0]
        .content
        .contains("BUCKETS ${TENANT_BUCKETS}"));
    assert!(compiled.files[0].content.contains("REFRESH AUTO ON MANUAL"));
    assert_eq!(compiled.manifest.objects[1].output_columns.len(), 2);
    assert_eq!(
        compiled.manifest.objects[1].output_columns[0]
            .data_type
            .as_deref(),
        Some("VARCHAR(64)")
    );
    assert_eq!(
        compiled.manifest.objects[1].output_columns[1]
            .data_type
            .as_deref(),
        Some("BIGINT")
    );

    let mv_qsha_1 = compiled.manifest.objects[0].query_sha256.clone().unwrap();
    let mv_psha_1 = compiled.manifest.objects[0]
        .properties_sha256
        .clone()
        .unwrap();

    // Changing only alterable MTMV property must change properties_sha256, not query_sha256
    let altered_mv_sql = fs::read_to_string(tmp_dir.join("models/01_mv_summary.sql"))
        .unwrap()
        .replace("'300'", "'600'");
    fs::write(tmp_dir.join("models/01_mv_summary.sql"), altered_mv_sql).unwrap();
    let project_p2 =
        load_project_with_options(&tmp_dir, None, &BTreeMap::new(), &preserve).unwrap();
    let compiled_p2 = compile_bundle(&project_p2, Some(&extra_cat), Some(&prov), &opts).unwrap();
    assert_eq!(
        compiled_p2.manifest.objects[0].query_sha256.as_deref(),
        Some(mv_qsha_1.as_str())
    );
    assert_ne!(
        compiled_p2.manifest.objects[0].properties_sha256.as_deref(),
        Some(mv_psha_1.as_str())
    );

    let json_text = compiled.manifest.to_pretty_json();
    let parsed_json = parse_core_json(&json_text).expect("manifest.json must parse");
    assert_eq!(
        parsed_json.get("api_version").and_then(|v| v.as_str()),
        Some("karst.dev/bundle/v1")
    );
    assert_eq!(
        parsed_json
            .get("preserved_vars")
            .and_then(|v| v.as_array())
            .map(|a| a.len()),
        Some(2)
    );
    let _ = fs::remove_dir_all(&tmp_dir);
}

#[test]
fn phase7_contract_check_allows_safe_widening_and_blocks_breaking_changes() {
    use karst_core::{
        check_contract, parse_contract_lock_json, ContractColumn, ContractLock, ContractObject,
        ContractViolationKind,
    };

    let baseline = ContractLock {
        api_version: "karst.dev/contract-lock/v1".to_string(),
        objects: vec![
            ContractObject {
                name: "vw_app".to_string(),
                fqn: "internal.tenant_${TENANT_SLUG}.vw_app".to_string(),
                kind: "view".to_string(),
                tier: "app".to_string(),
                lifecycle: "active".to_string(),
                contract: "strict".to_string(),
                output_columns: vec![
                    ContractColumn {
                        name: "id".to_string(),
                        data_type: Some("INT".to_string()),
                        nullable: false,
                        ..Default::default()
                    },
                    ContractColumn {
                        name: "label".to_string(),
                        data_type: Some("VARCHAR(64)".to_string()),
                        nullable: true,
                        ..Default::default()
                    },
                    ContractColumn {
                        name: "amount".to_string(),
                        data_type: Some("DECIMAL(10, 2)".to_string()),
                        nullable: false,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
            ContractObject {
                name: "vw_old".to_string(),
                fqn: "internal.tenant_${TENANT_SLUG}.vw_old".to_string(),
                kind: "view".to_string(),
                tier: "app".to_string(),
                lifecycle: "deprecated".to_string(),
                contract: "strict".to_string(),
                output_columns: vec![],
                ..Default::default()
            },
        ],
    };

    // Round-trip baseline JSON
    let base_roundtrip = parse_contract_lock_json(&baseline.to_pretty_json()).unwrap();
    assert_eq!(base_roundtrip, baseline);

    // Non-breaking evolution: widen INT -> BIGINT, VARCHAR(64) -> VARCHAR(128), DECIMAL(10,2) -> DECIMAL(14,4), add nullable col, remove deprecated vw_old
    let safe_next = ContractLock {
        api_version: "karst.dev/contract-lock/v1".to_string(),
        objects: vec![ContractObject {
            name: "vw_app".to_string(),
            fqn: "internal.tenant_${TENANT_SLUG}.vw_app".to_string(),
            kind: "view".to_string(),
            tier: "app".to_string(),
            lifecycle: "active".to_string(),
            contract: "strict".to_string(),
            output_columns: vec![
                ContractColumn {
                    name: "id".to_string(),
                    data_type: Some("BIGINT".to_string()),
                    nullable: false,
                    ..Default::default()
                },
                ContractColumn {
                    name: "label".to_string(),
                    data_type: Some("VARCHAR(128)".to_string()),
                    nullable: false,
                    ..Default::default()
                },
                ContractColumn {
                    name: "amount".to_string(),
                    data_type: Some("DECIMAL(14, 4)".to_string()),
                    nullable: false,
                    ..Default::default()
                },
                ContractColumn {
                    name: "extra_note".to_string(),
                    data_type: Some("STRING".to_string()),
                    nullable: true,
                    ..Default::default()
                },
            ],
            ..Default::default()
        }],
    };
    let ok_report = check_contract(&baseline, &safe_next, None, false);
    assert!(
        ok_report.passed,
        "unexpected violations: {:?}",
        ok_report.violations
    );

    // Breaking evolution: remove `amount`, narrow `label`, widen nullability of `id`
    let bad_next = ContractLock {
        api_version: "karst.dev/contract-lock/v1".to_string(),
        objects: vec![ContractObject {
            name: "vw_app".to_string(),
            fqn: "internal.tenant_${TENANT_SLUG}.vw_app".to_string(),
            kind: "view".to_string(),
            tier: "app".to_string(),
            lifecycle: "active".to_string(),
            contract: "strict".to_string(),
            output_columns: vec![
                ContractColumn {
                    name: "id".to_string(),
                    data_type: Some("INT".to_string()),
                    nullable: true,
                    ..Default::default()
                },
                ContractColumn {
                    name: "label".to_string(),
                    data_type: Some("VARCHAR(32)".to_string()),
                    nullable: true,
                    ..Default::default()
                },
            ],
            ..Default::default()
        }],
    };
    let bad_report = check_contract(&baseline, &bad_next, None, false);
    assert!(!bad_report.passed);
    let kinds: Vec<ContractViolationKind> = bad_report
        .violations
        .iter()
        .map(|v| v.kind.clone())
        .collect();
    assert!(kinds.contains(&ContractViolationKind::RemovedColumn));
    assert!(kinds.contains(&ContractViolationKind::IncompatibleType));
    assert!(kinds.contains(&ContractViolationKind::NullabilityWidened));
}

#[test]
fn phase7_doris_policy_lint_enforces_four_generic_multitenant_rules() {
    use std::collections::BTreeSet;

    use karst_core::{lint_file_doris_policy, DorisPolicyConfig};
    use karst_syntax::parse_file;

    let policy = DorisPolicyConfig {
        enabled: true,
        forbid_types: BTreeSet::from(["jsonb".to_string(), "variant".to_string()]),
        tenant_schema_pattern: Some("tenant_${TENANT_SLUG}".to_string()),
        interpolated_tenant_schema: None,
        allowed_global_schemas: BTreeSet::from(["internal.terminology".to_string()]),
    };

    let bad_sql = r#"
CREATE MATERIALIZED VIEW IF NOT EXISTS internal.tenant_${TENANT_SLUG}.mv_bad
BUILD IMMEDIATE
REFRESH AUTO ON SCHEDULE EVERY 5 MINUTE
DISTRIBUTED BY HASH(id) BUCKETS 4
AS
SELECT *
FROM internal.tenant_${TENANT_SLUG}.patients p
JOIN other_tenant.records r ON p.id = r.id
JOIN internal.tenant_mayo_clinic.patients leaked ON p.id = leaked.id
JOIN raw_unqualified u ON p.id = u.id
WHERE p.updated_at >= NOW();
"#;
    let parsed_bad = parse_file(bad_sql);
    assert!(
        parsed_bad.diagnostics.is_empty(),
        "{:?}",
        parsed_bad.diagnostics
    );
    let diags = lint_file_doris_policy(&parsed_bad.value, "bad.sql", None, None, &policy);
    let rules: BTreeSet<&str> = diags.iter().map(|d| d.rule).collect();
    assert!(rules.contains("K_NO_SCHEDULED_MTMV"), "{diags:?}");
    assert!(rules.contains("K_NO_SELECT_STAR"), "{diags:?}");
    assert!(rules.contains("K_TENANT_ISOLATION"), "{diags:?}");
    assert!(rules.contains("K_NO_NONDETERMINISTIC_MTMV"), "{diags:?}");
    assert!(
        diags
            .iter()
            .any(|d| d.rule == "K_TENANT_ISOLATION" && d.message.contains("tenant_mayo_clinic")),
        "hardcoded cross-tenant schema `tenant_mayo_clinic` must be rejected by K_TENANT_ISOLATION: {diags:?}"
    );

    let good_sql = r#"
CREATE MATERIALIZED VIEW IF NOT EXISTS internal.tenant_${TENANT_SLUG}.mv_good
BUILD DEFERRED
REFRESH AUTO ON MANUAL
DISTRIBUTED BY HASH(id) BUCKETS ${TENANT_BUCKETS}
AS
SELECT p.id, t.term_name
FROM internal.tenant_${TENANT_SLUG}.patients p
LEFT JOIN internal.terminology.snomed_rollup t ON p.code = t.code;
"#;
    let parsed_good = parse_file(good_sql);
    let ok_diags = lint_file_doris_policy(&parsed_good.value, "good.sql", None, None, &policy);
    assert!(
        ok_diags.is_empty(),
        "expected 0 diagnostics, got {ok_diags:?}"
    );
}

#[test]
fn proto2type_postgres_only_tables_excluded_and_global_platform_iceberg_only_supported() {
    use std::collections::BTreeSet;

    use karst_core::{sync_catalog_from_proto_sources, ProtoCatalogSyncOptions};
    use karst_semantics::StorageKind;

    // 1. Pure PostgreSQL proto2type tables (both `(proto2type.message) = { table: ... }` and
    //    `(proto2type.message).table = ...`) with Postgres-only column metadata must be skipped.
    let pg_only_proto = r#"
syntax = "proto3";
package azra.schemas.tenant.communicationautomationservice.v1;

message SiteRow {
  option (proto2type.message) = {
    table: {
      table_name: "communicationautomationservice__site"
      writer_service: "communication-automation-service"
      primary_key_fields: ["id"]
      indexes: [
        {
          name: "site_name_idx"
          columns: ["name"]
          unique: true
        }
      ]
    }
  };
  string id = 1 [(proto2type.field).column = {
    postgres_type: "UUID"
    primary_key: true
  }];
  string external_ref = 2 [(proto2type.field).column = {
    sql_type: "VARCHAR(128)"
    nullable: OPTIONAL_BOOL_TRUE
  }];
}

message AutomationStepRow {
  option (proto2type.message).table = {
    table_name: "communicationautomationservice__automation_step"
    primary_key_fields: ["id"]
  };
  int64 id = 1 [(proto2type.field).column = {identity: true}];
  string description = 2 [(proto2type.field).column = {default_value: ""}];
}
"#;
    let empty_vars = BTreeMap::new();
    let pg_snap = sync_catalog_from_proto_sources(
        &[pg_only_proto],
        &empty_vars,
        &ProtoCatalogSyncOptions::default(),
    )
    .expect("postgres-only proto parses cleanly");
    assert!(
        pg_snap.tables.is_empty(),
        "postgres-only proto2type tables must not appear in Doris/Iceberg snapshot, got: {:?}",
        pg_snap.tables.keys().collect::<Vec<_>>()
    );

    // 2. GLOBAL_PLATFORM + database_name + sync tiers (INTERNAL_ONLY, WHOLE_TABLE, ICEBERG_ONLY)
    //    plus custom iceberg_catalog routing.
    let global_platform_proto = r#"
syntax = "proto3";
package candela.v1;

message LlmSpanRow {
  option (proto2type.message).table = {
    table_name: "llm_spans"
    database_scope: "GLOBAL_PLATFORM"
    database_name: "candela"
    sync_tier: "INTERNAL_ONLY"
    unique_key_columns: ["span_id"]
  };
  string span_id = 1 [(proto2type.field).column = {
    doris_type: "VARCHAR(64)"
    is_unique_key: true
  }];
}

message ModelAuditRow {
  option (proto2type.message).table = {
    table_name: "model_audits"
    database_scope: "GLOBAL_PLATFORM"
    database_name: "candela"
    sync_tier: "WHOLE_TABLE"
    unique_key_columns: ["audit_id"]
  };
  string audit_id = 1 [(proto2type.field).column = {
    doris_type: "VARCHAR(64)"
    iceberg_type: "STRING"
  }];
}

message RawArchiveRow {
  option (proto2type.message).table = {
    table_name: "raw_archives"
    database_scope: "GLOBAL_PLATFORM"
    database_name: "candela"
    sync_tier: "ICEBERG_ONLY"
    iceberg_catalog: "custom_lake"
  };
  string archive_id = 1 [(proto2type.field).column = {
    iceberg_type: "STRING"
  }];
}
"#;
    let gp_snap = sync_catalog_from_proto_sources(
        &[global_platform_proto],
        &empty_vars,
        &ProtoCatalogSyncOptions::default(),
    )
    .expect("global platform proto syncs");

    assert_eq!(
        gp_snap
            .tables
            .get(&CanonicalTableRef {
                metalake: None,
                catalog: Some("internal".to_string()),
                schema: Some("candela".to_string()),
                table: "llm_spans".to_string(),
            })
            .expect("internal.candela.llm_spans present")
            .storage,
        StorageKind::DorisInternal
    );
    assert!(!gp_snap.tables.contains_key(&CanonicalTableRef {
        metalake: None,
        catalog: Some("azra_lake".to_string()),
        schema: Some("candela".to_string()),
        table: "llm_spans".to_string(),
    }));

    assert!(gp_snap.tables.contains_key(&CanonicalTableRef {
        metalake: None,
        catalog: Some("internal".to_string()),
        schema: Some("candela".to_string()),
        table: "model_audits".to_string(),
    }));
    assert_eq!(
        gp_snap
            .tables
            .get(&CanonicalTableRef {
                metalake: None,
                catalog: Some("azra_lake".to_string()),
                schema: Some("candela".to_string()),
                table: "model_audits".to_string(),
            })
            .expect("azra_lake.candela.model_audits present")
            .storage,
        StorageKind::Iceberg
    );

    assert!(!gp_snap.tables.contains_key(&CanonicalTableRef {
        metalake: None,
        catalog: Some("internal".to_string()),
        schema: Some("candela".to_string()),
        table: "raw_archives".to_string(),
    }));
    assert_eq!(
        gp_snap
            .tables
            .get(&CanonicalTableRef {
                metalake: None,
                catalog: Some("custom_lake".to_string()),
                schema: Some("candela".to_string()),
                table: "raw_archives".to_string(),
            })
            .expect("custom_lake.candela.raw_archives present")
            .storage,
        StorageKind::Iceberg
    );

    // 3. proto2type.message without database_scope that DOES have Doris column metadata is included.
    // 4. Dual-annotated Doris table with a Postgres-only field option does not suppress unannotated scalars.
    let scopeless_and_dual_proto = r#"
syntax = "proto3";
package mixed.v1;

message ScopelessDorisRow {
  option (proto2type.message).table = {
    table_name: "scopeless_doris_metrics"
  };
  string metric_id = 1 [(proto2type.field).column = {
    doris_type: "VARCHAR(64)"
  }];
}

message DualTableRow {
  option (proto2type.message).table = {
    table_name: "dual_entities"
    database_scope: "TENANT"
    sync_tier: "INTERNAL_ONLY"
  };
  string id = 1 [(proto2type.field).column = {
    postgres_type: "UUID"
  }];
  string label = 2;
}
"#;
    let mut vars = BTreeMap::new();
    vars.insert("TENANT_SLUG".to_string(), "acme".to_string());
    let mixed_snap = sync_catalog_from_proto_sources(
        &[scopeless_and_dual_proto],
        &vars,
        &ProtoCatalogSyncOptions::default(),
    )
    .expect("mixed proto syncs");

    assert!(mixed_snap.tables.contains_key(&CanonicalTableRef {
        metalake: None,
        catalog: Some("internal".to_string()),
        schema: Some("default".to_string()),
        table: "scopeless_doris_metrics".to_string(),
    }));
    let dual_tbl = mixed_snap
        .tables
        .get(&CanonicalTableRef {
            metalake: None,
            catalog: Some("internal".to_string()),
            schema: Some("tenant_acme".to_string()),
            table: "dual_entities".to_string(),
        })
        .expect("dual_entities present");
    let col_names: BTreeSet<&str> = dual_tbl.columns.iter().map(|c| c.name.as_str()).collect();
    assert!(
        col_names.contains("id") && col_names.contains("label"),
        "Postgres-only option on id must not suppress unannotated scalar label: {col_names:?}"
    );
}

#[test]
fn execution_plan_json_serializes_upstream_models_and_external_sources() {
    use karst_core::{parse_core_json, CoreJsonValue};

    let tmp_dir =
        std::env::temp_dir().join(format!("karst_plan_json_lineage_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    let models_dir = tmp_dir.join("models");
    std::fs::create_dir_all(&models_dir).unwrap();
    std::fs::write(
        tmp_dir.join("karst.toml"),
        r#"[project]
name = "part2-test"
default_env = "prod"

[defaults]
catalog = "internal"
schema = "tenant_demo"

[paths]
models = "models"
"#,
    )
    .unwrap();
    std::fs::write(
        models_dir.join("stg_part2_patients.sql"),
        r#"MODEL (name internal.tenant_demo.stg_part2_patients, kind VIEW);
SELECT p.patient_id
FROM internal.tenant_demo.patients p
WHERE NOT EXISTS (
    SELECT 1
    FROM internal.tenant_demo.part2_consents c
    WHERE c.patient_id = p.patient_id
);
"#,
    )
    .unwrap();
    std::fs::write(
        models_dir.join("vw_summary.sql"),
        r#"MODEL (name internal.tenant_demo.vw_summary, kind VIEW);
SELECT e.encounter_id, p.patient_id
FROM internal.tenant_demo.encounters e
JOIN internal.tenant_demo.stg_part2_patients p ON e.patient_id = p.patient_id;
"#,
    )
    .unwrap();

    let project = load_project(&tmp_dir).unwrap();
    let ctx = MacroContext::default_for_env("prod", "");
    let plan = build_dry_run_plan(&project, "prod", &ctx).unwrap();
    let plan_json = plan.to_json();
    let parsed = parse_core_json(&plan_json).unwrap();
    let models = parsed
        .get("models")
        .and_then(CoreJsonValue::as_array)
        .expect("models array in ExecutionPlan JSON");

    let stg = models
        .iter()
        .find(|m| {
            m.get("name").and_then(CoreJsonValue::as_str)
                == Some("internal.tenant_demo.stg_part2_patients")
        })
        .expect("stg_part2_patients in plan models");
    let stg_ext: Vec<&str> = stg
        .get("external_sources")
        .and_then(CoreJsonValue::as_array)
        .expect("external_sources array")
        .iter()
        .filter_map(CoreJsonValue::as_str)
        .collect();
    assert!(
        stg_ext.contains(&"internal.tenant_demo.patients")
            && stg_ext.contains(&"internal.tenant_demo.part2_consents"),
        "expected patients and subquery part2_consents in external_sources, got: {stg_ext:?}"
    );

    let vw = models
        .iter()
        .find(|m| {
            m.get("name").and_then(CoreJsonValue::as_str) == Some("internal.tenant_demo.vw_summary")
        })
        .expect("vw_summary in plan models");
    let vw_up: Vec<&str> = vw
        .get("upstream_models")
        .and_then(CoreJsonValue::as_array)
        .expect("upstream_models array")
        .iter()
        .filter_map(CoreJsonValue::as_str)
        .collect();
    let vw_ext: Vec<&str> = vw
        .get("external_sources")
        .and_then(CoreJsonValue::as_array)
        .expect("external_sources array")
        .iter()
        .filter_map(CoreJsonValue::as_str)
        .collect();
    assert_eq!(vw_up, vec!["internal.tenant_demo.stg_part2_patients"]);
    assert_eq!(vw_ext, vec!["internal.tenant_demo.encounters"]);

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn doris_4_2_uuid_v4_and_uuid_v7_trigger_nondeterministic_mtmv_lint() {
    use karst_core::{lint_file_doris_policy, DorisPolicyConfig};
    use karst_syntax::parse_file;

    let policy = DorisPolicyConfig {
        enabled: true,
        ..DorisPolicyConfig::default()
    };
    let sql = r#"
CREATE MATERIALIZED VIEW IF NOT EXISTS internal.tenant_${TENANT_SLUG}.mv_uuid_bad
BUILD DEFERRED
REFRESH AUTO ON MANUAL
DISTRIBUTED BY HASH(id) BUCKETS 4
AS
SELECT
  p.id,
  UUID_V4() AS row_v4,
  UUID_V7() AS row_v7
FROM internal.tenant_${TENANT_SLUG}.patients p;
"#;
    let parsed = parse_file(sql);
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let diags = lint_file_doris_policy(&parsed.value, "mv_uuid_bad.sql", None, None, &policy);
    let msgs: Vec<&str> = diags
        .iter()
        .filter(|d| d.rule == "K_NO_NONDETERMINISTIC_MTMV")
        .map(|d| d.message.as_str())
        .collect();
    assert!(
        msgs.iter().any(|m| m.contains("UUID_V4")),
        "expected UUID_V4 violation, got {diags:?}"
    );
    assert!(
        msgs.iter().any(|m| m.contains("UUID_V7")),
        "expected UUID_V7 violation, got {diags:?}"
    );
}

#[test]
fn proto_and_atlas_hcl_catalog_metadata_round_trips_through_catalog_toml() {
    use karst_core::{
        parse_catalog_toml, render_catalog_toml, sync_catalog_from_atlas_hcl_str,
        sync_catalog_from_proto_sources, AtlasHclSyncOptions, ProtoCatalogSyncOptions,
    };
    use karst_semantics::{SemanticRelation, StorageKind};

    let proto_src = r#"
syntax = "proto3";
package clinical.v1;

enum ReferralStatus {
  REFERRAL_STATUS_UNSPECIFIED = 0;
  REFERRAL_STATUS_ACTIVE = 1;
  REFERRAL_STATUS_COMPLETED = 2;
}

// Canonical oncology referral record with "quoted" notes.
message ReferralRow {
  option (proto2type.message).table = {
    table_name: "referrals"
    database_scope: "TENANT"
    sync_tier: "INTERNAL_ONLY"
    domain: "clinical"
    tags: ["tier:silver", "domain:navigation"]
    unique_key_columns: ["referral_id"]
    foreign_keys: ["care_team_id -> care_teams.id [N:1] [entity=care_team]"]
  };

  // Primary referral identifier.
  string referral_id = 1 [(proto2type.field).column = {
    doris_type: "VARCHAR(64)"
    is_unique_key: true
  }];

  // Patient MRN subject to HIPAA & 42 CFR Part 2.
  string patient_mrn = 2 [(proto2type.field).column = {
    doris_type: "VARCHAR(64)"
    classification: DATA_CLASSIFICATION_PART2_PROTECTED
    tags: ["classification:phi"]
    ref: {
      target_table: "patients"
      target_column: "mrn"
      cardinality: "N:1"
      entity: "patient"
    }
  }];

  // Servicing facility identifier used for row-level security.
  string servicing_facility_id = 3 [(proto2type.field).column = {
    doris_type: "VARCHAR(64)"
    rls_dimension: RLS_DIMENSION_SERVICING_FACILITY
    ref: {
      target_table: "facilities"
      target_column: "id"
      entity: "facility"
    }
  }];

  // Current workflow status of the referral.
  ReferralStatus status = 4 [(proto2type.field).column = {
    doris_type: "VARCHAR(32)"
  }];

  string care_team_id = 5 [(proto2type.field).column = {
    doris_type: "VARCHAR(64)"
  }];
}
"#;

    let mut vars = BTreeMap::new();
    vars.insert("TENANT_SLUG".to_string(), "demo".to_string());
    let snap = sync_catalog_from_proto_sources(
        &[proto_src],
        &vars,
        &ProtoCatalogSyncOptions {
            default_metalake: Some("azra".to_string()),
            ..ProtoCatalogSyncOptions::default()
        },
    )
    .expect("proto catalog metadata syncs");

    let tref = CanonicalTableRef {
        metalake: Some("azra".to_string()),
        catalog: Some("internal".to_string()),
        schema: Some("tenant_demo".to_string()),
        table: "referrals".to_string(),
    };
    let tbl = snap.tables.get(&tref).expect("referrals present");
    assert_eq!(
        tbl.comment(),
        Some("Canonical oncology referral record with \"quoted\" notes.")
    );
    assert_eq!(tbl.domain(), Some("clinical"));
    assert!(tbl.tags.contains("tier:silver"));
    assert!(tbl.tags.contains("domain:navigation"));
    assert_eq!(
        tbl.column_comment("patient_mrn"),
        Some("Patient MRN subject to HIPAA & 42 CFR Part 2.")
    );
    let mrn_tags = tbl.column_tags("patient_mrn");
    assert!(mrn_tags.contains("classification:part2"));
    assert!(mrn_tags.contains("classification:phi"));
    let fac_tags = tbl.column_tags("servicing_facility_id");
    assert!(fac_tags.contains("rls:servicing_facility"));
    assert_eq!(
        tbl.column_enum_values("status"),
        vec!["ACTIVE".to_string(), "COMPLETED".to_string()]
    );
    assert_eq!(
        tbl.column_semantic_ref("servicing_facility_id"),
        Some(SemanticRelation {
            column: "servicing_facility_id".to_string(),
            target_table: "facilities".to_string(),
            target_column: "id".to_string(),
            cardinality: "N:1".to_string(),
            entity: Some("facility".to_string()),
        })
    );
    assert_eq!(tbl.relations().len(), 3);

    // Round-trip through catalog.toml without losing any metadata.
    let rendered_toml = render_catalog_toml(&snap);
    let reparsed = parse_catalog_toml(&rendered_toml).expect("parse rendered catalog.toml");
    let rt_tbl = reparsed
        .tables
        .get(&tref)
        .expect("round-tripped referrals present");
    assert_eq!(rt_tbl.comment(), tbl.comment());
    assert_eq!(rt_tbl.domain(), tbl.domain());
    assert_eq!(rt_tbl.tags, tbl.tags);
    assert_eq!(rt_tbl.relations(), tbl.relations());
    assert_eq!(
        rt_tbl.column_comment("patient_mrn"),
        tbl.column_comment("patient_mrn")
    );
    assert_eq!(
        rt_tbl.column_tags("patient_mrn"),
        tbl.column_tags("patient_mrn")
    );
    assert_eq!(
        rt_tbl.column_tags("servicing_facility_id"),
        tbl.column_tags("servicing_facility_id")
    );
    assert_eq!(
        rt_tbl.column_enum_values("status"),
        tbl.column_enum_values("status")
    );

    // Verify Atlas HCL table comment, column comment, and foreign_key extraction.
    let hcl_src = r#"
schema "tenant" {}

table "encounters" {
  schema  = schema.tenant
  comment = "Clinical OLTP encounter rows"

  column "id" {
    null    = false
    type    = uuid
    comment = "Encounter primary key"
  }

  column "patient_id" {
    null    = false
    type    = uuid
    comment = "FK to patients.id"
  }

  foreign_key "fk_encounters_patient" {
    columns     = [column.patient_id]
    ref_columns = [table.patients.column.id]
  }
}
"#;
    let hcl_snap = sync_catalog_from_atlas_hcl_str(
        hcl_src,
        &vars,
        &AtlasHclSyncOptions {
            default_metalake: Some("azra".to_string()),
            default_catalog: Some("clinical_oltp".to_string()),
            default_schema: None,
            tenant_schema_prefix: None,
            storage: StorageKind::Jdbc,
        },
    )
    .expect("atlas hcl syncs");
    let enc = hcl_snap
        .tables
        .get(&CanonicalTableRef {
            metalake: Some("azra".to_string()),
            catalog: Some("clinical_oltp".to_string()),
            schema: Some("tenant_demo".to_string()),
            table: "encounters".to_string(),
        })
        .expect("encounters table present");
    assert_eq!(enc.comment(), Some("Clinical OLTP encounter rows"));
    assert_eq!(enc.column_comment("patient_id"), Some("FK to patients.id"));
    assert_eq!(
        enc.relations(),
        vec![SemanticRelation {
            column: "patient_id".to_string(),
            target_table: "patients".to_string(),
            target_column: "id".to_string(),
            cardinality: "N:1".to_string(),
            entity: None,
        }]
    );
}

#[test]
fn multi_hop_lineage_metadata_inheritance_bundle_contract_and_catalog_exporters() {
    use karst_core::{
        build_catalog_graph, compile_bundle, export_openlineage_json, parse_contract_lock_json,
        BundleCompileOptions, ContractLock, CoreJsonValue, CATALOG_GRAPH_API_VERSION_V1,
    };
    use karst_semantics::SemanticRelation;

    let tmp_dir =
        std::env::temp_dir().join(format!("karst_catalog_meta_lineage_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    let models_dir = tmp_dir.join("models");
    std::fs::create_dir_all(&models_dir).unwrap();

    std::fs::write(
        tmp_dir.join("karst.toml"),
        r#"[project]
name = "nav-analytics"
default_env = "prod"

[defaults]
catalog = "internal"
schema = "tenant_demo"

[paths]
models = "models"
"#,
    )
    .unwrap();

    std::fs::write(
        tmp_dir.join("catalog.toml"),
        r#"[[table]]
name = "internal.tenant_demo.patients"
storage = "doris"
comment = "Master patient index"
domain = "clinical"
columns = "patient_id:VARCHAR(64):not_null, mrn:VARCHAR(64):not_null"
"col_comment.mrn" = "Medical record number"
"col_tags.mrn" = "classification:phi"

[[table]]
name = "internal.tenant_demo.facilities"
storage = "doris"
comment = "Healthcare facilities"
domain = "directory"
columns = "id:VARCHAR(64):not_null, facility_name:VARCHAR(128):not_null"

[[table]]
name = "internal.tenant_demo.referrals"
storage = "doris"
comment = "Patient referrals"
domain = "navigation"
relations = "patient_id->patients.patient_id(N:1)[entity=patient]; servicing_facility_id->facilities.id(N:1)[entity=facility]"
columns = "referral_id:VARCHAR(64):not_null, patient_id:VARCHAR(64):not_null, servicing_facility_id:VARCHAR(64):not_null, status:VARCHAR(32):not_null"
"col_comment.servicing_facility_id" = "Facility delivering care"
"col_tags.servicing_facility_id" = "rls:servicing_facility"
"col_enums.status" = "ACTIVE, COMPLETED"
"#,
    )
    .unwrap();

    // Hop 1: staging view projecting renamed FK column, enum column, and scalar PHI expression.
    std::fs::write(
        models_dir.join("stg_referrals.sql"),
        r#"MODEL (
  name internal.tenant_demo.stg_referrals,
  kind VIEW,
  description 'Staging referrals joined with patient MRN'
);
SELECT
  r.referral_id,
  r.servicing_facility_id AS facility_id,
  r.status,
  UPPER(p.mrn) AS normalized_mrn
FROM internal.tenant_demo.referrals AS r
INNER JOIN internal.tenant_demo.patients AS p
  ON r.patient_id = p.patient_id;
"#,
    )
    .unwrap();

    // Hop 2: gold KPI view joining stg_referrals with facilities and aggregating PHI MRN into a count.
    std::fs::write(
        models_dir.join("vw_referral_metrics.sql"),
        r#"-- @karst.owner: pod-pai
-- @karst.domain: navigation
-- @karst.tags: tier:gold, bi:certified
-- @karst.col.referral_count: Distinct patient count per facility
MODEL (
  name internal.tenant_demo.vw_referral_metrics,
  kind VIEW,
  description 'Facility referral KPIs'
);
SELECT
  s.facility_id,
  s.status,
  COUNT(DISTINCT s.normalized_mrn) AS referral_count
FROM internal.tenant_demo.stg_referrals AS s
INNER JOIN internal.tenant_demo.facilities AS f
  ON s.facility_id = f.id
GROUP BY s.facility_id, s.status;
"#,
    )
    .unwrap();

    let project = load_project(&tmp_dir).expect("project loads");
    let dag = build_dag(&project).expect("dag builds");
    let expanded = BTreeMap::new();
    let lineage = build_project_lineage(&project, &dag, &expanded);

    // Check Hop 1 metadata & sensitivity taint propagation.
    let stg_ref = CanonicalTableRef {
        metalake: None,
        catalog: Some("internal".to_string()),
        schema: Some("tenant_demo".to_string()),
        table: "stg_referrals".to_string(),
    };
    let stg_lin = lineage.models.get(&stg_ref).expect("stg_referrals lineage");
    assert_eq!(
        stg_lin.description.as_deref(),
        Some("Staging referrals joined with patient MRN")
    );
    assert_eq!(
        stg_lin
            .column_comments
            .get("facility_id")
            .map(String::as_str),
        Some("Facility delivering care")
    );
    assert!(stg_lin
        .column_tags
        .get("facility_id")
        .is_some_and(|t| t.contains("rls:servicing_facility")));
    assert_eq!(
        stg_lin.column_enums.get("status"),
        Some(&vec!["ACTIVE".to_string(), "COMPLETED".to_string()])
    );
    assert!(
        stg_lin
            .column_tags
            .get("normalized_mrn")
            .is_some_and(|t| t.contains("classification:phi")),
        "scalar UPPER(p.mrn) must propagate classification:phi taint"
    );
    assert!(stg_lin.relations.contains(&SemanticRelation {
        column: "facility_id".to_string(),
        target_table: "facilities".to_string(),
        target_column: "id".to_string(),
        cardinality: "N:1".to_string(),
        entity: Some("facility".to_string()),
    }));

    // Check Hop 2 transitive inheritance + aggregate PHI de-tainting.
    let gold_ref = CanonicalTableRef {
        metalake: None,
        catalog: Some("internal".to_string()),
        schema: Some("tenant_demo".to_string()),
        table: "vw_referral_metrics".to_string(),
    };
    let gold_lin = lineage
        .models
        .get(&gold_ref)
        .expect("vw_referral_metrics lineage");
    assert_eq!(gold_lin.domain.as_deref(), Some("navigation"));
    assert!(gold_lin.tags.contains("tier:gold"));
    assert!(
        gold_lin
            .column_tags
            .get("facility_id")
            .is_some_and(|t| t.contains("rls:servicing_facility")),
        "rls:servicing_facility must propagate transitively across 2 hops"
    );
    assert!(
        !gold_lin
            .column_tags
            .get("referral_count")
            .is_some_and(|t| t.contains("classification:phi")),
        "COUNT(DISTINCT ...) aggregate must clear row-level classification:phi taint"
    );
    assert_eq!(
        gold_lin
            .column_comments
            .get("referral_count")
            .map(String::as_str),
        Some("Distinct patient count per facility")
    );

    // BundleManifest & ContractLock round-trip check.
    let bundle =
        compile_bundle(&project, None, None, &BundleCompileOptions::default()).expect("bundle");
    let gold_obj = bundle
        .manifest
        .objects
        .iter()
        .find(|o| o.name == "vw_referral_metrics")
        .expect("vw_referral_metrics in manifest");
    assert_eq!(
        gold_obj.description.as_deref(),
        Some("Facility referral KPIs")
    );
    assert_eq!(gold_obj.domain.as_deref(), Some("navigation"));
    assert_eq!(gold_obj.tags, vec!["bi:certified", "tier:gold"]);
    let fac_col = gold_obj
        .output_columns
        .iter()
        .find(|c| c.name == "facility_id")
        .unwrap();
    assert_eq!(fac_col.tags, vec!["rls:servicing_facility"]);
    assert!(!fac_col.origins.is_empty());

    let lock = ContractLock::from_bundle(&bundle);
    let lock_json = lock.to_pretty_json();
    let reparsed_lock = parse_contract_lock_json(&lock_json).expect("reparse ContractLock");
    assert_eq!(reparsed_lock, lock);

    // CatalogGraph & OpenLineage v2 exporters check.
    let graph = build_catalog_graph(&project, &lineage);
    assert_eq!(
        graph.get("api_version").and_then(CoreJsonValue::as_str),
        Some(CATALOG_GRAPH_API_VERSION_V1)
    );
    let joins = graph
        .get("inferred_joins")
        .and_then(CoreJsonValue::as_array)
        .expect("inferred_joins array");
    assert!(
        joins.iter().any(|j| {
            j.get("model").and_then(CoreJsonValue::as_str)
                == Some("internal.tenant_demo.vw_referral_metrics")
                && j.get("left_table").and_then(CoreJsonValue::as_str)
                    == Some("internal.tenant_demo.stg_referrals")
                && j.get("left_column").and_then(CoreJsonValue::as_str) == Some("facility_id")
                && j.get("right_table").and_then(CoreJsonValue::as_str)
                    == Some("internal.tenant_demo.facilities")
                && j.get("right_column").and_then(CoreJsonValue::as_str) == Some("id")
        }),
        "expected inferred join edge s.facility_id = f.id in {joins:?}"
    );

    let ol = export_openlineage_json(&project, &lineage, "azra://doris");
    let ol_events = ol.as_array().expect("OpenLineage RunEvent array");
    assert_eq!(ol_events.len(), 2);
    let gold_ev = ol_events
        .iter()
        .find(|e| {
            e.get("job")
                .and_then(|j| j.get("name"))
                .and_then(CoreJsonValue::as_str)
                == Some("internal.tenant_demo.vw_referral_metrics")
        })
        .expect("vw_referral_metrics RunEvent");
    let facets = gold_ev
        .get("outputs")
        .and_then(CoreJsonValue::as_array)
        .and_then(|a| a.first())
        .and_then(|d| d.get("facets"))
        .expect("output dataset facets");
    assert_eq!(
        facets
            .get("documentation")
            .and_then(|d| d.get("description"))
            .and_then(CoreJsonValue::as_str),
        Some("Facility referral KPIs")
    );
    let ref_cnt_tr = facets
        .get("columnLineage")
        .and_then(|cl| cl.get("fields"))
        .and_then(|f| f.get("referral_count"))
        .and_then(|rc| rc.get("inputFields"))
        .and_then(CoreJsonValue::as_array)
        .and_then(|a| a.first())
        .and_then(|inf| inf.get("transformations"))
        .and_then(CoreJsonValue::as_array)
        .and_then(|a| a.first())
        .expect("referral_count transformation");
    assert_eq!(
        ref_cnt_tr.get("type").and_then(CoreJsonValue::as_str),
        Some("INDIRECT")
    );
    assert_eq!(
        ref_cnt_tr.get("subtype").and_then(CoreJsonValue::as_str),
        Some("AGGREGATION")
    );

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn wave2_proto_preserves_unique_key_order_and_drift_flags_reorder() {
    use karst_core::{
        diff_catalog_snapshots, sync_catalog_from_proto_sources, ProtoCatalogSyncOptions,
    };

    let proto = r#"
syntax = "proto3";
package test.v1;

message AuditRow {
  option (proto2type.message).table = {
    table_name: "fhir_audit_event"
    database_scope: "TENANT"
    sync_tier: "INTERNAL_ONLY"
    unique_key_columns: ["tenant_id", "audit_id"]
  };
  string audit_id = 1 [(proto2type.field).column = { doris_type: "VARCHAR(64)", nullable: OPTIONAL_BOOL_FALSE }];
  string tenant_id = 2 [(proto2type.field).column = { doris_type: "VARCHAR(64)", nullable: OPTIONAL_BOOL_FALSE }];
}
"#;

    let vars = BTreeMap::from([("TENANT_SLUG".to_string(), "demo".to_string())]);
    let exp = sync_catalog_from_proto_sources(&[proto], &vars, &ProtoCatalogSyncOptions::default())
        .expect("sync proto");
    let tbl_ref = CanonicalTableRef {
        metalake: None,
        catalog: Some("internal".to_string()),
        schema: Some("tenant_demo".to_string()),
        table: "fhir_audit_event".to_string(),
    };
    let exp_tbl = exp.tables.get(&tbl_ref).expect("audit table");
    assert_eq!(
        exp_tbl
            .properties
            .get("unique_key_columns")
            .map(String::as_str),
        Some("tenant_id,audit_id")
    );

    let mut act = exp.clone();
    act.tables.get_mut(&tbl_ref).unwrap().properties.insert(
        "unique_key_columns".to_string(),
        "audit_id,tenant_id".to_string(),
    );
    let report = diff_catalog_snapshots(&exp, &act);
    assert!(report.has_breaking_drift());
    assert_eq!(report.table_diffs.len(), 1);
    let km = report.table_diffs[0]
        .unique_key_mismatch
        .as_ref()
        .expect("unique_key_mismatch expected");
    assert_eq!(km.expected_keys, vec!["tenant_id", "audit_id"]);
    assert_eq!(km.actual_keys, vec!["audit_id", "tenant_id"]);
    assert!(report.to_json().contains("\"unique_key_mismatch\""));
}

#[test]
fn upstream_manifest_import_resolves_types_tags_and_transitive_chains() {
    use std::collections::BTreeSet;
    use std::time::{SystemTime, UNIX_EPOCH};

    use karst_core::{
        compile_bundle, load_project_with_options, load_upstream_manifest_json,
        BundleCompileOptions, MigrationProvenance, TableMigrationProvenance,
    };
    use karst_semantics::{ColumnMeta, DataType, StorageKind, TableMeta};

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!("karst_upstream_manifest_{nonce}"));
    let up_dir = base.join("upstream");
    let down_dir = base.join("downstream");
    std::fs::create_dir_all(up_dir.join("models")).unwrap();
    std::fs::create_dir_all(down_dir.join("models")).unwrap();

    let toml_tpl = |name: &str| {
        format!(
            "[project]\nname = \"{name}\"\ndefault_env = \"prod\"\n\n\
             [defaults]\ncatalog = \"internal\"\nschema = \"tenant_${{TENANT_SLUG}}\"\n\n\
             [paths]\nmodels = \"models\"\n\n\
             [bundle]\nname = \"{name}\"\ntier = \"analytics\"\nplane = \"product\"\n\
             preserve_vars = [\"TENANT_SLUG\", \"TENANT_BUCKETS\"]\n"
        )
    };
    std::fs::write(up_dir.join("karst.toml"), toml_tpl("upstream-views")).unwrap();
    std::fs::write(
        up_dir.join("models/mv_enriched.sql"),
        "-- @karst.col.patient_id: Canonical patient ID\n\
         -- @karst.col_tags.patient_id: classification:phi\n\
         MODEL (\n\
           name internal.tenant_${TENANT_SLUG}.mv_enriched,\n\
           kind MATERIALIZED_VIEW (refresh MANUAL)\n\
         );\n\
         SELECT patient_id, DATEDIFF(DATE(created_at), init_date) AS days_diff\n\
         FROM internal.tenant_${TENANT_SLUG}.raw_events;\n",
    )
    .unwrap();

    let preserve = BTreeSet::from(["TENANT_SLUG".to_string(), "TENANT_BUCKETS".to_string()]);
    let up_proj =
        load_project_with_options(&up_dir, None, &BTreeMap::new(), &preserve).expect("up loads");

    let mut extra_cat = CatalogSnapshot::default();
    let raw_ref = CanonicalTableRef {
        metalake: None,
        catalog: Some("internal".to_string()),
        schema: Some("tenant_${TENANT_SLUG}".to_string()),
        table: "raw_events".to_string(),
    };
    extra_cat.tables.insert(
        raw_ref.clone(),
        TableMeta {
            table: raw_ref.clone(),
            storage: StorageKind::DorisInternal,
            columns: vec![
                ColumnMeta {
                    name: "patient_id".to_string(),
                    data_type: DataType::VarChar(64),
                    nullable: false,
                    comment: None,
                    field_id: None,
                },
                ColumnMeta {
                    name: "created_at".to_string(),
                    data_type: DataType::Timestamp {
                        precision: 6,
                        tz: karst_semantics::TimestampTz::Ntz,
                    },
                    nullable: false,
                    comment: None,
                    field_id: None,
                },
                ColumnMeta {
                    name: "init_date".to_string(),
                    data_type: DataType::Date,
                    nullable: true,
                    comment: None,
                    field_id: None,
                },
            ],
            partition_keys: vec![],
            properties: BTreeMap::new(),
            tags: BTreeSet::new(),
            upstream_version: None,
        },
    );

    let mut up_prov = MigrationProvenance::default();
    up_prov.tables.insert(
        raw_ref,
        TableMigrationProvenance {
            chain: "flint".to_string(),
            table_version: "20261210000000".to_string(),
            column_versions: BTreeMap::new(),
        },
    );
    let up_bundle = compile_bundle(
        &up_proj,
        Some(&extra_cat),
        Some(&up_prov),
        &BundleCompileOptions {
            preserve_vars: preserve.clone(),
            ..BundleCompileOptions::default()
        },
    )
    .expect("upstream compiles");
    assert_eq!(
        up_bundle.manifest.requires_chains.get("flint"),
        Some(&"20261210000000".to_string())
    );

    let up_json = up_bundle.manifest.to_pretty_json();
    let imported = load_upstream_manifest_json(&up_json).expect("import upstream manifest");
    assert_eq!(imported.bundle_name, "upstream-views");

    // Compile downstream bundle reading upstream MTMV plus an older direct table version
    std::fs::write(down_dir.join("karst.toml"), toml_tpl("downstream-views")).unwrap();
    std::fs::write(
        down_dir.join("models/vw_summary.sql"),
        "MODEL (\n\
           name internal.tenant_${TENANT_SLUG}.vw_summary,\n\
           kind VIEW\n\
         );\n\
         SELECT e.patient_id, e.days_diff\n\
         FROM internal.tenant_${TENANT_SLUG}.mv_enriched e;\n",
    )
    .unwrap();
    let down_proj = load_project_with_options(&down_dir, None, &BTreeMap::new(), &preserve)
        .expect("down loads");
    let mut down_prov = imported.provenance.clone();
    down_prov.tables.insert(
        CanonicalTableRef {
            metalake: None,
            catalog: Some("internal".to_string()),
            schema: Some("tenant_${TENANT_SLUG}".to_string()),
            table: "other_tbl".to_string(),
        },
        TableMigrationProvenance {
            chain: "flint".to_string(),
            table_version: "20261204000000".to_string(),
            column_versions: BTreeMap::new(),
        },
    );
    let down_bundle = compile_bundle(
        &down_proj,
        Some(&imported.catalog),
        Some(&down_prov),
        &BundleCompileOptions {
            preserve_vars: preserve,
            ..BundleCompileOptions::default()
        },
    )
    .expect("downstream compiles");

    let summary_obj = down_bundle
        .manifest
        .objects
        .iter()
        .find(|o| o.name == "vw_summary")
        .expect("vw_summary");
    let pid_col = summary_obj
        .output_columns
        .iter()
        .find(|c| c.name == "patient_id")
        .expect("patient_id");
    assert_eq!(pid_col.data_type.as_deref(), Some("VARCHAR(64)"));
    assert_eq!(pid_col.comment.as_deref(), Some("Canonical patient ID"));
    assert!(pid_col.tags.contains(&"classification:phi".to_string()));
    let diff_col = summary_obj
        .output_columns
        .iter()
        .find(|c| c.name == "days_diff")
        .expect("days_diff");
    assert_eq!(diff_col.data_type.as_deref(), Some("INT"));
    assert_eq!(
        down_bundle.manifest.requires_chains.get("flint"),
        Some(&"20261210000000".to_string())
    );

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn lint_ignore_rule_and_file_glob_helpers() {
    use karst_core::{is_lint_diagnostic_ignored, matches_file_glob, parse_lint_rule_ignore};

    assert!(parse_lint_rule_ignore("no_colon").is_err());
    assert!(parse_lint_rule_ignore(":foo.sql").is_err());
    assert!(parse_lint_rule_ignore("K_NO_SELECT_STAR:").is_err());

    let rule_ig = parse_lint_rule_ignore("K_NO_SCHEDULED_MTMV:*20261204*.sql").expect("valid spec");
    assert!(matches_file_glob(
        "migrations/20261204000001_fhir_analytics_mtmvs.sql",
        "*20261204*.sql"
    ));
    assert!(matches_file_glob(
        "./migrations/20261204000001_fhir_analytics_mtmvs.sql",
        "migrations/20261204*.sql"
    ));
    assert!(!matches_file_glob(
        "migrations/20261210000001_new.sql",
        "*20261204*.sql"
    ));

    let ignore_files = vec!["legacy/*.sql".to_string()];
    let ignore_rules = vec![rule_ig];
    assert!(is_lint_diagnostic_ignored(
        "migrations/20261204000001_fhir_analytics_mtmvs.sql",
        "K_NO_SCHEDULED_MTMV",
        &ignore_files,
        &ignore_rules
    ));
    assert!(is_lint_diagnostic_ignored(
        "migrations/20261204000001_fhir_analytics_mtmvs.sql",
        "k_no_scheduled_mtmv",
        &ignore_files,
        &ignore_rules
    ));
    assert!(!is_lint_diagnostic_ignored(
        "migrations/20261204000001_fhir_analytics_mtmvs.sql",
        "K_NO_SELECT_STAR",
        &ignore_files,
        &ignore_rules
    ));
    assert!(!is_lint_diagnostic_ignored(
        "migrations/20261210000001_new.sql",
        "K_NO_SCHEDULED_MTMV",
        &ignore_files,
        &ignore_rules
    ));
    assert!(is_lint_diagnostic_ignored(
        "legacy/old.sql",
        "K_NO_SELECT_STAR",
        &ignore_files,
        &ignore_rules
    ));
}
