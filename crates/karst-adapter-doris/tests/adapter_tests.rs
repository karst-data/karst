use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use karst_adapter_doris::{
    caching_sha2_password_scramble, detect_doris_drift_from_ddl, mysql_native_password_scramble,
    poll_alter_table_column, stream_load, AlterJobState, AlterPollConfig, DorisAuthMethod,
    DorisMysqlConfig, DorisMysqlExecutor, DorisViewEnv, DriftStatus, IcebergBranchWapEnv,
    MockSqlExecutor, QueryResult, SqlExecutor, StreamLoadConfig, StreamLoadFormat, TlsConfig,
    TlsMode, VirtualEnvBinding, VirtualEnvStrategy,
};
use karst_net::tls::{accept_tls_stream, build_server_config_from_pem};
use karst_semantics::{ColumnMeta, DataType};
use karst_syntax::ast::{
    DorisBuckets, DorisDistribution, DorisIndex, DorisKeyModel, DorisKeyType, DorisStorageSpec,
    Ident,
};
use karst_syntax::{parse_file, Span};

fn mysql_write_pkt(stream: &mut impl Write, seq: u8, payload: &[u8]) {
    let len = payload.len();
    let hdr = [
        (len & 0xff) as u8,
        ((len >> 8) & 0xff) as u8,
        ((len >> 16) & 0xff) as u8,
        seq,
    ];
    stream.write_all(&hdr).unwrap();
    stream.write_all(payload).unwrap();
    stream.flush().unwrap();
}

fn mysql_read_pkt(stream: &mut impl Read) -> (u8, Vec<u8>) {
    let mut hdr = [0u8; 4];
    stream.read_exact(&mut hdr).unwrap();
    let len = (hdr[0] as usize) | ((hdr[1] as usize) << 8) | ((hdr[2] as usize) << 16);
    let mut payload = vec![0u8; len];
    stream.read_exact(&mut payload).unwrap();
    (hdr[3], payload)
}

fn push_lenenc_str(out: &mut Vec<u8>, s: &str) {
    out.push(s.len() as u8);
    out.extend_from_slice(s.as_bytes());
}

fn build_col_def(name: &str) -> Vec<u8> {
    let mut p = Vec::new();
    push_lenenc_str(&mut p, "def");
    push_lenenc_str(&mut p, "db");
    push_lenenc_str(&mut p, "tbl");
    push_lenenc_str(&mut p, "tbl");
    push_lenenc_str(&mut p, name);
    push_lenenc_str(&mut p, name);
    p.push(0x0c);
    p.extend_from_slice(&[33, 0]); // charset
    p.extend_from_slice(&255u32.to_le_bytes()); // col length
    p.push(0xfd); // VARCHAR
    p.extend_from_slice(&[0, 0]); // flags
    p.push(0); // decimals
    p.extend_from_slice(&[0, 0]); // filler
    p
}

#[test]
fn mysql_wire_handshake_query_and_kill() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let seen_queries = Arc::new(Mutex::new(Vec::<String>::new()));
    let seen_bg = Arc::clone(&seen_queries);

    thread::spawn(move || {
        let scramble: [u8; 20] = *b"12345678abcdefghijkl";
        let expected_token = mysql_native_password_scramble("doris_secret", &scramble);

        for conn_num in 0..2u32 {
            let (mut stream, _) = listener.accept().unwrap();
            let conn_id = 700 + conn_num;
            let mut hs = Vec::new();
            hs.push(10); // protocol v10
            hs.extend_from_slice(b"8.0.29-Doris-4.0.0\0");
            hs.extend_from_slice(&conn_id.to_le_bytes());
            hs.extend_from_slice(&scramble[..8]);
            hs.push(0); // filler
            hs.extend_from_slice(&0xffffu16.to_le_bytes());
            hs.push(33); // charset
            hs.extend_from_slice(&2u16.to_le_bytes());
            hs.extend_from_slice(&0x0008u16.to_le_bytes());
            hs.push(21); // auth plugin data len
            hs.extend_from_slice(&[0u8; 10]);
            hs.extend_from_slice(&scramble[8..20]);
            hs.push(0);
            hs.extend_from_slice(b"mysql_native_password\0");
            mysql_write_pkt(&mut stream, 0, &hs);

            let (seq, auth_pkt) = mysql_read_pkt(&mut stream);
            assert_eq!(seq, 1);
            // Verify auth token starts after 32 header bytes + "root\0" + len(20)
            let user_start = 32;
            assert_eq!(&auth_pkt[user_start..user_start + 5], b"root\0");
            assert_eq!(auth_pkt[user_start + 5], 20);
            assert_eq!(&auth_pkt[user_start + 6..user_start + 26], &expected_token);

            // OK packet
            mysql_write_pkt(&mut stream, 2, &[0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00]);

            let (_, cmd_pkt) = mysql_read_pkt(&mut stream);
            assert_eq!(cmd_pkt[0], 0x03);
            let sql = String::from_utf8_lossy(&cmd_pkt[1..]).to_string();
            let is_kill = sql.starts_with("KILL QUERY");
            seen_bg.lock().unwrap().push(sql);

            if is_kill {
                mysql_write_pkt(&mut stream, 1, &[0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00]);
            } else {
                // ResultSet: 2 columns, 1 row with NULL second col
                mysql_write_pkt(&mut stream, 1, &[2]);
                mysql_write_pkt(&mut stream, 2, &build_col_def("id"));
                mysql_write_pkt(&mut stream, 3, &build_col_def("note"));
                mysql_write_pkt(&mut stream, 4, &[0xFE, 0, 0, 2, 0]);
                let mut row1 = Vec::new();
                push_lenenc_str(&mut row1, "42");
                row1.push(0xFB); // NULL
                mysql_write_pkt(&mut stream, 5, &row1);
                mysql_write_pkt(&mut stream, 6, &[0xFE, 0, 0, 2, 0]);
            }
        }
    });

    let mut exec = DorisMysqlExecutor::connect(DorisMysqlConfig {
        host: addr.ip().to_string(),
        port: addr.port(),
        user: "root".to_string(),
        password: "doris_secret".to_string(),
        database: Some("silver".to_string()),
        timeout_secs: 5,
        ..DorisMysqlConfig::default()
    })
    .expect("connect to mock MySQL FE");
    assert_eq!(exec.connection_id(), Some(700));

    let res = exec.execute("SELECT 42 AS id, NULL AS note;").unwrap();
    assert_eq!(res.columns, vec!["id", "note"]);
    assert_eq!(res.rows, vec![vec![Some("42".to_string()), None]]);

    exec.kill_query(700).expect("kill_query executes cleanly");

    let recorded = seen_queries.lock().unwrap();
    assert_eq!(recorded[0], "SELECT 42 AS id, NULL AS note;");
    assert_eq!(recorded[1], "KILL QUERY 700");
}

#[test]
fn stream_load_follows_307_redirect_to_be() {
    let be_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let be_addr = be_listener.local_addr().unwrap();
    let fe_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let fe_addr = fe_listener.local_addr().unwrap();

    let be_thread = thread::spawn(move || {
        let (mut stream, _) = be_listener.accept().unwrap();
        let mut raw = Vec::new();
        let mut buf = [0u8; 4096];
        let head_end;
        loop {
            let n = stream.read(&mut buf).unwrap();
            raw.extend_from_slice(&buf[..n]);
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                head_end = pos;
                break;
            }
        }
        let head = String::from_utf8_lossy(&raw[..head_end]).to_string();
        assert!(head.contains("PUT /api/bronze/seed_codes/_stream_load HTTP/1.1"));
        assert!(head.contains("label: karst_seed_1"));
        assert!(head.contains("column_separator: ,"));

        let cl: usize = head
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse().ok())
                    .flatten()
            })
            .unwrap_or(0);
        let mut body = raw[head_end + 4..].to_vec();
        while body.len() < cl {
            let n = stream.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            body.extend_from_slice(&buf[..n]);
        }
        assert_eq!(
            String::from_utf8_lossy(&body[..cl]),
            "US,United States\nCA,Canada\n"
        );

        let json_resp = r#"{"TxnId": 99, "Label": "karst_seed_1", "Status": "Success", "Message": "OK", "NumberLoadedRows": 2, "NumberFilteredRows": 0}"#;
        let http_resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json_resp}",
            json_resp.len()
        );
        stream.write_all(http_resp.as_bytes()).unwrap();
        stream.flush().unwrap();
    });

    thread::spawn(move || {
        let (mut stream, _) = fe_listener.accept().unwrap();
        let mut buf = [0u8; 4096];
        let _ = stream.read(&mut buf).unwrap();
        let redirect = format!(
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://root:@{be_addr}/api/bronze/seed_codes/_stream_load\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(redirect.as_bytes()).unwrap();
        stream.flush().unwrap();
    });

    let cfg = StreamLoadConfig {
        fe_host: fe_addr.ip().to_string(),
        fe_port: fe_addr.port(),
        user: "root".to_string(),
        password: "".to_string(),
        database: "bronze".to_string(),
        table: "seed_codes".to_string(),
        label: "karst_seed_1".to_string(),
        column_separator: ",".to_string(),
        columns: vec!["code".to_string(), "name".to_string()],
        format: StreamLoadFormat::Csv,
        timeout_secs: 5,
        ..StreamLoadConfig::default()
    };

    let resp = stream_load(&cfg, b"US,United States\nCA,Canada\n").unwrap();
    be_thread.join().unwrap();
    assert_eq!(resp.txn_id, Some(99));
    assert_eq!(resp.status, "Success");
    assert_eq!(resp.number_loaded_rows, 2);
    assert_eq!(resp.number_filtered_rows, 0);
}

