use karst_syntax::ast::{
    BinaryOperator, DorisBuckets, DorisDistribution, DorisKeyType, Expr, FileItem, Hint,
    HotTierSpec, HybridWriteMode, ModelKind, SetExpr, Statement, StorageSpec, TableFactor,
    TimeTravel,
};
use karst_syntax::{format_sql, interpolate_template_vars, normalize_sql, parse_file, parse_query};

#[test]
fn parses_and_preserves_doris_hints() {
    let sql = r#"
SELECT /*+ SET_VAR(parallel_pipeline_task_num = 8, query_timeout = 300), BROADCAST, LEADING(a, b) */
  a.id,
  b.total
FROM orders a
INNER JOIN /*+ BROADCAST */ customers b ON a.customer_id = b.id;
"#;

    let res = parse_query(sql);
    assert!(
        res.diagnostics.is_empty(),
        "unexpected diagnostics: {:?}",
        res.diagnostics
    );
    let q = res.value.expect("expected query");
    let SetExpr::Select(sel) = &q.body else {
        panic!("expected SELECT");
    };
    assert_eq!(sel.hints.len(), 3);
    assert!(matches!(&sel.hints[0], Hint::SetVar(kvs) if kvs.len() == 2));
    assert_eq!(sel.hints[1], Hint::Broadcast);
    assert!(matches!(&sel.hints[2], Hint::Leading(ids) if ids.len() == 2));
    assert_eq!(sel.from[0].joins[0].hints, vec![Hint::Broadcast]);

    let formatted = format_sql(sql);
    assert!(formatted.diagnostics.is_empty());
    assert!(formatted.value.contains("/*+ SET_VAR("));
    assert!(formatted.value.contains("BROADCAST"));
    assert!(formatted.value.contains("LEADING(a, b)"));
}

#[test]
fn trivia_preserved_by_format_and_stripped_by_normalize() {
    let sql_a = r#"
-- Lead comment for silver orders
SELECT /* inline */ order_id, Net_Amount
FROM lakehouse.bronze.orders
WHERE status = 'paid';
"#;
    let sql_b = r#"
SELECT   ORDER_ID , net_amount
FROM LAKEHOUSE.BRONZE.ORDERS
WHERE STATUS='paid' ;
"#;

    let fmt_a = format_sql(sql_a);
    assert!(fmt_a.diagnostics.is_empty());
    assert!(fmt_a.value.contains("-- Lead comment for silver orders"));

    let norm_a = normalize_sql(sql_a);
    let norm_b = normalize_sql(sql_b);
    assert!(norm_a.diagnostics.is_empty());
    assert!(norm_b.diagnostics.is_empty());
    assert_eq!(norm_a.value, norm_b.value);
}

