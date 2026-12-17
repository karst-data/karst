use karst_syntax::ast::{BranchOp, Expr, FileItem, Hint, SetExpr, Statement};
use karst_syntax::{format_sql, parse_file};

#[test]
fn parses_and_round_trips_doris_4x_nereids_conformance_corpus() {
    let corpus = r#"
INSERT OVERWRITE TABLE lakehouse.silver.orders @BRANCH(dev_alice)
PARTITION (p_20261130)
WITH LABEL karst_001 (order_id, customer_id, order_ts)
SELECT /*+ USE_MV(mv_orders), NO_USE_MV(mv_old), SET_VAR(compute_group = 'etl_cg') */
  order_id,
  customer_id,
  EXTRACT(DAY FROM order_ts) AS order_day
FROM lakehouse.bronze.orders_raw @BRANCH(main)
GROUP BY GROUPING SETS ((order_id, customer_id), (order_id), ());

INSERT INTO internal.gold.metrics_agg WITH LABEL karst_002
SELECT
  dt,
  user_id,
  SUM(cnt) AS total_cnt
FROM raw.events
GROUP BY ROLLUP(dt, user_id);

SELECT user_id, region, COUNT(*) AS n
FROM raw.events
GROUP BY CUBE(user_id, region);

CREATE OR REPLACE VIEW prod_gold.orders_v AS
SELECT order_id, customer_id FROM internal.mesh__silver.orders__abc123
UNION ALL
SELECT order_id, customer_id FROM lakehouse.mesh__silver.orders__abc123;

CREATE MATERIALIZED VIEW IF NOT EXISTS internal.gold.orders_daily_mv
BUILD DEFERRED
REFRESH AUTO MANUAL
DISTRIBUTED BY HASH(customer_id) BUCKETS AUTO
PROPERTIES ('replication_num' = '3')
AS
SELECT order_date, customer_id, COUNT(*) AS cnt
FROM lakehouse.silver.orders
GROUP BY order_date, customer_id;

REFRESH MATERIALIZED VIEW internal.gold.orders_daily_mv PARTITIONS (p_20261130);
REFRESH MATERIALIZED VIEW internal.gold.orders_daily_mv COMPLETE;

ALTER TABLE lakehouse.silver.orders CREATE OR REPLACE BRANCH IF NOT EXISTS dev_alice;
ALTER TABLE lakehouse.silver.orders DROP BRANCH IF EXISTS dev_alice;
ALTER TABLE lakehouse.silver.orders CREATE TAG release_2026_11;
ALTER TABLE lakehouse.silver.orders DROP TAG IF EXISTS release_2026_11;

CREATE TABLE internal.gold.user_uv_agg (
  dt DATE NOT NULL,
  uv BITMAP BITMAP_UNION NOT NULL,
  cnt BIGINT SUM DEFAULT '0'
)
AGGREGATE KEY (dt)
DISTRIBUTED BY HASH(dt) BUCKETS 16
PROPERTIES ('replication_num' = '3');
"#;

    let parsed = parse_file(corpus);
    assert!(
        parsed.diagnostics.is_empty(),
        "unexpected conformance diagnostics: {:?}",
        parsed.diagnostics
    );
    assert_eq!(parsed.value.len(), 12);

    // Check INSERT OVERWRITE @BRANCH + PARTITION + WITH LABEL + hints + GROUPING SETS
    let FileItem::Statement(Statement::Insert(ins)) = &parsed.value[0] else {
        panic!("expected InsertStmt");
    };
    assert!(ins.overwrite);
    assert_eq!(
        ins.branch.as_ref().map(|b| b.value.as_str()),
        Some("dev_alice")
    );
    assert_eq!(ins.partitions.len(), 1);
    assert_eq!(
        ins.label.as_ref().map(|l| l.value.as_str()),
        Some("karst_001")
    );
    assert_eq!(ins.columns.len(), 3);
    let SetExpr::Select(sel0) = &ins.source.body else {
        panic!("expected select");
    };
    assert!(matches!(&sel0.hints[0], Hint::UseMv(t) if t.len() == 1));
    assert!(matches!(&sel0.hints[1], Hint::NoUseMv(t) if t.len() == 1));
    assert!(matches!(&sel0.group_by[0], Expr::GroupingSets(sets) if sets.len() == 3));

    // Check ROLLUP / CUBE
    let FileItem::Statement(Statement::Insert(ins2)) = &parsed.value[1] else {
        panic!("expected InsertStmt");
    };
    let SetExpr::Select(sel1) = &ins2.source.body else {
        panic!("expected select");
    };
    assert!(matches!(&sel1.group_by[0], Expr::Rollup(args) if args.len() == 2));

    let FileItem::Statement(Statement::Query(q2)) = &parsed.value[2] else {
        panic!("expected Query");
    };
    let SetExpr::Select(sel2) = &q2.body else {
        panic!("expected select");
    };
    assert!(matches!(&sel2.group_by[0], Expr::Cube(args) if args.len() == 2));

    // Check CREATE OR REPLACE VIEW
    let FileItem::Statement(Statement::CreateView(cv)) = &parsed.value[3] else {
        panic!("expected CreateViewStmt");
    };
    assert!(cv.or_replace);

    // Check CREATE MATERIALIZED VIEW + REFRESH
    let FileItem::Statement(Statement::CreateMaterializedView(mv)) = &parsed.value[4] else {
        panic!("expected CreateMvStmt");
    };
    assert_eq!(mv.build_mode.as_deref(), Some("DEFERRED"));
    assert_eq!(mv.refresh_policy.as_deref(), Some("AUTO"));
    assert_eq!(mv.refresh_trigger.as_deref(), Some("MANUAL"));

    assert!(matches!(
        &parsed.value[5],
        FileItem::Statement(Statement::RefreshMaterializedView(r)) if r.partitions.len() == 1
    ));
    assert!(matches!(
        &parsed.value[6],
        FileItem::Statement(Statement::RefreshMaterializedView(r)) if r.policy.as_deref() == Some("COMPLETE")
    ));

    // Check ALTER TABLE BRANCH / TAG
    assert!(matches!(
        &parsed.value[7],
        FileItem::Statement(Statement::AlterTableBranch(a)) if a.op == BranchOp::ReplaceBranch && a.if_not_exists
    ));
    assert!(matches!(
        &parsed.value[8],
        FileItem::Statement(Statement::AlterTableBranch(a)) if a.op == BranchOp::DropBranch && a.if_exists
    ));
    assert!(matches!(
        &parsed.value[9],
        FileItem::Statement(Statement::AlterTableBranch(a)) if a.op == BranchOp::CreateTag
    ));
    assert!(matches!(
        &parsed.value[10],
        FileItem::Statement(Statement::AlterTableBranch(a)) if a.op == BranchOp::DropTag
    ));

    // Check AGGREGATE KEY column aggregates + DEFAULT
    let FileItem::Statement(Statement::CreateTable(ct)) = &parsed.value[11] else {
        panic!("expected CreateTableStmt");
    };
    assert_eq!(ct.columns[1].agg_type.as_deref(), Some("BITMAP_UNION"));
    assert_eq!(ct.columns[2].agg_type.as_deref(), Some("SUM"));
    assert_eq!(ct.columns[2].default_expr.as_deref(), Some("'0'"));

    // Format and re-parse round-trip
    let formatted = format_sql(corpus);
    assert!(
        formatted.diagnostics.is_empty(),
        "format diagnostics: {:?}",
        formatted.diagnostics
    );
    let reparsed = parse_file(&formatted.value);
    assert!(
        reparsed.diagnostics.is_empty(),
        "re-parse diagnostics: {:?}\nformatted:\n{}",
        reparsed.diagnostics,
        formatted.value
    );
    assert_eq!(reparsed.value.len(), parsed.value.len());
}