#[test]
fn drift_detector_no_drift_online_alter_and_immutable_rebuild() {
    let live_ddl = r#"
CREATE TABLE `orders` (
  `order_id` VARCHAR(64) NOT NULL,
  `amount` DECIMAL(18, 2) NULL,
  INDEX idx_order (`order_id`) USING INVERTED
) ENGINE=OLAP
UNIQUE KEY(`order_id`)
DISTRIBUTED BY HASH(`order_id`) BUCKETS 16
PROPERTIES (
  "replication_num" = "3"
);
"#;

    let id = |s: &str| Ident::new(s, false, Span::default());
    let desired_cols = vec![
        ColumnMeta {
            name: "order_id".to_string(),
            data_type: DataType::VarChar(64),
            nullable: false,
            comment: None,
            field_id: None,
        },
        ColumnMeta {
            name: "amount".to_string(),
            data_type: DataType::Decimal {
                precision: 18,
                scale: 2,
            },
            nullable: true,
            comment: None,
            field_id: None,
        },
    ];
    let base_storage = DorisStorageSpec {
        key_model: Some(DorisKeyModel {
            key_type: DorisKeyType::Unique,
            columns: vec![id("order_id")],
        }),
        partition_by: None,
        distributed_by: Some(DorisDistribution::Hash {
            columns: vec![id("order_id")],
            buckets: DorisBuckets::Count(16),
        }),
        indexes: vec![DorisIndex {
            name: id("idx_order"),
            columns: vec![id("order_id")],
            using: Some("INVERTED".to_string()),
            properties: Vec::new(),
        }],
        colocate_with: None,
        properties: vec![("replication_num".to_string(), "3".to_string())],
    };

    // 1. NoDrift
    let r1 = detect_doris_drift_from_ddl("silver.orders", &base_storage, &desired_cols, live_ddl)
        .unwrap();
    assert_eq!(r1.status, DriftStatus::NoDrift);

    // 2. OnlineAlter: nullable column + new index + property change
    let mut online_cols = desired_cols.clone();
    online_cols.push(ColumnMeta {
        name: "country".to_string(),
        data_type: DataType::String,
        nullable: true,
        comment: None,
        field_id: None,
    });
    let mut online_storage = base_storage.clone();
    online_storage.indexes.push(DorisIndex {
        name: id("idx_country"),
        columns: vec![id("country")],
        using: Some("INVERTED".to_string()),
        properties: Vec::new(),
    });
    online_storage.properties = vec![("replication_num".to_string(), "1".to_string())];

    let r2 = detect_doris_drift_from_ddl("silver.orders", &online_storage, &online_cols, live_ddl)
        .unwrap();
    match r2.status {
        DriftStatus::OnlineAlter(alters) => {
            assert_eq!(alters.len(), 3);
            assert!(alters[0].contains("ADD COLUMN country STRING NULL"));
            assert!(alters[1].contains("ADD INDEX idx_country (country) USING INVERTED"));
            assert!(alters[2].contains("SET ('replication_num' = '1')"));
        }
        other => panic!("expected OnlineAlter, got {other:?}"),
    }

    // 3. ImmutableRebuild: bucket count changed from 16 to 32
    let mut immut_storage = base_storage;
    immut_storage.distributed_by = Some(DorisDistribution::Hash {
        columns: vec![id("order_id")],
        buckets: DorisBuckets::Count(32),
    });
    let r3 = detect_doris_drift_from_ddl("silver.orders", &immut_storage, &desired_cols, live_ddl)
        .unwrap();
    assert!(matches!(r3.status, DriftStatus::ImmutableRebuild(_)));
}

#[test]
fn poll_alter_table_column_transitions_and_cancel() {
    let mut mock = MockSqlExecutor::new();
    let cols = vec!["JobId".to_string(), "State".to_string(), "Msg".to_string()];
    mock.push_response(QueryResult {
        columns: cols.clone(),
        rows: vec![vec![
            Some("1".to_string()),
            Some("PENDING".to_string()),
            Some("".to_string()),
        ]],
        ..QueryResult::default()
    });
    mock.push_response(QueryResult {
        columns: cols.clone(),
        rows: vec![vec![
            Some("1".to_string()),
            Some("RUNNING".to_string()),
            Some("".to_string()),
        ]],
        ..QueryResult::default()
    });
    mock.push_response(QueryResult {
        columns: cols.clone(),
        rows: vec![vec![
            Some("1".to_string()),
            Some("FINISHED".to_string()),
            Some("".to_string()),
        ]],
        ..QueryResult::default()
    });

    let cfg = AlterPollConfig {
        max_attempts: 5,
        poll_interval_ms: 0,
    };
    let final_state = poll_alter_table_column(&mut mock, "silver.orders", &cfg).unwrap();
    assert_eq!(final_state, AlterJobState::Finished);
    assert_eq!(mock.executed_sql().len(), 3);

    mock.push_response(QueryResult {
        columns: cols,
        rows: vec![vec![
            Some("2".to_string()),
            Some("CANCELLED".to_string()),
            Some("type mismatch".to_string()),
        ]],
        ..QueryResult::default()
    });
    let cancelled = poll_alter_table_column(&mut mock, "silver.orders", &cfg).unwrap();
    assert_eq!(
        cancelled,
        AlterJobState::Cancelled("type mismatch".to_string())
    );
}

#[test]
fn virtual_env_doris_and_iceberg_wap_round_trip() {
    let binding = VirtualEnvBinding {
        env_name: "pr_42".to_string(),
        model_name: "lakehouse.gold.events".to_string(),
        virtual_view_fqn: "lakehouse.pr_42_gold.events".to_string(),
        primary_table_fqn: "mesh__gold.events__abc_hot".to_string(),
        cold_table_fqn: Some("lakehouse.mesh__gold.events__abc_cold".to_string()),
        watermark_column: Some("event_ts".to_string()),
        view_cutoff_ts: Some("2026-11-29 00:00:00".to_string()),
        columns: vec!["event_id".to_string(), "event_ts".to_string()],
        rollback_tag: None,
    };

    let doris_env = DorisViewEnv;
    let mut mock = MockSqlExecutor::new();
    let stmts = doris_env
        .promote(&mut mock, std::slice::from_ref(&binding))
        .unwrap();
    assert_eq!(stmts.len(), 1);
    assert!(stmts[0].contains("UNION ALL"));
    let parsed_doris = parse_file(&stmts[0]);
    assert!(
        parsed_doris.diagnostics.is_empty(),
        "DorisViewEnv SQL diagnostics: {:?}",
        parsed_doris.diagnostics
    );

    let wap_env = IcebergBranchWapEnv::default();
    let wap_stmts = wap_env.promote(&mut mock, &[binding]).unwrap();
    assert_eq!(wap_stmts.len(), 2);
    assert!(wap_stmts[0].contains("CREATE OR REPLACE BRANCH wap_pr_42"));
    assert!(wap_stmts[1].contains("@branch(wap_pr_42)"));
    for sql in &wap_stmts {
        let p = parse_file(sql);
        assert!(
            p.diagnostics.is_empty(),
            "IcebergBranchWapEnv SQL `{sql}` failed parse: {:?}",
            p.diagnostics
        );
    }

    let prod_binding = VirtualEnvBinding {
        env_name: "prod".to_string(),
        model_name: "lakehouse.silver.orders".to_string(),
        virtual_view_fqn: "lakehouse.prod_silver.orders".to_string(),
        primary_table_fqn: "lakehouse.mesh__silver.orders__xyz".to_string(),
        cold_table_fqn: None,
        watermark_column: None,
        view_cutoff_ts: None,
        columns: vec!["order_id".to_string()],
        rollback_tag: None,
    };
    let prod_stmts = wap_env.promote(&mut mock, &[prod_binding]).unwrap();
    assert_eq!(prod_stmts.len(), 3);
    assert!(prod_stmts[0].contains("FAST FORWARD 'main' TO 'wap_prod'"));
    assert!(prod_stmts[1].contains("CREATE OR REPLACE TAG wap_prod_latest"));
    assert!(prod_stmts[2].contains("CREATE OR REPLACE VIEW lakehouse.prod_silver.orders"));
    for sql in &prod_stmts {
        let p = parse_file(sql);
        assert!(
            p.diagnostics.is_empty(),
            "prod WAP SQL `{sql}` failed parse: {:?}",
            p.diagnostics
        );
    }

    let rollback_sql =
        wap_env.render_rollback_sql("lakehouse.mesh__silver.orders__xyz", "wap_prod_latest");
    assert_eq!(
        rollback_sql,
        "ALTER TABLE lakehouse.mesh__silver.orders__xyz FAST FORWARD 'main' TO 'wap_prod_latest';"
    );
    let p_rb = parse_file(&rollback_sql);
    assert!(
        p_rb.diagnostics.is_empty(),
        "rollback SQL `{rollback_sql}` failed parse: {:?}",
        p_rb.diagnostics
    );
}