#[test]
fn parses_all_four_model_storage_variants() {
    let sql = r#"
MODEL (
  name internal.gold.customer_ltv,
  kind INCREMENTAL_BY_UNIQUE_KEY (unique_key (customer_id)),
  storage DORIS (
    key UNIQUE (customer_id),
    distributed_by HASH(customer_id) BUCKETS AUTO,
    properties ('enable_unique_key_merge_on_write' = 'true')
  )
);
SELECT customer_id, SUM(amount) AS ltv FROM lakehouse.silver.orders GROUP BY customer_id;

MODEL (
  name lakehouse.silver.orders,
  kind INCREMENTAL_BY_TIME_RANGE (time_column order_ts, batch_size 1 DAY, lookback 2),
  storage ICEBERG (
    partition_by (days(order_ts), bucket(16, customer_id)),
    properties ('write-format' = 'parquet', 'format-version' = '2')
  ),
  grain (order_id),
  audits (not_null(order_id))
);
SELECT order_id, customer_id, order_ts FROM lakehouse.bronze.orders_raw WHERE order_ts >= @start_ts AND order_ts < @end_ts;

MODEL (
  name analytics.events,
  kind INCREMENTAL_BY_TIME_RANGE (time_column event_ts, batch_size 1 HOUR),
  storage HYBRID_TIERED (
    watermark_column event_ts,
    write_mode HOT_FIRST,
    offload_after 1 DAY,
    retain_hot 30 DAYS,
    hot EXTERNAL (table = internal.raw.events_stream),
    cold ICEBERG (
      catalog lakehouse,
      partition_by (days(event_ts)),
      properties ('format-version' = '2')
    )
  )
);
SELECT event_ts, user_id FROM lakehouse.bronze.events;

MODEL (
  name internal.gold.orders_daily_mv,
  kind MATERIALIZED_VIEW (refresh MANUAL, partition_by (order_date)),
  storage DORIS (
    distributed_by HASH(customer_id) BUCKETS 16,
    indexes (INDEX idx_status (status) USING INVERTED)
  )
);
SELECT DATE_TRUNC(order_ts, 'day') AS order_date, customer_id, status FROM lakehouse.silver.orders;
"#;

    let parsed = parse_file(sql);
    assert!(
        parsed.diagnostics.is_empty(),
        "unexpected diagnostics: {:?}",
        parsed.diagnostics
    );
    assert_eq!(parsed.value.len(), 4);

    // 1. Doris MoW
    let FileItem::Model(m1) = &parsed.value[0] else {
        panic!("expected Model");
    };
    assert!(matches!(
        m1.header.kind,
        ModelKind::IncrementalByUniqueKey { .. }
    ));
    let Some(StorageSpec::Doris(d1)) = &m1.header.storage else {
        panic!("expected Doris storage");
    };
    assert_eq!(
        d1.key_model.as_ref().map(|k| &k.key_type),
        Some(&DorisKeyType::Unique)
    );
    let Some(DorisDistribution::Hash { columns, buckets }) = &d1.distributed_by else {
        panic!("expected HASH distribution");
    };
    assert_eq!(columns.len(), 1);
    assert_eq!(columns[0].value, "customer_id");
    assert_eq!(*buckets, DorisBuckets::Auto);

    // 2. Gravitino Iceberg
    let FileItem::Model(m2) = &parsed.value[1] else {
        panic!("expected Model");
    };
    assert!(matches!(
        m2.header.kind,
        ModelKind::IncrementalByTimeRange {
            lookback: Some(2),
            ..
        }
    ));
    assert!(matches!(m2.header.storage, Some(StorageSpec::Iceberg(_))));

    // 3. Hybrid tiered with hot EXTERNAL
    let FileItem::Model(m3) = &parsed.value[2] else {
        panic!("expected Model");
    };
    let Some(StorageSpec::HybridTiered(hyb)) = &m3.header.storage else {
        panic!("expected HybridTiered");
    };
    assert_eq!(hyb.write_mode, HybridWriteMode::HotFirst);
    assert_eq!(hyb.offload_after.as_deref(), Some("1 DAY"));
    assert_eq!(hyb.retain_hot.as_deref(), Some("30 DAYS"));
    assert!(matches!(hyb.hot, HotTierSpec::External { .. }));

    // 4. Materialized view
    let FileItem::Model(m4) = &parsed.value[3] else {
        panic!("expected Model");
    };
    assert!(matches!(m4.header.kind, ModelKind::MaterializedView { .. }));
}

#[test]
fn parses_macro_def_and_macro_calls() {
    let sql = r#"
MACRO safe_div(num, den) AS
  CASE WHEN @den = 0 OR @den IS NULL THEN NULL ELSE @num / @den END;

SELECT @safe_div(revenue, qty) AS unit_price
FROM orders
WHERE dt >= @start_ds AND dt < @end_ds;
"#;
    let parsed = parse_file(sql);
    assert!(
        parsed.diagnostics.is_empty(),
        "unexpected diagnostics: {:?}",
        parsed.diagnostics
    );
    assert_eq!(parsed.value.len(), 2);
    assert!(matches!(parsed.value[0], FileItem::Macro(_)));
    let FileItem::Statement(Statement::Query(q)) = &parsed.value[1] else {
        panic!("expected query");
    };
    let SetExpr::Select(s) = &q.body else {
        panic!("expected select");
    };
    assert!(matches!(
        &s.projection[0],
        karst_syntax::ast::SelectItem::Expr {
            expr: Expr::MacroCall { .. },
            ..
        }
    ));
}

