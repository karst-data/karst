use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use karst_adapter_doris::{AlterPollConfig, DorisMysqlConfig, DorisMysqlExecutor, SqlExecutor};
use karst_core::{
    build_dry_run_plan_with_options, LoadedModel, LoadedProject, MacroContext, MacroRegistry,
    PlanOptions, PlanStep, ProjectConfig,
};
use karst_exec::{
    execute_plan_locally, populate_state_plan_options, EnvStrategyKind, ExecutionConfig,
};
use karst_semantics::{CanonicalTableRef, CatalogSnapshot};
use karst_state::{parse_utc_timestamp, PgConfig, PostgresStateStore, StateError, StateStore};
use karst_syntax::ast::FileItem;
use karst_syntax::parse_file;

fn live_doris_exec() -> DorisMysqlExecutor {
    let host = std::env::var("KARST_TEST_DORIS_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
    let port = std::env::var("KARST_TEST_DORIS_PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(9030);
    let user = std::env::var("KARST_TEST_DORIS_USER").unwrap_or_else(|_| "root".to_string());
    let password = std::env::var("KARST_TEST_DORIS_PASSWORD").unwrap_or_default();
    DorisMysqlExecutor::connect(DorisMysqlConfig {
        host,
        port,
        user,
        password,
        ..DorisMysqlConfig::default()
    })
    .expect("connect live Doris FE")
}

fn live_pg_store() -> PostgresStateStore {
    let url = if let Ok(u) = std::env::var("KARST_TEST_PG_URL") {
        u
    } else {
        let ca_path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../integration/.certs/ca.crt");
        if ca_path.exists() {
            format!(
                "postgresql://karst:karst@127.0.0.1:5432/karst?sslmode=verify-ca&sslrootcert={}",
                ca_path.display()
            )
        } else {
            "postgresql://karst:karst@127.0.0.1:5432/karst?sslmode=require".to_string()
        }
    };
    let cfg = PgConfig::from_url(&url).expect("parse live PG url");
    PostgresStateStore::connect(&cfg).expect("connect live Postgres")
}

fn build_single_model(sql: &str, metalake: &str, db: &str) -> LoadedProject {
    let parsed = parse_file(sql);
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
    let FileItem::Model(def) = parsed.value.into_iter().next().unwrap() else {
        panic!("expected Model");
    };
    let canonical = CanonicalTableRef::resolve(&def.header.name, Some(metalake), None, Some(db))
        .expect("resolve model fqn");
    let loaded = LoadedModel {
        path: PathBuf::from("models/events.sql"),
        canonical_name: canonical,
        def: *def,
        source: sql.to_string(),
    };
    let cfg = ProjectConfig {
        default_metalake: Some(metalake.to_string()),
        ..ProjectConfig::default()
    };
    LoadedProject {
        root: PathBuf::from("."),
        config: cfg,
        catalog: CatalogSnapshot::default(),
        macros: MacroRegistry::default(),
        models: vec![loaded],
        audits: Vec::new(),
        effective_vars: Default::default(),
    }
}

struct ExecDbCleanup<'a> {
    exec: &'a mut DorisMysqlExecutor,
    db: String,
    env_db: String,
}

impl Drop for ExecDbCleanup<'_> {
    fn drop(&mut self) {
        let _ = self
            .exec
            .execute(&format!("DROP DATABASE IF EXISTS {};", self.db));
        let _ = self
            .exec
            .execute(&format!("DROP DATABASE IF EXISTS {};", self.env_db));
    }
}