#[test]
fn parses_and_round_trips_doris_4x_mv_refresh_triggers() {
    let sql = r#"
CREATE MATERIALIZED VIEW IF NOT EXISTS internal.gold.mv_schedule_5m
BUILD IMMEDIATE
REFRESH AUTO ON SCHEDULE EVERY 5 MINUTE
DISTRIBUTED BY HASH(id) BUCKETS 8
AS
SELECT id FROM internal.silver.events;

CREATE MATERIALIZED VIEW internal.gold.mv_schedule_starts
BUILD DEFERRED
REFRESH COMPLETE ON SCHEDULE EVERY 1 HOUR STARTS '2026-01-01 00:00:00'
DISTRIBUTED BY RANDOM BUCKETS AUTO
AS
SELECT id FROM internal.silver.events;

CREATE MATERIALIZED VIEW internal.gold.mv_on_commit
REFRESH AUTO ON COMMIT
DISTRIBUTED BY HASH(id) BUCKETS AUTO
AS
SELECT id FROM internal.silver.events;

CREATE MATERIALIZED VIEW internal.gold.mv_on_manual
REFRESH COMPLETE ON MANUAL
DISTRIBUTED BY HASH(id) BUCKETS AUTO
AS
SELECT id FROM internal.silver.events;
"#;

    let parsed = parse_file(sql);
    assert!(
        parsed.diagnostics.is_empty(),
        "unexpected diagnostics: {:?}",
        parsed.diagnostics
    );
    assert_eq!(parsed.value.len(), 4);

    let expected = [
        ("AUTO", "ON SCHEDULE EVERY 5 MINUTE"),
        (
            "COMPLETE",
            "ON SCHEDULE EVERY 1 HOUR STARTS '2026-01-01 00:00:00'",
        ),
        ("AUTO", "ON COMMIT"),
        ("COMPLETE", "ON MANUAL"),
    ];

    for (idx, (exp_policy, exp_trigger)) in expected.iter().enumerate() {
        let FileItem::Statement(Statement::CreateMaterializedView(mv)) = &parsed.value[idx] else {
            panic!("expected CreateMaterializedView at index {idx}");
        };
        assert_eq!(mv.refresh_policy.as_deref(), Some(*exp_policy));
        assert_eq!(mv.refresh_trigger.as_deref(), Some(*exp_trigger));
    }

    let formatted = format_sql(sql);
    assert!(
        formatted.diagnostics.is_empty(),
        "format diagnostics: {:?}",
        formatted.diagnostics
    );
    let reparsed = parse_file(&formatted.value);
    assert!(
        reparsed.diagnostics.is_empty(),
        "re-parse diagnostics: {:?}\nformatted:\n{}",
        reparsed.diagnostics,
        formatted.value
    );
    assert_eq!(reparsed.value.len(), parsed.value.len());

    for (idx, (exp_policy, exp_trigger)) in expected.iter().enumerate() {
        let FileItem::Statement(Statement::CreateMaterializedView(mv)) = &reparsed.value[idx]
        else {
            panic!("expected reparsed CreateMaterializedView at index {idx}");
        };
        assert_eq!(mv.refresh_policy.as_deref(), Some(*exp_policy));
        assert_eq!(mv.refresh_trigger.as_deref(), Some(*exp_trigger));
    }
}