#[test]
fn parses_doris_4x_expressions_and_iceberg_time_travel() {
    let sql = r#"
WITH ranked AS (
  SELECT
    user_id,
    payload['device']['os'] AS os,
    array_map(x -> x * 2, scores) AS doubled,
    ROW_NUMBER() OVER (PARTITION BY user_id ORDER BY ts DESC) AS rn
  FROM lakehouse.bronze.events@branch_dev FOR VERSION AS OF 987654
  LATERAL VIEW EXPLODE(tags) t AS tag
  WHERE body MATCH_PHRASE 'payment failed'
    AND parent_id <=> NULL
)
SELECT user_id, os, doubled
FROM ranked
WHERE rn = 1
UNION ALL
SELECT user_id, 'unknown' AS os, [] AS doubled
FROM archive_events;
"#;
    let parsed = parse_file(sql);
    assert!(
        parsed.diagnostics.is_empty(),
        "unexpected diagnostics: {:?}",
        parsed.diagnostics
    );
    let FileItem::Statement(Statement::Query(q)) = &parsed.value[0] else {
        panic!("expected query");
    };
    assert_eq!(q.with.len(), 1);
    let SetExpr::Select(cte_sel) = &q.with[0].query.body else {
        panic!("expected CTE select");
    };
    let TableFactor::Table {
        branch,
        time_travel,
        ..
    } = &cte_sel.from[0].relation
    else {
        panic!("expected table factor");
    };
    assert_eq!(
        branch.as_ref().map(|b| b.value.as_str()),
        Some("branch_dev")
    );
    assert!(matches!(
        time_travel.as_deref(),
        Some(TimeTravel::Version(_))
    ));
    assert_eq!(cte_sel.from[0].lateral_views.len(), 1);
    assert!(matches!(
        &cte_sel.where_clause,
        Some(Expr::BinaryOp {
            op: BinaryOperator::And,
            ..
        })
    ));
}

#[test]
fn parses_doris_and_iceberg_create_table_ddl() {
    let sql = r#"
CREATE TABLE IF NOT EXISTS internal.gold.events (
  event_ts DATETIME(6) NOT NULL,
  user_id BIGINT NOT NULL,
  msg VARCHAR(512) NULL COMMENT 'message',
  INDEX idx_msg (msg) USING INVERTED PROPERTIES ('parser' = 'unicode')
)
DUPLICATE KEY (event_ts, user_id)
PARTITION BY RANGE(event_ts) ()
DISTRIBUTED BY HASH(user_id) BUCKETS AUTO
PROPERTIES ('replication_num' = '3');

CREATE TABLE lakehouse.silver.orders (
  order_id BIGINT NOT NULL,
  order_ts DATETIME(6) NOT NULL
)
PARTITION BY (days(order_ts), bucket(16, order_id))
PROPERTIES ('format-version' = '2');
"#;

    let parsed = parse_file(sql);
    assert!(
        parsed.diagnostics.is_empty(),
        "unexpected diagnostics: {:?}",
        parsed.diagnostics
    );
    assert_eq!(parsed.value.len(), 2);

    let FileItem::Statement(Statement::CreateTable(doris_ct)) = &parsed.value[0] else {
        panic!("expected CREATE TABLE");
    };
    assert!(doris_ct.if_not_exists);
    assert_eq!(doris_ct.columns.len(), 3);
    let Some(StorageSpec::Doris(d)) = &doris_ct.storage else {
        panic!("expected Doris storage");
    };
    assert_eq!(d.indexes.len(), 1);
    assert_eq!(d.indexes[0].using.as_deref(), Some("INVERTED"));

    let FileItem::Statement(Statement::CreateTable(ice_ct)) = &parsed.value[1] else {
        panic!("expected CREATE TABLE");
    };
    assert!(matches!(ice_ct.storage, Some(StorageSpec::Iceberg(_))));
}