#[test]
fn sync_doris_schema_parses_show_tables_and_create_ddl_into_snapshot() {
    use karst_adapter_doris::sync_doris_schema;
    use karst_semantics::{CanonicalTableRef, StorageKind};

    let mut mock = MockSqlExecutor::new();
    // 1. SHOW TABLES FROM internal.bronze;
    mock.push_response(QueryResult {
        columns: vec!["Tables_in_bronze".to_string()],
        rows: vec![vec![Some("orders_raw".to_string())]],
        affected_rows: 0,
        connection_id: None,
    });
    // 2. SHOW CREATE TABLE internal.bronze.orders_raw;
    let live_ddl = r#"
CREATE TABLE `orders_raw` (
  `order_id` BIGINT NOT NULL,
  `net_revenue` DECIMAL(18, 2) NULL COMMENT 'net order total'
) ENGINE=OLAP
DUPLICATE KEY(`order_id`)
DISTRIBUTED BY HASH(`order_id`) BUCKETS 8
PROPERTIES ("replication_num" = "3");
"#;
    mock.push_response(QueryResult {
        columns: vec!["Table".to_string(), "Create Table".to_string()],
        rows: vec![vec![
            Some("orders_raw".to_string()),
            Some(live_ddl.to_string()),
        ]],
        affected_rows: 0,
        connection_id: None,
    });

    let snap = sync_doris_schema(&mut mock, Some("prod_ml"), "internal", "bronze")
        .expect("sync_doris_schema succeeds");
    assert_eq!(snap.tables.len(), 1);
    let key = CanonicalTableRef {
        metalake: Some("prod_ml".to_string()),
        catalog: Some("internal".to_string()),
        schema: Some("bronze".to_string()),
        table: "orders_raw".to_string(),
    };
    let meta = &snap.tables[&key];
    assert_eq!(meta.storage, StorageKind::DorisInternal);
    assert_eq!(meta.columns.len(), 2);
    assert_eq!(meta.columns[0].data_type, DataType::BigInt);
    assert!(!meta.columns[0].nullable);
    assert_eq!(
        meta.columns[1].data_type,
        DataType::Decimal {
            precision: 18,
            scale: 2
        }
    );
    assert_eq!(
        meta.properties.get("replication_num").map(String::as_str),
        Some("3")
    );
}

#[test]
fn sync_catalog_from_ddl_dir_ingests_templated_migrations_and_iceberg() {
    use std::collections::BTreeMap;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    use karst_adapter_doris::sync_catalog_from_ddl_dir;
    use karst_semantics::{CanonicalTableRef, StorageKind};

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "karst_ddl_dir_test_{}_{}",
        std::process::id(),
        nonce
    ));
    fs::create_dir_all(&dir).unwrap();

    fs::write(
        dir.join("001_doris.sql"),
        r#"
CREATE TABLE internal.tenant_${TENANT_SLUG}.events (
  event_id VARCHAR(64) NOT NULL,
  created_at DATETIMEV2(3) NULL
) ENGINE=OLAP
UNIQUE KEY(event_id)
DISTRIBUTED BY HASH(event_id) BUCKETS ${TENANT_BUCKETS}
PROPERTIES ("replication_num" = "1");
"#,
    )
    .unwrap();

    fs::write(
        dir.join("002_iceberg.sql"),
        r#"
CREATE TABLE iceberg.tenant_${TENANT_SLUG}.archive_events (
  event_id STRING NOT NULL,
  payload_raw STRING NULL
)
PARTITION BY (days(event_id))
PROPERTIES ("write.parquet.compression-codec" = "zstd");
"#,
    )
    .unwrap();

    // Lexical replay overrides 001_doris.sql if recreated in a later file
    fs::write(
        dir.join("003_doris_v2.sql"),
        r#"
CREATE TABLE internal.tenant_${TENANT_SLUG}.events (
  event_id VARCHAR(64) NOT NULL,
  created_at DATETIMEV2(3) NULL,
  tenant_id VARCHAR(32) NOT NULL
) ENGINE=OLAP
UNIQUE KEY(event_id)
DISTRIBUTED BY HASH(event_id) BUCKETS ${TENANT_BUCKETS};
"#,
    )
    .unwrap();

    let mut vars = BTreeMap::new();
    vars.insert("TENANT_SLUG".to_string(), "acme".to_string());
    vars.insert("TENANT_BUCKETS".to_string(), "8".to_string());

    let snap = sync_catalog_from_ddl_dir(&dir, &vars, None, Some("internal"), None)
        .expect("sync_catalog_from_ddl_dir succeeds");
    let _ = fs::remove_dir_all(&dir);

    assert_eq!(snap.tables.len(), 2);

    let doris_key = CanonicalTableRef {
        metalake: None,
        catalog: Some("internal".to_string()),
        schema: Some("tenant_acme".to_string()),
        table: "events".to_string(),
    };
    let doris_meta = &snap.tables[&doris_key];
    assert_eq!(doris_meta.storage, StorageKind::DorisInternal);
    assert_eq!(doris_meta.columns.len(), 3);

    let ice_key = CanonicalTableRef {
        metalake: None,
        catalog: Some("iceberg".to_string()),
        schema: Some("tenant_acme".to_string()),
        table: "archive_events".to_string(),
    };
    let ice_meta = &snap.tables[&ice_key];
    assert_eq!(ice_meta.storage, StorageKind::Iceberg);
    assert_eq!(ice_meta.columns.len(), 2);
}

#[test]
fn drift_detector_flags_immutable_props_and_ann_index_properties() {
    let live_ddl = r#"
CREATE TABLE `docs_vec` (
  `id` VARCHAR(64) NOT NULL,
  `updated_at` DATETIMEV2(3) NOT NULL,
  `embedding` ARRAY<FLOAT> NOT NULL,
  INDEX idx_ann (`embedding`) USING ANN PROPERTIES ("index_type" = "hnsw", "metric_type" = "l2", "dim" = "768")
) ENGINE=OLAP
UNIQUE KEY(`id`)
DISTRIBUTED BY HASH(`id`) BUCKETS 8
PROPERTIES (
  "function_column.sequence_col" = "updated_at",
  "storage_vault_name" = "s3_vault_a",
  "replication_num" = "3"
);
"#;

    use karst_semantics::TimestampTz;
    let id = |s: &str| Ident::new(s, false, Span::default());
    let desired_cols = vec![
        ColumnMeta {
            name: "id".to_string(),
            data_type: DataType::VarChar(64),
            nullable: false,
            comment: None,
            field_id: None,
        },
        ColumnMeta {
            name: "updated_at".to_string(),
            data_type: DataType::Timestamp {
                precision: 3,
                tz: TimestampTz::Ntz,
            },
            nullable: false,
            comment: None,
            field_id: None,
        },
        ColumnMeta {
            name: "embedding".to_string(),
            data_type: DataType::Array(Box::new(DataType::Float)),
            nullable: false,
            comment: None,
            field_id: None,
        },
    ];
    let base_storage = DorisStorageSpec {
        key_model: Some(DorisKeyModel {
            key_type: DorisKeyType::Unique,
            columns: vec![id("id")],
        }),
        partition_by: None,
        distributed_by: Some(DorisDistribution::Hash {
            columns: vec![id("id")],
            buckets: DorisBuckets::Count(8),
        }),
        indexes: vec![DorisIndex {
            name: id("idx_ann"),
            columns: vec![id("embedding")],
            using: Some("ANN".to_string()),
            properties: vec![
                ("index_type".to_string(), "hnsw".to_string()),
                ("metric_type".to_string(), "l2".to_string()),
                ("dim".to_string(), "768".to_string()),
            ],
        }],
        colocate_with: None,
        properties: vec![
            (
                "function_column.sequence_col".to_string(),
                "updated_at".to_string(),
            ),
            ("storage_vault_name".to_string(), "s3_vault_a".to_string()),
            ("replication_num".to_string(), "3".to_string()),
        ],
    };

    // 1. Immutable sequence_col / storage_vault_name change triggers ImmutableRebuild
    let mut changed_seq = base_storage.clone();
    changed_seq.properties[0].1 = "created_at".to_string();
    let r_seq =
        detect_doris_drift_from_ddl("silver.docs_vec", &changed_seq, &desired_cols, live_ddl)
            .unwrap();
    assert!(matches!(r_seq.status, DriftStatus::ImmutableRebuild(_)));

    let mut changed_vault = base_storage.clone();
    changed_vault.properties[1].1 = "s3_vault_b".to_string();
    let r_vault =
        detect_doris_drift_from_ddl("silver.docs_vec", &changed_vault, &desired_cols, live_ddl)
            .unwrap();
    assert!(matches!(r_vault.status, DriftStatus::ImmutableRebuild(_)));

    // 2. Modified ANN index properties emit DROP INDEX + ADD INDEX ... USING ANN PROPERTIES (...)
    let mut changed_ann = base_storage;
    changed_ann.indexes[0].properties[1].1 = "cosine".to_string();
    let r_ann =
        detect_doris_drift_from_ddl("silver.docs_vec", &changed_ann, &desired_cols, live_ddl)
            .unwrap();
    match r_ann.status {
        DriftStatus::OnlineAlter(alters) => {
            assert_eq!(alters.len(), 2);
            assert_eq!(alters[0], "ALTER TABLE silver.docs_vec DROP INDEX idx_ann;");
            assert!(alters[1].contains("ADD INDEX idx_ann (embedding) USING ANN PROPERTIES"));
            assert!(alters[1].contains("'metric_type' = 'cosine'"));
        }
        other => panic!("expected OnlineAlter for ANN change, got {other:?}"),
    }
}