#[test]
fn rejects_invalid_doris_4x_mv_refresh_triggers() {
    let invalid_on_trigger = r#"
CREATE MATERIALIZED VIEW internal.gold.mv_bad_on
REFRESH AUTO ON BOGUS
AS
SELECT 1;
"#;
    let parsed_bad_on = parse_file(invalid_on_trigger);
    assert!(
        !parsed_bad_on.diagnostics.is_empty(),
        "expected parse error for REFRESH AUTO ON BOGUS"
    );

    let invalid_unit = r#"
CREATE MATERIALIZED VIEW internal.gold.mv_bad_unit
REFRESH AUTO ON SCHEDULE EVERY 5 BOGUS
AS
SELECT 1;
"#;
    let parsed_bad_unit = parse_file(invalid_unit);
    assert!(
        !parsed_bad_unit.diagnostics.is_empty(),
        "expected parse error for REFRESH AUTO ON SCHEDULE EVERY 5 BOGUS"
    );
}

#[test]
fn parses_doris_4_2_uuid_timestamp_ns_asof_join_warmup_and_python_udf() {
    use karst_syntax::ast::JoinKind;

    let sql = r#"
CREATE TABLE internal.analytics.events (
  event_id UUID NOT NULL DEFAULT UUID_V7(),
  corr_id UUID NULL DEFAULT UUID_V4(),
  recorded_ns TIMESTAMP_NS NOT NULL,
  updated_at DATETIME(6) NULL DEFAULT CURRENT_TIMESTAMP(6),
  message STRING NULL,
  INDEX idx_msg (message) USING INVERTED PROPERTIES("parser" = "unicode")
)
DUPLICATE KEY(event_id, recorded_ns)
DISTRIBUTED BY HASH(event_id) BUCKETS 8
PROPERTIES ("inverted_index_storage_format" = "V3");

SELECT a.event_id, q.quote_px
FROM internal.analytics.events a
ASOF LEFT JOIN internal.analytics.quotes q
  ON a.corr_id = q.corr_id AND a.recorded_ns >= q.ts_ns;

SELECT t.event_id, asof.quote_px
FROM internal.analytics.events t
INNER ASOF JOIN internal.analytics.quotes AS asof
  ON t.corr_id = asof.corr_id AND t.recorded_ns >= asof.ts_ns;

WARM UP COMPUTE GROUP cg_bi ON TABLES (internal.analytics.events, internal.analytics.mv_summary);
CANCEL WARM UP JOB WHERE JobId = 12345;

CREATE FUNCTION py_score(INT) RETURNS DOUBLE
PROPERTIES ("type" = "PYTHON_UDF", "file" = "s3://bucket/udf.zip", "symbol" = "score.eval");
"#;

    let parsed = parse_file(sql);
    assert!(
        parsed.diagnostics.is_empty(),
        "unexpected parse diagnostics: {:?}",
        parsed.diagnostics
    );
    assert_eq!(parsed.value.len(), 6);

    let FileItem::Statement(Statement::CreateTable(ct)) = &parsed.value[0] else {
        panic!("expected CREATE TABLE");
    };
    assert_eq!(ct.columns[0].data_type, "UUID");
    assert_eq!(ct.columns[0].default_expr.as_deref(), Some("UUID_V7()"));
    assert_eq!(ct.columns[1].data_type, "UUID");
    assert_eq!(ct.columns[1].default_expr.as_deref(), Some("UUID_V4()"));
    assert_eq!(ct.columns[2].data_type, "TIMESTAMP_NS");
    assert_eq!(
        ct.columns[3].default_expr.as_deref(),
        Some("CURRENT_TIMESTAMP(6)")
    );

    let FileItem::Statement(Statement::Query(q1)) = &parsed.value[1] else {
        panic!("expected ASOF LEFT JOIN query");
    };
    let SetExpr::Select(sel1) = &q1.body else {
        panic!("expected SELECT");
    };
    assert_eq!(sel1.from[0].joins[0].kind, JoinKind::AsofLeft);
    let formatted = format_sql(sql).value;
    assert!(formatted.contains("ASOF LEFT JOIN"), "{formatted}");
    assert!(formatted.contains("ASOF INNER JOIN"), "{formatted}");
    assert!(
        matches!(
            &parsed.value[3],
            FileItem::Statement(Statement::AdminDdl { .. })
        ),
        "WARM UP must parse as AdminDdl"
    );
    assert!(
        matches!(
            &parsed.value[4],
            FileItem::Statement(Statement::AdminDdl { .. })
        ),
        "CANCEL WARM UP must parse as AdminDdl"
    );
    assert!(
        matches!(
            &parsed.value[5],
            FileItem::Statement(Statement::AdminDdl { .. })
        ),
        "CREATE FUNCTION PYTHON_UDF must parse as AdminDdl"
    );
}