#[test]
fn error_recovery_emits_diagnostic_and_continues() {
    let sql = r#"
SELECT FROM broken;
SELECT 1 AS ok;
"#;
    let parsed = parse_file(sql);
    assert!(!parsed.diagnostics.is_empty());
    let rendered = parsed.diagnostics[0].render("broken.sql", sql);
    assert!(rendered.contains("broken.sql:2:"));
    assert_eq!(parsed.value.len(), 2);
    assert!(matches!(parsed.value[0], FileItem::Error(_)));
    assert!(matches!(
        parsed.value[1],
        FileItem::Statement(Statement::Query(_))
    ));
}

fn collect_sql_under(dir: &std::path::Path, out: &mut Vec<std::path::PathBuf>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .expect("read example dir")
        .flatten()
        .map(|e| e.path())
        .collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect_sql_under(&path, out);
        } else if path.extension().is_some_and(|e| e == "sql") {
            out.push(path);
        }
    }
}

#[test]
fn formatter_is_idempotent_across_example_models_and_complex_sql() {
    let lakehouse =
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../examples/lakehouse");
    let mut files = Vec::new();
    for sub in ["models", "macros", "audits"] {
        let p = lakehouse.join(sub);
        if p.exists() {
            collect_sql_under(&p, &mut files);
        }
    }
    assert!(
        !files.is_empty(),
        "expected SQL files in examples/lakehouse"
    );

    for path in &files {
        let src = std::fs::read_to_string(path).expect("read example sql");
        let once = format_sql(&src);
        assert!(
            once.diagnostics
                .iter()
                .all(|d| d.severity != karst_syntax::Severity::Error),
            "parse error formatting {}: {:?}",
            path.display(),
            once.diagnostics
        );
        let twice = format_sql(&once.value);
        assert!(
            twice
                .diagnostics
                .iter()
                .all(|d| d.severity != karst_syntax::Severity::Error),
            "parse error on 2nd format of {}: {:?}",
            path.display(),
            twice.diagnostics
        );
        assert_eq!(
            twice.value,
            once.value,
            "formatter not idempotent for {}",
            path.display()
        );
    }

    let corpus = [
        "-- leading note\nSELECT /*+ BROADCAST */ a, b, ROW_NUMBER() OVER (PARTITION BY a ORDER BY b DESC) AS rn FROM t1 UNION ALL SELECT a, b, 1 AS rn FROM t2;",
        "MACRO calc_rate(x, y) AS CASE WHEN @y = 0 THEN NULL ELSE @x / @y END;\nWITH cte AS (SELECT id, @calc_rate(a, b) AS r FROM src) SELECT * FROM cte;",
        "CREATE TABLE IF NOT EXISTS events (\n  id BIGINT NOT NULL,\n  tags ARRAY<STRING> NULL,\n  ts DATETIME(6) NOT NULL\n);",
    ];
    for (idx, sql) in corpus.iter().enumerate() {
        let once = format_sql(sql);
        assert!(
            once.diagnostics
                .iter()
                .all(|d| d.severity != karst_syntax::Severity::Error),
            "corpus[{idx}] error: {:?}",
            once.diagnostics
        );
        let twice = format_sql(&once.value);
        assert!(
            twice
                .diagnostics
                .iter()
                .all(|d| d.severity != karst_syntax::Severity::Error),
            "corpus[{idx}] 2nd format error: {:?}",
            twice.diagnostics
        );
        assert_eq!(
            twice.value, once.value,
            "formatter not idempotent on corpus[{idx}]"
        );
    }
}

