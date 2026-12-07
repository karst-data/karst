use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;

use karst_adapter_doris::{
    detect_doris_drift_from_ddl, mysql_native_password_scramble, poll_alter_table_column,
    stream_load, AlterJobState, AlterPollConfig, DorisMysqlConfig, DorisMysqlExecutor,
    DorisViewEnv, DriftStatus, IcebergBranchWapEnv, MockSqlExecutor, QueryResult, SqlExecutor,
    StreamLoadConfig, StreamLoadFormat, VirtualEnvBinding, VirtualEnvStrategy,
};
use karst_semantics::{ColumnMeta, DataType};
use karst_syntax::ast::{
    DorisBuckets, DorisDistribution, DorisIndex, DorisKeyModel, DorisKeyType, DorisStorageSpec,
    Ident,
};
use karst_syntax::{parse_file, Span};

fn mysql_write_pkt(stream: &mut TcpStream, seq: u8, payload: &[u8]) {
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

fn mysql_read_pkt(stream: &mut TcpStream) -> (u8, Vec<u8>) {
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
            "HTTP/1.1 307 Temporary Redirect\r\nLocation: http://{be_addr}/api/bronze/seed_codes/_stream_load\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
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
    };
    let prod_stmts = wap_env.promote(&mut mock, &[prod_binding]).unwrap();
    assert_eq!(prod_stmts.len(), 2);
    assert!(prod_stmts[0].contains("CREATE OR REPLACE TAG wap_prod_latest"));
    for sql in &prod_stmts {
        let p = parse_file(sql);
        assert!(
            p.diagnostics.is_empty(),
            "prod WAP SQL `{sql}` failed parse"
        );
    }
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