#[test]
fn sync_catalog_detects_external_iceberg_catalogs_and_explicit_overrides() {
    use std::collections::{BTreeMap, BTreeSet};

    use karst_adapter_doris::{sync_catalog_from_ddl_str_with_options, DdlCatalogSyncOptions};
    use karst_semantics::{CanonicalTableRef, StorageKind};

    let sql = r#"
CREATE TABLE internal.tenant_${TENANT_SLUG}.patients (
  patient_id VARCHAR(64) NOT NULL
) ENGINE=OLAP
UNIQUE KEY(patient_id)
DISTRIBUTED BY HASH(patient_id) BUCKETS ${TENANT_BUCKETS}
PROPERTIES ("replication_num" = "3");

CREATE TABLE azra_lake.tenant_${TENANT_SLUG}.patients (
  patient_id VARCHAR(64) NOT NULL,
  first_name VARCHAR(128) NULL
)
PROPERTIES (
  "compression_codec" = "zstd",
  "write.parquet.bloom-filter-enabled.column.patient_id" = "true"
);

CREATE TABLE custom_warehouse.tenant_${TENANT_SLUG}.claims (
  claim_id VARCHAR(64) NOT NULL
);
"#;

    let mut vars = BTreeMap::new();
    vars.insert("TENANT_SLUG".to_string(), "acme".to_string());
    vars.insert("TENANT_BUCKETS".to_string(), "8".to_string());

    let mut iceberg_catalogs = BTreeSet::new();
    iceberg_catalogs.insert("custom_warehouse".to_string());

    let opts = DdlCatalogSyncOptions {
        default_metalake: None,
        default_catalog: Some("internal".to_string()),
        default_schema: None,
        iceberg_catalogs,
    };

    let snap = sync_catalog_from_ddl_str_with_options(sql, &vars, &opts)
        .expect("sync_catalog_from_ddl_str_with_options succeeds");
    assert_eq!(snap.tables.len(), 3);

    let doris_key = CanonicalTableRef {
        metalake: None,
        catalog: Some("internal".to_string()),
        schema: Some("tenant_acme".to_string()),
        table: "patients".to_string(),
    };
    assert_eq!(snap.tables[&doris_key].storage, StorageKind::DorisInternal);

    let azra_key = CanonicalTableRef {
        metalake: None,
        catalog: Some("azra_lake".to_string()),
        schema: Some("tenant_acme".to_string()),
        table: "patients".to_string(),
    };
    assert_eq!(snap.tables[&azra_key].storage, StorageKind::Iceberg);

    let custom_key = CanonicalTableRef {
        metalake: None,
        catalog: Some("custom_warehouse".to_string()),
        schema: Some("tenant_acme".to_string()),
        table: "claims".to_string(),
    };
    assert_eq!(snap.tables[&custom_key].storage, StorageKind::Iceberg);
}

#[test]
fn sync_catalog_from_ddl_dirs_merges_platform_and_tenant_dirs() {
    use std::collections::BTreeMap;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    use karst_adapter_doris::{sync_catalog_from_ddl_dirs_with_options, DdlCatalogSyncOptions};
    use karst_semantics::{CanonicalTableRef, StorageKind};

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!(
        "karst_ddl_dirs_merge_{}_{}",
        std::process::id(),
        nonce
    ));
    let d1 = base.join("platform");
    let d2 = base.join("tenant");
    fs::create_dir_all(&d1).unwrap();
    fs::create_dir_all(&d2).unwrap();

    fs::write(
        d1.join("01_codes.sql"),
        "CREATE TABLE internal.platform.codes (code VARCHAR(16) NOT NULL) DUPLICATE KEY(code) DISTRIBUTED BY HASH(code) BUCKETS 4;\n\
         CREATE TABLE internal.tenant_${TENANT_SLUG}.shared (id BIGINT NOT NULL) DUPLICATE KEY(id) DISTRIBUTED BY HASH(id) BUCKETS 4;\n",
    )
    .unwrap();
    fs::write(
        d2.join("01_override.sql"),
        "CREATE TABLE internal.tenant_${TENANT_SLUG}.shared (id BIGINT NOT NULL, note STRING NULL) DUPLICATE KEY(id) DISTRIBUTED BY HASH(id) BUCKETS 8;\n\
         CREATE TABLE azra_lake.tenant_${TENANT_SLUG}.audit_log (id STRING NOT NULL) PROPERTIES (\"compression_codec\" = \"zstd\");\n",
    )
    .unwrap();

    let mut vars = BTreeMap::new();
    vars.insert("TENANT_SLUG".to_string(), "beta".to_string());
    let opts = DdlCatalogSyncOptions {
        default_catalog: Some("internal".to_string()),
        ..DdlCatalogSyncOptions::default()
    };
    let snap = sync_catalog_from_ddl_dirs_with_options(&[d1.as_path(), d2.as_path()], &vars, &opts)
        .expect("multi-dir merge succeeds");
    let _ = fs::remove_dir_all(&base);

    assert_eq!(snap.tables.len(), 3);
    let shared_key = CanonicalTableRef {
        metalake: None,
        catalog: Some("internal".to_string()),
        schema: Some("tenant_beta".to_string()),
        table: "shared".to_string(),
    };
    assert_eq!(snap.tables[&shared_key].columns.len(), 2);
    let ice_key = CanonicalTableRef {
        metalake: None,
        catalog: Some("azra_lake".to_string()),
        schema: Some("tenant_beta".to_string()),
        table: "audit_log".to_string(),
    };
    assert_eq!(snap.tables[&ice_key].storage, StorageKind::Iceberg);
}