#[test]
fn parses_and_interpolates_multi_tenant_template_ddl_and_ann_index() {
    use std::collections::BTreeMap;

    let ddl = r#"
CREATE TABLE IF NOT EXISTS internal.tenant_${TENANT_SLUG}.part2_consents (
  `id` VARCHAR(64) NOT NULL,
  `embedding` ARRAY<FLOAT> NOT NULL,
  `updated_at` DATETIMEV2(3) NOT NULL,
  INDEX idx_vec (`embedding`) USING ANN PROPERTIES ("index_type" = "hnsw", "metric_type" = "cosine", "dim" = "1536")
) ENGINE=OLAP
UNIQUE KEY(`id`)
DISTRIBUTED BY HASH(`id`) BUCKETS ${TENANT_BUCKETS}
PROPERTIES (
  "function_column.sequence_col" = "updated_at",
  "replication_num" = "3"
);
"#;

    let parsed = parse_file(ddl);
    assert!(
        parsed.diagnostics.is_empty(),
        "unexpected template DDL diagnostics: {:?}",
        parsed.diagnostics
    );
    assert_eq!(parsed.value.len(), 1);
    let FileItem::Statement(Statement::CreateTable(ct)) = &parsed.value[0] else {
        panic!("expected CreateTableStmt");
    };
    assert_eq!(
        ct.name.display_name(),
        "internal.tenant_${TENANT_SLUG}.part2_consents"
    );
    let Some(StorageSpec::Doris(doris)) = &ct.storage else {
        panic!("expected DorisStorageSpec");
    };
    let Some(DorisDistribution::Hash { columns, buckets }) = &doris.distributed_by else {
        panic!("expected HASH distribution, got {:?}", doris.distributed_by);
    };
    assert_eq!(columns.len(), 1);
    assert_eq!(columns[0].value, "id");
    assert_eq!(
        *buckets,
        DorisBuckets::Template("${TENANT_BUCKETS}".to_string())
    );
    assert_eq!(doris.indexes.len(), 1);
    assert_eq!(doris.indexes[0].using.as_deref(), Some("ANN"));
    assert_eq!(doris.indexes[0].properties.len(), 3);

    let formatted = format_sql(ddl);
    assert!(formatted.diagnostics.is_empty());
    let reparsed = parse_file(&formatted.value);
    assert!(
        reparsed.diagnostics.is_empty(),
        "formatted template DDL failed reparse: {:?}\n{}",
        reparsed.diagnostics,
        formatted.value
    );

    let mut vars = BTreeMap::new();
    vars.insert("TENANT_SLUG".to_string(), "acme".to_string());
    vars.insert("TENANT_BUCKETS".to_string(), "16".to_string());
    let interpolated = interpolate_template_vars(
        "SELECT * FROM internal.tenant_${TENANT_SLUG}.tbl_${OTHER} /* BUCKETS ${TENANT_BUCKETS} */",
        &vars,
    );
    assert_eq!(
        interpolated,
        "SELECT * FROM internal.tenant_acme.tbl_${OTHER} /* BUCKETS 16 */"
    );
}

#[test]
fn parses_doris_4x_cluster_admin_ddl_and_user_host_specs() {
    let sql = r#"
CREATE WORKLOAD GROUP IF NOT EXISTS interactive
PROPERTIES ("max_cpu_percent" = "70", "max_memory_percent" = "70%");

ALTER WORKLOAD GROUP interactive
PROPERTIES ("max_cpu_percent" = "60");

CREATE RESOURCE IF NOT EXISTS terminology_stage
PROPERTIES ("type" = "s3", "AWS_ENDPOINT" = "https://storage.googleapis.com");

CREATE CATALOG IF NOT EXISTS azra_lake PROPERTIES ("type" = "iceberg");

CREATE DATABASE IF NOT EXISTS azra_lake.terminology;

CREATE USER IF NOT EXISTS 'atc_ingest'@'%' IDENTIFIED BY '${ATC_PW}';

GRANT SELECT_PRIV, LOAD_PRIV ON azra_lake.terminology.atc_codes TO 'atc_ingest'@'%';

SET PROPERTY FOR 'atc_ingest' 'default_workload_group' = 'terminology_ingest';

REVOKE USAGE_PRIV ON WORKLOAD GROUP 'legacy_wg' FROM 'atc_ingest'@'%';

DROP WORKLOAD GROUP IF EXISTS legacy_wg;

ALTER TABLE internal.bronze.orders ADD COLUMN note STRING NULL;
"#;

    let parsed = parse_file(sql);
    assert!(
        parsed.diagnostics.is_empty(),
        "unexpected admin DDL diagnostics: {:?}",
        parsed.diagnostics
    );
    assert_eq!(parsed.value.len(), 11);
    assert!(parsed
        .value
        .iter()
        .all(|item| matches!(item, FileItem::Statement(Statement::AdminDdl { .. }))));

    let fmt1 = format_sql(sql);
    assert!(fmt1.diagnostics.is_empty());
    let fmt2 = format_sql(&fmt1.value);
    assert!(fmt2.diagnostics.is_empty());
    assert_eq!(fmt1.value, fmt2.value);
}

