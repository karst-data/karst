use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use karst_adapter_doris::{
    detect_doris_drift, parse_doris_ddl_to_table_meta, poll_alter_table_column, stream_load,
    AlterJobState, AlterPollConfig, DorisAuthMethod, DorisMysqlConfig, DorisMysqlExecutor,
    DriftStatus, SqlExecutor, StreamLoadConfig, StreamLoadFormat, TlsConfig, TlsMode,
};
use karst_semantics::{CanonicalTableRef, ColumnMeta, DataType};
use karst_syntax::ast::{
    DorisBuckets, DorisDistribution, DorisIndex, DorisKeyModel, DorisKeyType, DorisStorageSpec,
    Ident,
};
use karst_syntax::{parse_file, Span};

fn live_doris_config() -> DorisMysqlConfig {
    let host = std::env::var("KARST_TEST_DORIS_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
    let port = std::env::var("KARST_TEST_DORIS_PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(9030);
    let user = std::env::var("KARST_TEST_DORIS_USER").unwrap_or_else(|_| "root".to_string());
    let password = std::env::var("KARST_TEST_DORIS_PASSWORD").unwrap_or_default();
    let tls_mode = std::env::var("KARST_TEST_DORIS_TLS")
        .ok()
        .and_then(|s| TlsMode::parse(&s).ok())
        .unwrap_or(TlsMode::Disable);
    let auth_method = std::env::var("KARST_TEST_DORIS_AUTH")
        .ok()
        .and_then(|s| DorisAuthMethod::parse(&s).ok())
        .unwrap_or(DorisAuthMethod::Auto);

    DorisMysqlConfig {
        host,
        port,
        user,
        password,
        database: None,
        timeout_secs: 30,
        tls: TlsConfig {
            mode: tls_mode,
            ..TlsConfig::default()
        },
        auth_method,
        session_vars: Vec::new(),
    }
}

fn live_doris_http_port() -> u16 {
    std::env::var("KARST_TEST_DORIS_HTTP_PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(8030)
}

fn unique_db_name(prefix: &str) -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(1);
    format!("{prefix}_{}_{}", std::process::id(), nanos % 1_000_000_000)
}

struct DbCleanup<'a> {
    exec: &'a mut DorisMysqlExecutor,
    db: String,
}

impl Drop for DbCleanup<'_> {
    fn drop(&mut self) {
        let _ = self
            .exec
            .execute(&format!("DROP DATABASE IF EXISTS {};", self.db));
    }
}

fn ident(s: &str) -> Ident {
    Ident::new(s, false, Span::new(0, 0))
}