#[test]
fn sync_catalog_replays_alter_table_column_migrations_across_files() {
    use std::collections::BTreeMap;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    use karst_adapter_doris::{sync_catalog_from_ddl_dir_with_options, DdlCatalogSyncOptions};
    use karst_semantics::{CanonicalTableRef, DataType};

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let base = std::env::temp_dir().join(format!(
        "karst_ddl_alter_replay_{}_{}",
        std::process::id(),
        nonce
    ));
    fs::create_dir_all(&base).unwrap();

    fs::write(
        base.join("20260101_baseline.sql"),
        r#"
CREATE TABLE IF NOT EXISTS internal.tenant_${TENANT_SLUG}.patients (
    id VARCHAR(64) NOT NULL,
    obsolete_col VARCHAR(64)
)
UNIQUE KEY(id)
DISTRIBUTED BY HASH(id) BUCKETS 4;

CREATE TABLE IF NOT EXISTS azra_lake.tenant_${TENANT_SLUG}.patients (
    id STRING NOT NULL,
    obsolete_col STRING
);

CREATE TABLE IF NOT EXISTS internal.tenant_${TENANT_SLUG}.legacy_drop (
    id VARCHAR(64) NOT NULL
)
UNIQUE KEY(id)
DISTRIBUTED BY HASH(id) BUCKETS 4;
"#,
    )
    .unwrap();

    fs::write(
        base.join("20260201_evolve.sql"),
        r#"
ALTER TABLE internal.tenant_${TENANT_SLUG}.patients ADD COLUMN IF NOT EXISTS origin_source_record_id VARCHAR(64);
ALTER TABLE internal.tenant_${TENANT_SLUG}.patients ADD COLUMN IF NOT EXISTS state VARCHAR(32) NOT NULL DEFAULT "ACTIVE" AFTER id;
ALTER TABLE internal.tenant_${TENANT_SLUG}.patients ADD COLUMN IF NOT EXISTS overrides ARRAY<STRUCT<k:VARCHAR(64),v:VARCHAR(128)>>, ADD COLUMN IF NOT EXISTS flag BOOLEAN NOT NULL DEFAULT "false";
ALTER TABLE internal.tenant_${TENANT_SLUG}.patients MODIFY COLUMN state VARCHAR(64) NOT NULL;
ALTER TABLE internal.tenant_${TENANT_SLUG}.patients RENAME COLUMN flag TO staleness_flag;
ALTER TABLE internal.tenant_${TENANT_SLUG}.patients DROP COLUMN IF EXISTS obsolete_col;
ALTER TABLE internal.tenant_${TENANT_SLUG}.patients ADD COLUMN IF NOT EXISTS origin_source_record_id VARCHAR(64);
ALTER TABLE internal.tenant_${TENANT_SLUG}.patients ADD COLUMNS (extra_a INT NOT NULL, extra_b DECIMAL(12, 4));
ALTER TABLE internal.tenant_${TENANT_SLUG}.patients SET ("compression" = "zstd");
DROP TABLE IF EXISTS internal.tenant_${TENANT_SLUG}.legacy_drop;
"#,
    )
    .unwrap();

    let mut vars = BTreeMap::new();
    vars.insert("TENANT_SLUG".to_string(), "demo".to_string());
    let opts = DdlCatalogSyncOptions {
        default_catalog: Some("internal".to_string()),
        ..DdlCatalogSyncOptions::default()
    };
    let snap = sync_catalog_from_ddl_dir_with_options(&base, &vars, &opts)
        .expect("alter table migration replay succeeds");
    let _ = fs::remove_dir_all(&base);

    let dropped_key = CanonicalTableRef {
        metalake: None,
        catalog: Some("internal".to_string()),
        schema: Some("tenant_demo".to_string()),
        table: "legacy_drop".to_string(),
    };
    assert!(!snap.tables.contains_key(&dropped_key));

    let internal_key = CanonicalTableRef {
        metalake: None,
        catalog: Some("internal".to_string()),
        schema: Some("tenant_demo".to_string()),
        table: "patients".to_string(),
    };
    let internal = &snap.tables[&internal_key];
    let col_names: Vec<&str> = internal.columns.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(
        col_names,
        vec![
            "id",
            "state",
            "origin_source_record_id",
            "overrides",
            "staleness_flag",
            "extra_a",
            "extra_b",
        ]
    );
    assert_eq!(internal.columns[1].data_type, DataType::VarChar(64));
    assert!(!internal.columns[1].nullable);
    assert!(internal.columns[2].nullable);
    assert!(!internal.columns[4].nullable);
    assert_eq!(internal.columns[5].data_type, DataType::Int);
    assert!(!internal.columns[5].nullable);
    assert_eq!(
        internal.columns[6].data_type,
        DataType::Decimal {
            precision: 12,
            scale: 4
        }
    );
    assert!(internal.columns[6].nullable);

    let lake_key = CanonicalTableRef {
        metalake: None,
        catalog: Some("azra_lake".to_string()),
        schema: Some("tenant_demo".to_string()),
        table: "patients".to_string(),
    };
    let lake_cols: Vec<&str> = snap.tables[&lake_key]
        .columns
        .iter()
        .map(|c| c.name.as_str())
        .collect();
    assert_eq!(lake_cols, vec!["id", "obsolete_col"]);
}

#[test]
fn sync_catalog_preserves_array_of_struct_column_types_from_create_and_alter() {
    use karst_adapter_doris::{sync_catalog_from_ddl_str_with_options, DdlCatalogSyncOptions};
    use karst_semantics::{CanonicalTableRef, TimestampTz};
    use std::collections::BTreeMap;

    let sql = r#"
CREATE TABLE internal.tenant_demo.apid_records (
    record_id VARCHAR(64) NOT NULL,
    names ARRAY<STRUCT<name_id:VARCHAR(64),first_nickname_keys:ARRAY<VARCHAR(32)>,effective_at:DATETIMEV2(6)>> NOT NULL
)
UNIQUE KEY(record_id)
DISTRIBUTED BY HASH(record_id) BUCKETS 8;

CREATE TABLE internal.tenant_demo.patients (
    patient_id VARCHAR(64) NOT NULL
)
UNIQUE KEY(patient_id)
DISTRIBUTED BY HASH(patient_id) BUCKETS 8;

ALTER TABLE internal.tenant_demo.patients ADD COLUMN golden_overrides ARRAY<STRUCT<field_name:VARCHAR(64),nested:ARRAY<VARCHAR(32)>,effective_at:DATETIMEV2(6)>>;
"#;

    let snap = sync_catalog_from_ddl_str_with_options(
        sql,
        &BTreeMap::new(),
        &DdlCatalogSyncOptions::default(),
    )
    .expect("ddl parses");

    let expected_names = DataType::Array(Box::new(DataType::Struct(vec![
        ("name_id".to_string(), DataType::VarChar(64)),
        (
            "first_nickname_keys".to_string(),
            DataType::Array(Box::new(DataType::VarChar(32))),
        ),
        (
            "effective_at".to_string(),
            DataType::Timestamp {
                precision: 6,
                tz: TimestampTz::Ntz,
            },
        ),
    ])));

    let apid = &snap.tables[&CanonicalTableRef {
        metalake: None,
        catalog: Some("internal".to_string()),
        schema: Some("tenant_demo".to_string()),
        table: "apid_records".to_string(),
    }];
    assert_eq!(apid.columns[1].data_type, expected_names);

    let patients = &snap.tables[&CanonicalTableRef {
        metalake: None,
        catalog: Some("internal".to_string()),
        schema: Some("tenant_demo".to_string()),
        table: "patients".to_string(),
    }];
    assert_eq!(
        patients.columns[1].data_type,
        DataType::Array(Box::new(DataType::Struct(vec![
            ("field_name".to_string(), DataType::VarChar(64)),
            (
                "nested".to_string(),
                DataType::Array(Box::new(DataType::VarChar(32))),
            ),
            (
                "effective_at".to_string(),
                DataType::Timestamp {
                    precision: 6,
                    tz: TimestampTz::Ntz,
                },
            ),
        ])))
    );
}

const DORIS_TEST_CA_PEM: &str = "\
-----BEGIN CERTIFICATE-----
MIIBljCCATugAwIBAgIUENaVgTsIg+giM6/NlyEIO7SsQmcwCgYIKoZIzj0EAwIw
GDEWMBQGA1UEAwwNS2Fyc3QgVGVzdCBDQTAeFw0yNjEyMTMyMDIyMTlaFw00NjEy
MDgyMDIyMTlaMBgxFjAUBgNVBAMMDUthcnN0IFRlc3QgQ0EwWTATBgcqhkjOPQIB
BggqhkjOPQMBBwNCAAShU7IYEfKvTnHefNyPYW2IG0pi1TXnPYylnxWp82sKncjZ
zqRurtLfPcyQlMvmSyNjB62KdzEWi3Gp4eV88ngEo2MwYTAdBgNVHQ4EFgQUNauy
YFoWNz3KfoOkZSCD8p19gJwwHwYDVR0jBBgwFoAUNauyYFoWNz3KfoOkZSCD8p19
gJwwDwYDVR0TAQH/BAUwAwEB/zAOBgNVHQ8BAf8EBAMCAQYwCgYIKoZIzj0EAwID
SQAwRgIhAJSw1QdT4cdLMK33Q66fvnUV0b/JDAkbJU0EOY0rN2qSAiEAmBWtSGfe
YFrw0rPBwXYSukl6Jdb/KUU33nchlZi9M5I=
-----END CERTIFICATE-----
";