#[test]
fn parses_not_like_external_catalog_and_update_from_dml() {
    let sql = r#"
CREATE EXTERNAL CATALOG IF NOT EXISTS azra_lake PROPERTIES ("type" = "iceberg");

CREATE EXTERNAL CATALOG IF NOT EXISTS clinical_oltp PROPERTIES ("type" = "jdbc");

UPDATE internal.terminology.snomed_concept_rollup r
SET active = FALSE
FROM azra_lake.terminology.active_release ar
WHERE ar.code_system = 'SNOMED' AND r.code NOT LIKE 'C97%';

DELETE FROM internal.terminology.icd10_concept_rollup
WHERE description NOT ILIKE '%neoplasm%' AND code NOT REGEXP '^Z[0-9]+';

SELECT
  (code LIKE 'C%' AND code NOT LIKE 'C97%') AS is_malignant,
  description NOT ILIKE '%excluded%' AS keep_row
FROM internal.terminology.icd10_codes;
"#;

    let parsed = parse_file(sql);
    assert!(
        parsed.diagnostics.is_empty(),
        "unexpected Phase 5E parser diagnostics: {:?}",
        parsed.diagnostics
    );
    assert_eq!(parsed.value.len(), 5);
    assert!(matches!(
        parsed.value[0],
        FileItem::Statement(Statement::AdminDdl { .. })
    ));
    assert!(matches!(
        parsed.value[1],
        FileItem::Statement(Statement::AdminDdl { .. })
    ));
    assert!(matches!(
        parsed.value[2],
        FileItem::Statement(Statement::AdminDdl { .. })
    ));
    assert!(matches!(
        parsed.value[3],
        FileItem::Statement(Statement::AdminDdl { .. })
    ));
    assert!(matches!(
        parsed.value[4],
        FileItem::Statement(Statement::Query(_))
    ));

    let fmt1 = format_sql(sql);
    assert!(fmt1.diagnostics.is_empty());
    assert!(fmt1.value.contains("NOT LIKE"));
    assert!(fmt1.value.contains("NOT ILIKE"));
    let fmt2 = format_sql(&fmt1.value);
    assert!(fmt2.diagnostics.is_empty());
    assert_eq!(fmt1.value, fmt2.value);
}

#[test]
fn parses_generic_array_and_map_column_types_without_spaces() {
    let sql = "CREATE TABLE t (embedding ARRAY<FLOAT> NOT NULL, tags ARRAY<VARCHAR(32)> NULL, attrs MAP<STRING, INT> NULL);";
    let parsed = parse_file(sql);
    assert!(
        parsed.diagnostics.is_empty(),
        "unexpected generic column type diagnostics: {:?}",
        parsed.diagnostics
    );
    let FileItem::Statement(Statement::CreateTable(ct)) = &parsed.value[0] else {
        panic!("expected CREATE TABLE");
    };
    assert_eq!(ct.columns.len(), 3);
    assert_eq!(ct.columns[0].data_type, "ARRAY<FLOAT>");
    assert_eq!(ct.columns[1].data_type, "ARRAY<VARCHAR(32)>");
    assert_eq!(ct.columns[2].data_type, "MAP<STRING, INT>");
}