#[test]
#[ignore = "requires live integration stack (docker-compose.integration.yml)"]
fn live_doris_show_create_table_round_trip_and_drift_detection() {
    let mut exec = DorisMysqlExecutor::connect(live_doris_config()).expect("connect Doris FE");
    let db = unique_db_name("karst_it_drift");
    exec.execute(&format!("CREATE DATABASE IF NOT EXISTS {db};"))
        .expect("create db");
    let cleanup = DbCleanup {
        exec: &mut exec,
        db: db.clone(),
    };

    let tbl = format!("{db}.orders");
    cleanup
        .exec
        .execute(&format!(
            "CREATE TABLE {tbl} (\n\
               id BIGINT NOT NULL,\n\
               note STRING NULL,\n\
               INDEX idx_note (note) USING INVERTED\n\
             )\n\
             DUPLICATE KEY(id)\n\
             DISTRIBUTED BY HASH(id) BUCKETS 4\n\
             PROPERTIES (\"replication_allocation\" = \"tag.location.default: 1\");"
        ))
        .expect("create table on live Doris");

    let show = cleanup
        .exec
        .execute(&format!("SHOW CREATE TABLE {tbl};"))
        .expect("SHOW CREATE TABLE");
    let ddl = show.rows[0][1].as_deref().expect("ddl string");
    let parsed_meta = parse_doris_ddl_to_table_meta(
        CanonicalTableRef {
            metalake: None,
            catalog: None,
            schema: Some(db.clone()),
            table: "orders".to_string(),
        },
        ddl,
    )
    .expect("parse live SHOW CREATE TABLE into TableMeta");
    assert!(parsed_meta.columns.iter().any(|c| c.name == "id"));
    assert!(parsed_meta.columns.iter().any(|c| c.name == "note"));

    let desired_cols = vec![
        ColumnMeta {
            name: "id".to_string(),
            data_type: DataType::BigInt,
            nullable: false,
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
    ];
    let desired_storage = DorisStorageSpec {
        key_model: Some(DorisKeyModel {
            key_type: DorisKeyType::Duplicate,
            columns: vec![ident("id")],
        }),
        distributed_by: Some(DorisDistribution::Hash {
            columns: vec![ident("id")],
            buckets: DorisBuckets::Count(4),
        }),
        indexes: vec![DorisIndex {
            name: ident("idx_note"),
            columns: vec![ident("note")],
            using: Some("INVERTED".to_string()),
            properties: Vec::new(),
        }],
        ..DorisStorageSpec::default()
    };

    let rep = detect_doris_drift(cleanup.exec, &tbl, &desired_storage, &desired_cols)
        .expect("detect_doris_drift");
    assert_eq!(rep.status, DriftStatus::NoDrift, "ddl={}", rep.live_ddl);

    let mut plus_col = desired_cols.clone();
    plus_col.push(ColumnMeta {
        name: "extra_tag".to_string(),
        data_type: DataType::String,
        nullable: true,
        comment: None,
        field_id: None,
    });
    let rep_add = detect_doris_drift(cleanup.exec, &tbl, &desired_storage, &plus_col)
        .expect("detect online alter");
    match rep_add.status {
        DriftStatus::OnlineAlter(stmts) => {
            assert!(stmts.iter().any(|s| s.contains("ADD COLUMN extra_tag")));
        }
        other => panic!("expected OnlineAlter, got {other:?}"),
    }

    let mut bad_buckets = desired_storage;
    bad_buckets.distributed_by = Some(DorisDistribution::Hash {
        columns: vec![ident("id")],
        buckets: DorisBuckets::Count(8),
    });
    let rep_rebuild = detect_doris_drift(cleanup.exec, &tbl, &bad_buckets, &desired_cols)
        .expect("detect immutable rebuild");
    assert!(matches!(
        rep_rebuild.status,
        DriftStatus::ImmutableRebuild(_)
    ));
}

#[test]
#[ignore = "requires live integration stack (docker-compose.integration.yml)"]
fn live_doris_online_alter_and_poll_alter_table_column() {
    let mut exec = DorisMysqlExecutor::connect(live_doris_config()).expect("connect Doris FE");
    let db = unique_db_name("karst_it_alter");
    exec.execute(&format!("CREATE DATABASE IF NOT EXISTS {db};"))
        .expect("create db");
    let cleanup = DbCleanup {
        exec: &mut exec,
        db: db.clone(),
    };

    let tbl = format!("{db}.items");
    cleanup
        .exec
        .execute(&format!(
            "CREATE TABLE {tbl} (\n\
               id BIGINT NOT NULL,\n\
               val DOUBLE NULL\n\
             )\n\
             DUPLICATE KEY(id)\n\
             DISTRIBUTED BY HASH(id) BUCKETS 2\n\
             PROPERTIES (\"replication_allocation\" = \"tag.location.default: 1\");"
        ))
        .expect("create table");

    cleanup
        .exec
        .execute(&format!(
            "ALTER TABLE {tbl} ADD COLUMN category VARCHAR(64) NULL;"
        ))
        .expect("alter table add column");

    let state = poll_alter_table_column(
        cleanup.exec,
        &tbl,
        &AlterPollConfig {
            max_attempts: 60,
            poll_interval_ms: 500,
        },
    )
    .expect("poll alter column");
    assert_eq!(state, AlterJobState::Finished);

    let show = cleanup
        .exec
        .execute(&format!("SHOW CREATE TABLE {tbl};"))
        .expect("SHOW CREATE TABLE");
    let ddl = show.rows[0][1].as_deref().unwrap();
    assert!(ddl.contains("category"), "ddl missing category:\n{ddl}");
}

#[test]
#[ignore = "requires live integration stack (docker-compose.integration.yml)"]
fn live_doris_mtmv_creation_and_partition_refresh() {
    let mut exec = DorisMysqlExecutor::connect(live_doris_config()).expect("connect Doris FE");
    let db = unique_db_name("karst_it_mtmv");
    exec.execute(&format!("CREATE DATABASE IF NOT EXISTS {db};"))
        .expect("create db");
    let cleanup = DbCleanup {
        exec: &mut exec,
        db: db.clone(),
    };

    let base_tbl = format!("{db}.base_sales");
    cleanup
        .exec
        .execute(&format!(
            "CREATE TABLE {base_tbl} (\n\
               dt DATE NOT NULL,\n\
               amount BIGINT NOT NULL\n\
             )\n\
             DUPLICATE KEY(dt)\n\
             PARTITION BY RANGE(dt) (\n\
               PARTITION p20261001 VALUES [('2026-10-01'), ('2026-10-02')),\n\
               PARTITION p20261002 VALUES [('2026-10-02'), ('2026-10-03'))\n\
             )\n\
             DISTRIBUTED BY HASH(dt) BUCKETS 2\n\
             PROPERTIES (\"replication_allocation\" = \"tag.location.default: 1\");"
        ))
        .expect("create partitioned base table");

    cleanup
        .exec
        .execute(&format!(
            "INSERT INTO {base_tbl} VALUES ('2026-10-01', 100), ('2026-10-02', 200);"
        ))
        .expect("insert base rows");

    let mv_tbl = format!("{db}.sales_daily_mv");
    cleanup
        .exec
        .execute(&format!(
            "CREATE MATERIALIZED VIEW {mv_tbl}\n\
             BUILD DEFERRED REFRESH COMPLETE ON MANUAL\n\
             PARTITION BY (dt)\n\
             DISTRIBUTED BY HASH(dt) BUCKETS 2\n\
             PROPERTIES (\"replication_allocation\" = \"tag.location.default: 1\")\n\
             AS SELECT dt, SUM(amount) AS total_amount FROM {base_tbl} GROUP BY dt;"
        ))
        .expect("create MTMV");

    cleanup
        .exec
        .execute(&format!("REFRESH MATERIALIZED VIEW {mv_tbl} COMPLETE;"))
        .expect("trigger MTMV refresh");

    let deadline = Instant::now() + Duration::from_secs(60);
    let mut count = 0i64;
    while Instant::now() < deadline {
        if let Ok(res) = cleanup
            .exec
            .execute(&format!("SELECT COUNT(*) FROM {mv_tbl};"))
        {
            if let Some(c) = res
                .rows
                .first()
                .and_then(|r| r.first())
                .and_then(|v| v.as_deref())
                .and_then(|s| s.parse::<i64>().ok())
            {
                if c >= 2 {
                    count = c;
                    break;
                }
            }
        }
        thread::sleep(Duration::from_millis(500));
    }
    assert_eq!(count, 2, "expected 2 aggregated rows in MTMV after refresh");

    let show_mv = cleanup
        .exec
        .execute(&format!("SHOW CREATE MATERIALIZED VIEW {mv_tbl};"))
        .expect("SHOW CREATE MATERIALIZED VIEW");
    let mv_ddl = show_mv.rows[0][1].as_deref().expect("mtmv ddl");
    let parsed = parse_file(mv_ddl);
    assert!(
        parsed.diagnostics.is_empty(),
        "failed to parse live MTMV DDL `{mv_ddl}`: {:?}",
        parsed.diagnostics
    );
}

#[test]
#[ignore = "requires live integration stack (docker-compose.integration.yml)"]
fn live_doris_stream_load_100_continue_and_307_redirect() {
    let cfg = live_doris_config();
    let mut exec = DorisMysqlExecutor::connect(cfg.clone()).expect("connect Doris FE");
    let db = unique_db_name("karst_it_load");
    exec.execute(&format!("CREATE DATABASE IF NOT EXISTS {db};"))
        .expect("create db");
    let cleanup = DbCleanup {
        exec: &mut exec,
        db: db.clone(),
    };

    cleanup
        .exec
        .execute(&format!(
            "CREATE TABLE {db}.users (\n\
               id BIGINT NOT NULL,\n\
               name STRING NOT NULL\n\
             )\n\
             DUPLICATE KEY(id)\n\
             DISTRIBUTED BY HASH(id) BUCKETS 2\n\
             PROPERTIES (\"replication_allocation\" = \"tag.location.default: 1\");"
        ))
        .expect("create stream load target");

    let label = format!("karst_it_load_{}", std::process::id());
    let redirect_host_override = std::env::var("KARST_TEST_DORIS_BE_HOST")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            if cfg!(target_os = "macos") && matches!(cfg.host.as_str(), "127.0.0.1" | "localhost") {
                Some(cfg.host.clone())
            } else {
                None
            }
        });
    let sl_cfg = StreamLoadConfig {
        fe_host: cfg.host.clone(),
        fe_port: live_doris_http_port(),
        user: cfg.user.clone(),
        password: cfg.password.clone(),
        bearer_token: None,
        database: db.clone(),
        table: "users".to_string(),
        label,
        column_separator: ",".to_string(),
        columns: vec!["id".to_string(), "name".to_string()],
        format: StreamLoadFormat::Csv,
        timeout_secs: 30,
        tls: cfg.tls.clone(),
        redirect_host_override,
    };

    let resp = stream_load(&sl_cfg, b"1,alice\n2,bob\n3,carol\n").expect("stream_load");
    assert!(
        resp.status.eq_ignore_ascii_case("Success"),
        "unexpected stream load status: {resp:?}"
    );
    assert_eq!(resp.number_loaded_rows, 3);

    let count_res = cleanup
        .exec
        .execute(&format!("SELECT COUNT(*) FROM {db}.users;"))
        .expect("count loaded rows");
    assert_eq!(count_res.rows[0][0].as_deref(), Some("3"));
}