const DORIS_TEST_CERT_PEM: &str = "\
-----BEGIN CERTIFICATE-----
MIIBwDCCAWegAwIBAgIUSU0wAekTjL8shFAp2VM+gsLS9/wwCgYIKoZIzj0EAwIw
GDEWMBQGA1UEAwwNS2Fyc3QgVGVzdCBDQTAeFw0yNjEyMTMyMDIyMTlaFw00NjEy
MDgyMDIyMTlaMBQxEjAQBgNVBAMMCWxvY2FsaG9zdDBZMBMGByqGSM49AgEGCCqG
SM49AwEHA0IABErhbBxS/zpmkwv1tQ+vPBqFBeFXUc7q8d5J0NdURvyQRSeFWRqF
Lw+LImz+5Dodg+NXRHZjFQw0dz2Pgj1xUQujgZIwgY8wDAYDVR0TAQH/BAIwADAO
BgNVHQ8BAf8EBAMCB4AwEwYDVR0lBAwwCgYIKwYBBQUHAwEwGgYDVR0RBBMwEYIJ
bG9jYWxob3N0hwR/AAABMB0GA1UdDgQWBBRTXPmt3JjtvxDW9lj0QYAY8+2AEjAf
BgNVHSMEGDAWgBQ1q7JgWhY3Pcp+g6RlIIPynX2AnDAKBggqhkjOPQQDAgNHADBE
AiAhfvoyAWNI91Fky1V9zd332YVKf9/0FrbIPZvmtRrBlgIgK9xqVaDOu2WFZeGZ
jBjhLK6OqRnBPV9EyDGHP7P5Xws=
-----END CERTIFICATE-----
";

const DORIS_TEST_KEY_PEM: &str = "\
-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQg+DIKg1SaoUkmeLoG
QjCeC2pt0j0mK2iFnUTX24JImCOhRANCAARK4WwcUv86ZpML9bUPrzwahQXhV1HO
6vHeSdDXVEb8kEUnhVkahS8PiyJs/uQ6HYPjV0R2YxUMNHc9j4I9cVEL
-----END PRIVATE KEY-----
";

fn build_handshake_v10_with_caps(
    conn_id: u32,
    scramble: &[u8; 20],
    caps: u32,
    plugin: &str,
) -> Vec<u8> {
    let mut g = Vec::new();
    g.push(10);
    g.extend_from_slice(b"8.0.36-Doris-4.0\0");
    g.extend_from_slice(&conn_id.to_le_bytes());
    g.extend_from_slice(&scramble[..8]);
    g.push(0);
    g.extend_from_slice(&(caps as u16).to_le_bytes());
    g.push(33);
    g.extend_from_slice(&2u16.to_le_bytes());
    g.extend_from_slice(&((caps >> 16) as u16).to_le_bytes());
    g.push(21);
    g.extend_from_slice(&[0u8; 10]);
    g.extend_from_slice(&scramble[8..20]);
    g.push(0);
    g.extend_from_slice(plugin.as_bytes());
    g.push(0);
    g
}

#[test]
fn mysql_tls_caching_sha2_fast_and_full_auth_with_session_vars() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(1);
    let ca_path = std::env::temp_dir().join(format!("karst_doris_ca_{nanos}.pem"));
    fs::write(&ca_path, DORIS_TEST_CA_PEM).unwrap();
    let server_cfg = build_server_config_from_pem(DORIS_TEST_CERT_PEM, DORIS_TEST_KEY_PEM).unwrap();

    for full_auth in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let scfg = Arc::clone(&server_cfg);
        let session_queries = Arc::new(Mutex::new(Vec::<String>::new()));
        let sq_bg = Arc::clone(&session_queries);

        let srv = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let scramble: [u8; 20] = *b"0123456789abcdefghij";
            let caps: u32 = 1 | 512 | 0x0800 | 32768 | (1 << 19);
            let greeting =
                build_handshake_v10_with_caps(888, &scramble, caps, "caching_sha2_password");
            mysql_write_pkt(&mut stream, 0, &greeting);

            // Expect SSLRequest on seq 1
            let (seq1, ssl_pkt) = mysql_read_pkt(&mut stream);
            assert_eq!(seq1, 1);
            assert_eq!(ssl_pkt.len(), 32);
            let req_caps = u32::from_le_bytes([ssl_pkt[0], ssl_pkt[1], ssl_pkt[2], ssl_pkt[3]]);
            assert_ne!(req_caps & 0x0800, 0);

            let mut tls = accept_tls_stream(scfg, stream).unwrap();

            // Expect HandshakeResponse41 on seq 2
            let (seq2, auth_pkt) = mysql_read_pkt(&mut tls);
            assert_eq!(seq2, 2);
            let resp_caps =
                u32::from_le_bytes([auth_pkt[0], auth_pkt[1], auth_pkt[2], auth_pkt[3]]);
            assert_ne!(resp_caps & 0x0800, 0);
            let user_start = 32;
            assert_eq!(&auth_pkt[user_start..user_start + 5], b"root\0");
            assert_eq!(auth_pkt[user_start + 5], 32);
            let expected_sha2 = caching_sha2_password_scramble("doris_sha2_pw", &scramble);
            assert_eq!(&auth_pkt[user_start + 6..user_start + 38], &expected_sha2);

            if full_auth {
                // AuthMoreData 0x04 -> expect cleartext password over TLS
                mysql_write_pkt(&mut tls, 3, &[0x01, 0x04]);
                let (seq4, pw_pkt) = mysql_read_pkt(&mut tls);
                assert_eq!(seq4, 4);
                assert_eq!(pw_pkt, b"doris_sha2_pw\0");
                mysql_write_pkt(&mut tls, 5, &[0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00]);
            } else {
                // AuthMoreData 0x03 -> followed by OK
                mysql_write_pkt(&mut tls, 3, &[0x01, 0x03]);
                mysql_write_pkt(&mut tls, 4, &[0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00]);
            }

            for _ in 0..2 {
                let (_, cmd) = mysql_read_pkt(&mut tls);
                assert_eq!(cmd[0], 0x03);
                sq_bg
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&cmd[1..]).to_string());
                mysql_write_pkt(&mut tls, 1, &[0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00]);
            }
        });

        let exec = DorisMysqlExecutor::connect(DorisMysqlConfig {
            host: addr.ip().to_string(),
            port: addr.port(),
            user: "root".to_string(),
            password: "doris_sha2_pw".to_string(),
            timeout_secs: 5,
            tls: TlsConfig {
                mode: TlsMode::VerifyFull,
                ca_cert_path: Some(ca_path.to_string_lossy().to_string()),
                ..TlsConfig::default()
            },
            auth_method: DorisAuthMethod::Auto,
            session_vars: vec![
                ("query_timeout".to_string(), "300".to_string()),
                ("workload_group".to_string(), "etl".to_string()),
            ],
            ..DorisMysqlConfig::default()
        })
        .expect("TLS caching_sha2_password connect");
        assert_eq!(exec.connection_id(), Some(888));
        srv.join().unwrap();

        let recorded = session_queries.lock().unwrap();
        assert_eq!(
            recorded.as_slice(),
            &["SET query_timeout = 300", "SET workload_group = 'etl'"]
        );
    }

    let _ = fs::remove_file(ca_path);
}

#[test]
fn mysql_jwt_clear_password_requires_tls_and_works_on_auth_switch() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(2);
    let ca_path = std::env::temp_dir().join(format!("karst_doris_jwt_ca_{nanos}.pem"));
    fs::write(&ca_path, DORIS_TEST_CA_PEM).unwrap();
    let server_cfg = build_server_config_from_pem(DORIS_TEST_CERT_PEM, DORIS_TEST_KEY_PEM).unwrap();

    // 1. Plaintext JWT auth must be rejected client-side before sending token
    let plain_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let plain_addr = plain_listener.local_addr().unwrap();
    let plain_srv = thread::spawn(move || {
        let (mut stream, _) = plain_listener.accept().unwrap();
        let scramble = *b"abcdefghijklmnopqrst";
        let caps: u32 = 1 | 512 | 32768 | (1 << 19);
        let greeting = build_handshake_v10_with_caps(901, &scramble, caps, "mysql_clear_password");
        mysql_write_pkt(&mut stream, 0, &greeting);
    });
    let err = DorisMysqlExecutor::connect(DorisMysqlConfig {
        host: plain_addr.ip().to_string(),
        port: plain_addr.port(),
        user: "jwt_user".to_string(),
        password: "eyJhbGciOiJSUzI1NiJ9.payload.sig".to_string(),
        auth_method: DorisAuthMethod::ClearPasswordJwt,
        ..DorisMysqlConfig::default()
    })
    .unwrap_err();
    assert!(err.contains("requires TLS"), "{err}");
    plain_srv.join().unwrap();

    // 2. TLS + AuthSwitchRequest -> mysql_clear_password succeeds
    let tls_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let tls_addr = tls_listener.local_addr().unwrap();
    let srv = thread::spawn(move || {
        let (mut stream, _) = tls_listener.accept().unwrap();
        let scramble = *b"abcdefghijklmnopqrst";
        let caps: u32 = 1 | 512 | 0x0800 | 32768 | (1 << 19);
        let greeting = build_handshake_v10_with_caps(902, &scramble, caps, "mysql_native_password");
        mysql_write_pkt(&mut stream, 0, &greeting);
        let (_, _) = mysql_read_pkt(&mut stream); // SSLRequest
        let mut tls = accept_tls_stream(server_cfg, stream).unwrap();
        let (_, _) = mysql_read_pkt(&mut tls); // HandshakeResponse41

        let mut switch_pkt = vec![0xFE];
        switch_pkt.extend_from_slice(b"mysql_clear_password\0");
        switch_pkt.extend_from_slice(&scramble);
        mysql_write_pkt(&mut tls, 3, &switch_pkt);

        let (seq4, jwt_pkt) = mysql_read_pkt(&mut tls);
        assert_eq!(seq4, 4);
        assert_eq!(jwt_pkt, b"eyJhbGciOiJSUzI1NiJ9.payload.sig\0");
        mysql_write_pkt(&mut tls, 5, &[0x00, 0x00, 0x00, 0x02, 0x00, 0x00, 0x00]);
    });

    let exec = DorisMysqlExecutor::connect(DorisMysqlConfig {
        host: tls_addr.ip().to_string(),
        port: tls_addr.port(),
        user: "jwt_user".to_string(),
        password: "eyJhbGciOiJSUzI1NiJ9.payload.sig".to_string(),
        tls: TlsConfig {
            mode: TlsMode::VerifyFull,
            ca_cert_path: Some(ca_path.to_string_lossy().to_string()),
            ..TlsConfig::default()
        },
        ..DorisMysqlConfig::default()
    })
    .expect("TLS JWT auth switch connect");
    assert_eq!(exec.connection_id(), Some(902));
    srv.join().unwrap();

    let _ = fs::remove_file(ca_path);
}