#[test]
fn parses_forward_only_model_header_with_or_without_equals() {
    for sql in [
        "MODEL (name silver.events, kind INCREMENTAL_BY_TIME_RANGE (time_column ts), forward_only = true); SELECT 1 AS id, CURRENT_TIMESTAMP() AS ts;",
        "MODEL (name silver.events, kind INCREMENTAL_BY_TIME_RANGE (time_column ts), forward_only true); SELECT 1 AS id, CURRENT_TIMESTAMP() AS ts;",
    ] {
        let parsed = parse_file(sql);
        assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);
        let FileItem::Model(m) = &parsed.value[0] else {
            panic!("expected model");
        };
        assert!(m.header.is_forward_only());
    }
}

#[test]
fn parses_and_formats_alter_table_fast_forward() {
    let sql = "ALTER TABLE lakehouse.silver.orders FAST FORWARD 'main' TO 'wap_prod';";
    let parsed = parse_file(sql);
    assert!(
        parsed.diagnostics.is_empty(),
        "unexpected FAST FORWARD diagnostics: {:?}",
        parsed.diagnostics
    );
    let FileItem::Statement(Statement::AlterTableBranch(stmt)) = &parsed.value[0] else {
        panic!("expected AlterTableBranch");
    };
    assert_eq!(stmt.op, karst_syntax::ast::BranchOp::FastForward);
    assert_eq!(stmt.ref_name.value, "main");
    assert_eq!(
        stmt.target_ref.as_ref().map(|i| i.value.as_str()),
        Some("wap_prod")
    );

    let fmt = format_sql(sql);
    assert!(fmt.diagnostics.is_empty(), "{:?}", fmt.diagnostics);
    assert_eq!(
        fmt.value.trim(),
        "ALTER TABLE lakehouse.silver.orders FAST FORWARD 'main' TO 'wap_prod';"
    );
}

#[test]
fn parses_and_formats_aggregate_filter_clause_and_contextual_filter_ident() {
    let sql = "\
SELECT
  COUNT(*) FILTER (WHERE status = 'active') AS active_cnt,
  MAX(amount) FILTER (WHERE amount > 0) AS max_pos,
  COUNT(DISTINCT user_id) FILTER (WHERE kind = 'paid') OVER (PARTITION BY org_id) AS paid_users,
  filter AS raw_filter_col
FROM events;"
        .trim();

    let parsed = parse_file(sql);
    assert!(
        parsed.diagnostics.is_empty(),
        "unexpected FILTER diagnostics: {:?}",
        parsed.diagnostics
    );

    let fmt1 = format_sql(sql);
    assert!(fmt1.diagnostics.is_empty(), "{:?}", fmt1.diagnostics);
    assert!(fmt1
        .value
        .contains("COUNT(*) FILTER (WHERE status = 'active')"));
    assert!(fmt1.value.contains("MAX(amount) FILTER (WHERE amount > 0)"));
    assert!(fmt1.value.contains(
        "COUNT(DISTINCT user_id) FILTER (WHERE kind = 'paid') OVER (PARTITION BY org_id)"
    ));
    assert!(fmt1.value.contains("filter AS raw_filter_col"));

    let fmt2 = format_sql(&fmt1.value);
    assert!(fmt2.diagnostics.is_empty(), "{:?}", fmt2.diagnostics);
    assert_eq!(fmt1.value, fmt2.value, "FILTER format must be idempotent");
}