#[test]
#[ignore = "requires live integration stack (docker-compose.integration.yml)"]
fn live_doris_kill_query_by_attribution_tag() {
    let cfg = live_doris_config();
    let mut admin = DorisMysqlExecutor::connect(cfg.clone()).expect("connect admin Doris FE");
    let tag = format!("wf=it-cancel-{}", std::process::id());
    let sql = format!("/* karst: {tag} step=sleep_test */ SELECT SLEEP(30);");

    let worker = thread::spawn(move || {
        let mut exec = DorisMysqlExecutor::connect(cfg).expect("connect worker Doris FE");
        exec.execute(&sql)
    });

    let start = Instant::now();
    let mut killed_id = None;
    let mut last_plist_debug = String::new();
    let deadline = start + Duration::from_secs(10);
    while Instant::now() < deadline {
        let plist = admin
            .execute("SHOW FULL PROCESSLIST;")
            .expect("SHOW FULL PROCESSLIST");
        let id_idx = plist
            .columns
            .iter()
            .position(|c| c.eq_ignore_ascii_case("id"))
            .unwrap_or(0);
        let info_idx = plist
            .columns
            .iter()
            .position(|c| c.eq_ignore_ascii_case("info"))
            .unwrap_or_else(|| plist.columns.len().saturating_sub(1));
        last_plist_debug = format!("cols={:?} rows={:?}", plist.columns, plist.rows);
        for row in &plist.rows {
            let info = row.get(info_idx).and_then(|c| c.as_deref()).unwrap_or("");
            if info.contains(&tag) && !info.contains("SHOW FULL PROCESSLIST") {
                if let Some(id_str) = row.get(id_idx).and_then(|c| c.as_deref()) {
                    if let Ok(id) = id_str.trim().parse::<u32>() {
                        killed_id = Some(id);
                        break;
                    }
                }
            }
        }
        if killed_id.is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }

    let conn_id = killed_id.unwrap_or_else(|| {
        panic!("expected tagged SLEEP(30) in SHOW FULL PROCESSLIST; last={last_plist_debug}")
    });
    admin.kill_query(conn_id).expect("KILL QUERY succeeded");

    let res = worker.join().expect("worker thread joined");
    assert!(res.is_err(), "expected killed SLEEP(30) to return error");
    assert!(
        start.elapsed() < Duration::from_secs(15),
        "query took too long after KILL QUERY: {:?}",
        start.elapsed()
    );
}