#[test]
fn stream_load_https_100_continue_redirect_and_bearer_auth() {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(3);
    let ca_path = std::env::temp_dir().join(format!("karst_sl_ca_{nanos}.pem"));
    fs::write(&ca_path, DORIS_TEST_CA_PEM).unwrap();
    let server_cfg = build_server_config_from_pem(DORIS_TEST_CERT_PEM, DORIS_TEST_KEY_PEM).unwrap();

    let be_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let be_addr = be_listener.local_addr().unwrap();
    let fe_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let fe_addr = fe_listener.local_addr().unwrap();

    let be_scfg = Arc::clone(&server_cfg);
    let be_thread = thread::spawn(move || {
        let (stream, _) = be_listener.accept().unwrap();
        let mut tls = accept_tls_stream(be_scfg, stream).unwrap();
        let mut raw = Vec::new();
        let mut buf = [0u8; 4096];
        let head_end;
        loop {
            let n = tls.read(&mut buf).unwrap();
            raw.extend_from_slice(&buf[..n]);
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                head_end = pos;
                break;
            }
        }
        let head = String::from_utf8_lossy(&raw[..head_end]).to_string();
        assert!(head.contains("Authorization: Bearer jwt-sl-token"));
        assert!(head.contains("Expect: 100-continue"));
        assert_eq!(raw.len(), head_end + 4); // Payload not sent before 100 Continue!

        tls.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").unwrap();
        tls.flush().unwrap();

        let cl: usize = head
            .lines()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                k.eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse().ok())
                    .flatten()
            })
            .unwrap();
        let mut body = Vec::new();
        while body.len() < cl {
            let n = tls.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            body.extend_from_slice(&buf[..n]);
        }
        assert_eq!(String::from_utf8_lossy(&body[..cl]), "[{\"id\":1}]");

        let json_resp = r#"{"TxnId": 555, "Label": "karst_https_1", "Status": "Success", "Message": "OK", "NumberLoadedRows": 1, "NumberFilteredRows": 0}"#;
        let http_resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{json_resp}",
            json_resp.len()
        );
        tls.write_all(http_resp.as_bytes()).unwrap();
        tls.flush().unwrap();
    });

    let fe_thread = thread::spawn(move || {
        let (stream, _) = fe_listener.accept().unwrap();
        let mut tls = accept_tls_stream(server_cfg, stream).unwrap();
        let mut raw = Vec::new();
        let mut buf = [0u8; 4096];
        let head_end;
        loop {
            let n = tls.read(&mut buf).unwrap();
            raw.extend_from_slice(&buf[..n]);
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                head_end = pos;
                break;
            }
        }
        // FE must receive redirect cleanly without client streaming body before 307
        assert_eq!(raw.len(), head_end + 4);
        let redirect = format!(
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: https://{be_addr}/api/silver/events/_stream_load\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        tls.write_all(redirect.as_bytes()).unwrap();
        tls.flush().unwrap();
    });

    let cfg = StreamLoadConfig {
        fe_host: fe_addr.ip().to_string(),
        fe_port: fe_addr.port(),
        bearer_token: Some("jwt-sl-token".to_string()),
        database: "silver".to_string(),
        table: "events".to_string(),
        label: "karst_https_1".to_string(),
        format: StreamLoadFormat::Json,
        timeout_secs: 5,
        tls: TlsConfig {
            mode: TlsMode::VerifyFull,
            ca_cert_path: Some(ca_path.to_string_lossy().to_string()),
            ..TlsConfig::default()
        },
        ..StreamLoadConfig::default()
    };

    let resp = stream_load(&cfg, b"[{\"id\":1}]").expect("HTTPS Stream Load succeeds");
    fe_thread.join().unwrap();
    be_thread.join().unwrap();
    assert_eq!(resp.txn_id, Some(555));
    assert_eq!(resp.number_loaded_rows, 1);

    let _ = fs::remove_file(ca_path);
}

#[test]
fn phase7_sync_migrations_root_tracks_unrendered_template_vars_and_column_provenance() {
    use karst_adapter_doris::{sync_migrations_root, DdlCatalogSyncOptions};
    use karst_semantics::{CanonicalTableRef, DataType};
    use std::collections::{BTreeMap, BTreeSet};

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(1);
    let root = std::env::temp_dir().join(format!("karst_p7_mig_root_{nanos}"));
    let chain_a = root.join("hl7-ingest-worker/migrations");
    let chain_b = root.join("ehr-connections-service/migrations");
    fs::create_dir_all(&chain_a).unwrap();
    fs::create_dir_all(&chain_b).unwrap();

    fs::write(chain_a.join("00000000000000_tenant.sql"), "").unwrap();
    fs::write(
        chain_a.join("20261027000000_baseline.sql"),
        r#"
CREATE TABLE IF NOT EXISTS internal.tenant_${TENANT_SLUG}.patients (
    patient_id VARCHAR(64) NOT NULL,
    legacy_col VARCHAR(32) NULL
)
UNIQUE KEY(patient_id)
DISTRIBUTED BY HASH(patient_id) BUCKETS ${TENANT_BUCKETS};
"#,
    )
    .unwrap();
    fs::write(
        chain_a.join("20261210020000_add_secondary.sql"),
        r#"
ALTER TABLE internal.tenant_${TENANT_SLUG}.patients ADD COLUMN secondary_id VARCHAR(64);
ALTER TABLE internal.tenant_${TENANT_SLUG}.patients RENAME COLUMN legacy_col TO external_mrn;
"#,
    )
    .unwrap();

    fs::write(
        chain_b.join("20261209000000_baseline.sql"),
        r#"
CREATE TABLE IF NOT EXISTS internal.tenant_${TENANT_SLUG}.ehr_configs (
    config_id VARCHAR(64) NOT NULL
)
UNIQUE KEY(config_id)
DISTRIBUTED BY HASH(config_id) BUCKETS ${TENANT_BUCKETS};
"#,
    )
    .unwrap();
    fs::write(
        chain_b.join("20261211010000_recreate_ehr_configs.sql"),
        r#"
DROP TABLE IF EXISTS internal.tenant_${TENANT_SLUG}.ehr_configs;
CREATE TABLE IF NOT EXISTS internal.tenant_${TENANT_SLUG}.ehr_configs (
    config_id VARCHAR(64) NOT NULL,
    timezone VARCHAR(64) NULL
)
UNIQUE KEY(config_id)
DISTRIBUTED BY HASH(config_id) BUCKETS ${TENANT_BUCKETS};
"#,
    )
    .unwrap();

    let opts = DdlCatalogSyncOptions {
        default_metalake: None,
        default_catalog: Some("internal".to_string()),
        default_schema: None,
        iceberg_catalogs: BTreeSet::from(["azra_lake".to_string()]),
    };

    let (snap, prov) =
        sync_migrations_root(&root, &BTreeMap::new(), &opts).expect("migrations root replays");

    let patients_ref = CanonicalTableRef {
        metalake: None,
        catalog: Some("internal".to_string()),
        schema: Some("tenant_${TENANT_SLUG}".to_string()),
        table: "patients".to_string(),
    };
    let patients_meta = snap.tables.get(&patients_ref).expect("patients table");
    assert_eq!(patients_meta.columns.len(), 3);
    assert_eq!(patients_meta.columns[1].name, "external_mrn");
    assert_eq!(patients_meta.columns[2].name, "secondary_id");
    assert_eq!(patients_meta.columns[2].data_type, DataType::VarChar(64));

    let p_prov = prov.lookup(&patients_ref).expect("patients provenance");
    assert_eq!(p_prov.chain, "hl7-ingest-worker");
    assert_eq!(p_prov.table_version, "20261027000000");
    assert_eq!(
        p_prov.column_versions.get("patient_id").map(String::as_str),
        Some("20261027000000")
    );
    assert_eq!(
        p_prov
            .column_versions
            .get("secondary_id")
            .map(String::as_str),
        Some("20261210020000")
    );
    assert_eq!(
        p_prov
            .column_versions
            .get("external_mrn")
            .map(String::as_str),
        Some("20261210020000")
    );
    assert!(!p_prov.column_versions.contains_key("legacy_col"));

    let configs_ref = CanonicalTableRef {
        metalake: None,
        catalog: Some("internal".to_string()),
        schema: Some("tenant_${TENANT_SLUG}".to_string()),
        table: "ehr_configs".to_string(),
    };
    let c_prov = prov.lookup(&configs_ref).expect("ehr_configs provenance");
    assert_eq!(c_prov.chain, "ehr-connections-service");
    assert_eq!(c_prov.table_version, "20261211010000");

    let _ = fs::remove_dir_all(root);
}