#[test]
fn formats_operator_precedence_and_parentheses_faithfully() {
    let sql = "\
SELECT
  a AND (b OR c) AS c1,
  (a OR b) AND c AS c2,
  a AND ((b AND c) OR d LIKE 'Z85%') AS c3,
  NOT (a AND b) AS c4,
  NOT (a OR b) AS c5,
  (a - b) * 100.0 / c AS c6,
  a - (b - c) AS c7,
  a - (b + c) AS c8,
  a / (b * c) AS c9,
  (a + b) * (c + d) AS c10,
  -(-x) AS c11,
  -(a + b) AS c12,
  +(a - b) AS c13,
  (a OR b) IS NULL AS c14,
  (a = b) = TRUE AS c15,
  (a + b) IN (1, 2) AS c16,
  (a OR b) IN (TRUE, FALSE) AS c17,
  (a AND b) BETWEEN (x OR y) AND (z AND w) AS c18,
  a AND b AND c AS c19,
  a OR b OR c AS c20
FROM t;";

    let parsed = parse_file(sql);
    assert!(parsed.diagnostics.is_empty(), "{:?}", parsed.diagnostics);

    let fmt1 = format_sql(sql);
    assert!(fmt1.diagnostics.is_empty(), "{:?}", fmt1.diagnostics);

    let norm1 = normalize_sql(sql);
    assert!(norm1.diagnostics.is_empty(), "{:?}", norm1.diagnostics);

    for expected in [
        "a AND (b OR c) AS c1",
        "(a OR b) AND c AS c2",
        "a AND (b AND c OR d LIKE 'Z85%') AS c3",
        "NOT (a AND b) AS c4",
        "NOT (a OR b) AS c5",
        "(a - b) * 100.0 / c AS c6",
        "a - (b - c) AS c7",
        "a - (b + c) AS c8",
        "a / (b * c) AS c9",
        "(a + b) * (c + d) AS c10",
        "-(-x) AS c11",
        "-(a + b) AS c12",
        "+(a - b) AS c13",
        "(a OR b) IS NULL AS c14",
        "(a = b) = TRUE AS c15",
        "a + b IN (1, 2) AS c16",
        "(a OR b) IN (TRUE, FALSE) AS c17",
        "(a AND b) BETWEEN (x OR y) AND (z AND w) AS c18",
        "a AND b AND c AS c19",
        "a OR b OR c AS c20",
    ] {
        assert!(
            fmt1.value.contains(expected),
            "expected formatted output to contain `{expected}`, got:\n{}",
            fmt1.value
        );
    }

    // Re-parse formatted SQL and verify structural equivalence, distinctness from
    // unparenthesized grouping, and idempotence.
    let reparsed = parse_file(&fmt1.value);
    assert!(
        reparsed.diagnostics.is_empty(),
        "{:?}",
        reparsed.diagnostics
    );

    let fmt2 = format_sql(&fmt1.value);
    assert_eq!(fmt1.value, fmt2.value);

    let norm2 = normalize_sql(&fmt1.value);
    assert_eq!(norm1.value, norm2.value);

    let ungrouped_norm = normalize_sql("SELECT a AND b OR c FROM t;");
    let grouped_norm = normalize_sql("SELECT a AND (b OR c) FROM t;");
    assert_ne!(ungrouped_norm.value, grouped_norm.value);
}

#[test]
fn lexes_backslash_escapes_in_double_quoted_strings() {
    use karst_syntax::lexer::tokenize;
    use karst_syntax::token::TokenKind;

    let cases = [
        (r#""e.g. \"NCT06123456\"""#, r#"e.g. "NCT06123456""#),
        (r#""path\\to\\file""#, r"path\to\file"),
    ];

    for (input, expected) in cases {
        let lexed = tokenize(input);
        assert!(
            lexed.diagnostics.is_empty(),
            "unexpected diagnostics for {input}: {:?}",
            lexed.diagnostics
        );
        let non_eof: Vec<_> = lexed
            .tokens
            .iter()
            .filter(|t| !matches!(t.kind, TokenKind::Eof))
            .collect();
        assert_eq!(
            non_eof.len(),
            1,
            "expected 1 token for {input}: {non_eof:?}"
        );
        assert_eq!(
            non_eof[0].kind,
            TokenKind::QuotedIdent {
                value: expected.to_string(),
                quote: '"',
            }
        );
    }

    // Backtick-quoted identifiers must still treat backslashes literally.
    let bt = tokenize(r"`a\b`");
    assert!(bt.diagnostics.is_empty(), "{:?}", bt.diagnostics);
    assert_eq!(
        bt.tokens[0].kind,
        TokenKind::QuotedIdent {
            value: r"a\b".to_string(),
            quote: '`',
        }
    );
}