#[test]
#[ignore = "requires live integration stack (docker-compose.integration.yml)"]
fn live_doris_and_postgres_forward_only_and_watermark_eviction() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(1);
    let suffix = format!("{}_{}", std::process::id(), nanos % 1_000_000_000);
    let db = format!("karst_it_fw_{suffix}");
    let env_name = format!("itfw_{suffix}");
    let env_db = format!("{env_name}_{db}");

    let mut exec = live_doris_exec();
    let state = live_pg_store();
    exec.execute(&format!("CREATE DATABASE IF NOT EXISTS {db};"))
        .expect("create db");
    exec.execute(&format!("CREATE DATABASE IF NOT EXISTS {env_db};"))
        .expect("create virtual env db");
    exec.execute(&format!("CREATE DATABASE IF NOT EXISTS mesh__{db};"))
        .ok();
    let cleanup = ExecDbCleanup {
        exec: &mut exec,
        db: db.clone(),
        env_db,
    };

    cleanup
        .exec
        .execute(&format!(
            "CREATE TABLE {db}.src_events (\n\
               id BIGINT NOT NULL,\n\
               ds DATETIME NOT NULL\n\
             )\n\
             DUPLICATE KEY(id)\n\
             DISTRIBUTED BY HASH(id) BUCKETS 2\n\
             PROPERTIES (\"replication_allocation\" = \"tag.location.default: 1\");"
        ))
        .expect("create src table");
    cleanup
        .exec
        .execute(&format!(
            "INSERT INTO {db}.src_events VALUES (1, '2026-10-01 00:00:00'), (2, '2026-10-02 00:00:00');"
        ))
        .expect("seed src rows");

    let sql_v1 = format!(
        "MODEL (\n\
           name {db}.events,\n\
           kind INCREMENTAL_BY_TIME_RANGE (time_column ds, batch_size '1 DAY'),\n\
           storage DORIS (\n\
             key DUPLICATE (id),\n\
             distributed_by HASH(id) BUCKETS 2,\n\
             properties ('replication_allocation' = 'tag.location.default: 1')\n\
           )\n\
         );\n\
         SELECT CAST(id AS BIGINT) AS id, CAST(ds AS DATETIME) AS ds FROM {db}.src_events WHERE ds >= @start_ts AND ds < @end_ts;"
    );
    let proj_v1 = build_single_model(&sql_v1, "ml", &db);
    let mut ctx_v1 = MacroContext::default_for_env(&env_name, "");
    ctx_v1.start_ts = "2026-10-01 00:00:00".to_string();
    ctx_v1.end_ts = "2026-10-02 00:00:00".to_string();

    let mut opts_v1 = PlanOptions::default();
    populate_state_plan_options(
        &proj_v1,
        &env_name,
        &ctx_v1,
        None,
        &state,
        false,
        &mut opts_v1,
    )
    .expect("populate v1");
    let plan_v1 =
        build_dry_run_plan_with_options(&proj_v1, &env_name, &ctx_v1, None, &opts_v1).unwrap();
    let cfg = ExecutionConfig {
        env_name: env_name.clone(),
        view_cutoff_ts: "2026-10-02 00:00:00".to_string(),
        strategy: EnvStrategyKind::DorisView,
        fail_fast_on_audit: true,
        now_ts: 1_793_404_800,
        expires_at: None,
        temporal_workflow_id: None,
        preserve_unselected_bindings: false,
        alter_poll: Some(AlterPollConfig {
            max_attempts: 60,
            poll_interval_ms: 500,
        }),
    };
    let rep1 = execute_plan_locally(&proj_v1, &plan_v1, cleanup.exec, &state, &cfg)
        .expect("execute v1 locally against live Doris + Postgres");
    assert!(rep1.succeeded);

    let sql_v2 = format!(
        "MODEL (\n\
           name {db}.events,\n\
           kind INCREMENTAL_BY_TIME_RANGE (time_column ds, batch_size '1 DAY'),\n\
           storage DORIS (\n\
             key DUPLICATE (id),\n\
             distributed_by HASH(id) BUCKETS 2,\n\
             properties ('replication_allocation' = 'tag.location.default: 1')\n\
           )\n\
         );\n\
         SELECT CAST(id AS BIGINT) AS id, CAST(ds AS DATETIME) AS ds, 'v2' AS version_tag FROM {db}.src_events WHERE ds >= @start_ts AND ds < @end_ts;"
    );
    let proj_v2 = build_single_model(&sql_v2, "ml", &db);
    let mut ctx_v2 = MacroContext::default_for_env(&env_name, "");
    ctx_v2.start_ts = "2026-10-01 00:00:00".to_string();
    ctx_v2.end_ts = "2026-10-03 00:00:00".to_string();

    let mut opts_v2 = PlanOptions {
        forward_only: true,
        ..PlanOptions::default()
    };
    populate_state_plan_options(
        &proj_v2,
        &env_name,
        &ctx_v2,
        None,
        &state,
        false,
        &mut opts_v2,
    )
    .expect("populate v2 forward-only");
    let plan_v2 =
        build_dry_run_plan_with_options(&proj_v2, &env_name, &ctx_v2, None, &opts_v2).unwrap();
    assert!(!plan_v2
        .steps
        .iter()
        .any(|s| matches!(s, PlanStep::CreatePhysicalTable { .. })));

    let rep2 = execute_plan_locally(&proj_v2, &plan_v2, cleanup.exec, &state, &cfg)
        .expect("execute v2 forward-only locally");
    assert!(rep2.succeeded);

    let model_fqn = format!("ml.{db}.events");
    let v2_snap = &plan_v2.models[0].fingerprints.snapshot_id;
    assert_eq!(
        state
            .get_snapshot_change_meta(v2_snap)
            .unwrap()
            .0
            .as_deref(),
        Some("forward_only")
    );
    let d3 = parse_utc_timestamp("2026-10-03 00:00:00").unwrap();
    let w_err = state
        .can_evict_hot_partitions(&env_name, &model_fqn, d3)
        .expect_err("non-hybrid/uncovered cold watermark blocks eviction");
    assert!(matches!(w_err, StateError::WatermarkViolation(_)));
}