#[test]
fn doris_4_2_uuid_and_timestamp_ns_ddl_and_drift_roundtrip() {
    use karst_adapter_doris::{
        detect_doris_drift_from_ddl, sync_catalog_from_ddl_str_with_options, DdlCatalogSyncOptions,
        DriftStatus,
    };
    use karst_semantics::{CanonicalTableRef, ColumnMeta, TimestampTz};
    use karst_syntax::ast::{
        DorisBuckets, DorisDistribution, DorisKeyModel, DorisKeyType, DorisStorageSpec, Ident,
    };
    use std::collections::BTreeMap;

    let show_create = r#"
CREATE TABLE `internal`.`analytics`.`events` (
  `event_id` UUID NOT NULL DEFAULT UUID_V7(),
  `recorded_ns` TIMESTAMP_NS NOT NULL
)
DUPLICATE KEY(`event_id`, `recorded_ns`)
DISTRIBUTED BY HASH(`event_id`) BUCKETS 8
PROPERTIES ("inverted_index_storage_format" = "V3");
"#;

    let snap = sync_catalog_from_ddl_str_with_options(
        show_create,
        &BTreeMap::new(),
        &DdlCatalogSyncOptions::default(),
    )
    .expect("Doris 4.2 DDL parses");
    let tbl = snap
        .tables
        .get(&CanonicalTableRef {
            metalake: None,
            catalog: Some("internal".to_string()),
            schema: Some("analytics".to_string()),
            table: "events".to_string(),
        })
        .expect("events table parsed");
    assert_eq!(tbl.columns[0].data_type, DataType::Uuid);
    assert_eq!(
        tbl.columns[1].data_type,
        DataType::Timestamp {
            precision: 9,
            tz: TimestampTz::Ntz,
        }
    );

    let desired_storage = DorisStorageSpec {
        key_model: Some(DorisKeyModel {
            key_type: DorisKeyType::Duplicate,
            columns: vec![
                Ident::new("event_id", false, Default::default()),
                Ident::new("recorded_ns", false, Default::default()),
            ],
        }),
        distributed_by: Some(DorisDistribution::Hash {
            columns: vec![Ident::new("event_id", false, Default::default())],
            buckets: DorisBuckets::Count(8),
        }),
        properties: vec![(
            "inverted_index_storage_format".to_string(),
            "V3".to_string(),
        )],
        ..DorisStorageSpec::default()
    };
    let desired_cols = vec![
        ColumnMeta {
            name: "event_id".to_string(),
            data_type: DataType::Uuid,
            nullable: false,
            comment: None,
            field_id: None,
        },
        ColumnMeta {
            name: "recorded_ns".to_string(),
            data_type: DataType::Timestamp {
                precision: 9,
                tz: TimestampTz::Ntz,
            },
            nullable: false,
            comment: None,
            field_id: None,
        },
    ];
    let drift = detect_doris_drift_from_ddl(
        "internal.analytics.events",
        &desired_storage,
        &desired_cols,
        show_create,
    )
    .expect("drift check succeeds");
    assert_eq!(drift.status, DriftStatus::NoDrift, "{drift:?}");
}

#[test]
fn replay_comment_only_modify_comment_and_modify_column_preserves_types_and_provenance() {
    use karst_adapter_doris::{sync_migrations_root, DdlCatalogSyncOptions};
    use karst_semantics::{CanonicalTableRef, DataType};
    use std::collections::{BTreeMap, BTreeSet};

    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(1);
    let root = std::env::temp_dir().join(format!("karst_comment_only_mod_{nanos}"));
    let chain = root.join("svc/migrations");
    fs::create_dir_all(&chain).unwrap();

    fs::write(
        chain.join("20261201000000_baseline.sql"),
        r#"
CREATE TABLE internal.tenant_${TENANT_SLUG}.patients (
    id VARCHAR(64) NOT NULL,
    nct_id VARCHAR(32) NULL COMMENT 'old note'
)
UNIQUE KEY(id)
DISTRIBUTED BY HASH(id) BUCKETS 8;
"#,
    )
    .unwrap();
    fs::write(
        chain.join("20261202000000_add_comments.sql"),
        r#"
ALTER TABLE internal.tenant_${TENANT_SLUG}.patients MODIFY COMMENT 'Table description';
ALTER TABLE internal.tenant_${TENANT_SLUG}.patients MODIFY COLUMN id COMMENT 'Primary key ID';
ALTER TABLE internal.tenant_${TENANT_SLUG}.patients MODIFY COLUMN nct_id COMMENT "e.g. \"NCT06123456\"";
"#,
    )
    .unwrap();

    let opts = DdlCatalogSyncOptions {
        default_metalake: None,
        default_catalog: Some("internal".to_string()),
        default_schema: None,
        iceberg_catalogs: BTreeSet::new(),
    };

    let (snap, prov) =
        sync_migrations_root(&root, &BTreeMap::new(), &opts).expect("comment replay succeeds");

    let patients_ref = CanonicalTableRef {
        metalake: None,
        catalog: Some("internal".to_string()),
        schema: Some("tenant_${TENANT_SLUG}".to_string()),
        table: "patients".to_string(),
    };
    let meta = snap.tables.get(&patients_ref).expect("patients table");
    assert_eq!(meta.comment(), Some("Table description"));
    assert_eq!(meta.columns[0].name, "id");
    assert_eq!(meta.columns[0].data_type, DataType::VarChar(64));
    assert!(!meta.columns[0].nullable);
    assert_eq!(meta.columns[0].comment.as_deref(), Some("Primary key ID"));
    assert_eq!(meta.columns[1].name, "nct_id");
    assert_eq!(meta.columns[1].data_type, DataType::VarChar(32));
    assert!(meta.columns[1].nullable);
    assert_eq!(
        meta.columns[1].comment.as_deref(),
        Some(r#"e.g. "NCT06123456""#)
    );

    let p_prov = prov.lookup(&patients_ref).expect("patients provenance");
    assert_eq!(
        p_prov.column_versions.get("id").map(String::as_str),
        Some("20261201000000")
    );
    assert_eq!(
        p_prov.column_versions.get("nct_id").map(String::as_str),
        Some("20261201000000")
    );

    // Clearing comments with empty string resets them to None without bumping provenance.
    fs::write(
        chain.join("20261203000000_clear_comments.sql"),
        r#"
ALTER TABLE internal.tenant_${TENANT_SLUG}.patients MODIFY COMMENT '';
ALTER TABLE internal.tenant_${TENANT_SLUG}.patients MODIFY COLUMN id COMMENT '';
"#,
    )
    .unwrap();

    let (snap2, prov2) =
        sync_migrations_root(&root, &BTreeMap::new(), &opts).expect("clear replay succeeds");
    let meta2 = snap2.tables.get(&patients_ref).expect("patients table");
    assert_eq!(meta2.comment(), None);
    assert_eq!(meta2.columns[0].data_type, DataType::VarChar(64));
    assert!(!meta2.columns[0].nullable);
    assert_eq!(meta2.columns[0].comment, None);

    let p_prov2 = prov2.lookup(&patients_ref).expect("patients provenance");
    assert_eq!(
        p_prov2.column_versions.get("id").map(String::as_str),
        Some("20261201000000")
    );

    let _ = fs::remove_dir_all(root);
}
