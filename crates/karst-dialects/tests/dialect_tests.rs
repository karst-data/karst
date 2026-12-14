use karst_dialects::{transpile_sql, SourceDialect};
use karst_syntax::parse_file;

fn assert_clean_doris_parse(sql: &str) {
    let parsed = parse_file(sql);
    assert!(
        parsed.diagnostics.is_empty(),
        "transpiled SQL had parse errors:\n{sql}\nDiagnostics: {:?}",
        parsed.diagnostics
    );
}

#[test]
fn spark_to_doris_rewrites_and_round_trips() {
    let spark_sql = r#"
SELECT
  DATE_TRUNC('day', event_ts) AS dt,
  NVL(country, 'US') AS country_code,
  COLLECT_LIST(item_id) AS items,
  COLLECT_SET(category) AS uniq_cats,
  GET_JSON_OBJECT(payload, '$.device.os') AS os_name,
  SIZE(tags) AS tag_cnt,
  SPLIT(raw_csv, ',') AS parts,
  CAST(user_id AS LONG) AS uid
FROM bronze.events
GROUP BY DATE_TRUNC('day', event_ts), NVL(country, 'US'), GET_JSON_OBJECT(payload, '$.device.os'), SIZE(tags), SPLIT(raw_csv, ','), CAST(user_id AS LONG);
"#;

    let res = transpile_sql(spark_sql, SourceDialect::Spark).expect("spark transpile succeeds");
    assert!(res.sql.contains("DATE_TRUNC(event_ts, 'day')"));
    assert!(res.sql.contains("COALESCE(country, 'US')"));
    assert!(res.sql.contains("ARRAY_AGG(item_id)"));
    assert!(res.sql.contains("ARRAY_AGG(DISTINCT category)"));
    assert!(res
        .sql
        .contains("JSON_EXTRACT_STRING(payload, '$.device.os')"));
    assert!(res.sql.contains("ARRAY_SIZE(tags)"));
    assert!(res.sql.contains("SPLIT_BY_REGEXP(raw_csv, ',')"));
    assert!(res.sql.contains("CAST(user_id AS BIGINT)"));
    assert!(!res.notes.is_empty());

    assert_clean_doris_parse(&res.sql);

    // Idempotent when passed through Doris target
    let idem = transpile_sql(&res.sql, SourceDialect::Doris).expect("doris idempotent");
    assert_clean_doris_parse(&idem.sql);
}

#[test]
fn postgres_to_doris_rewrites_and_round_trips() {
    let pg_sql = r#"
CREATE TABLE pg_orders (
  order_id UUID NOT NULL,
  user_notes TEXT NULL,
  raw_blob BYTEA NULL,
  extra JSONB NULL,
  created_at TIMESTAMPTZ NOT NULL,
  labels TEXT[] NULL
);

SELECT
  order_id::VARCHAR(36) AS oid,
  amount::NUMERIC(18, 2) AS amt,
  labels::TEXT[] AS lbls,
  DATE_TRUNC('month', created_at) AS mth,
  STRING_AGG(sku, ',') AS skus,
  TO_CHAR(created_at, 'YYYY-MM-DD HH24:MI:SS') AS formatted_ts,
  DATE_PART('year', created_at) AS yr,
  STRPOS(email, '@') AS at_pos,
  BTRIM(name) AS clean_name,
  first_name || ' ' || last_name AS full_name
FROM pg_orders;
"#;

    let res = transpile_sql(pg_sql, SourceDialect::Postgres).expect("postgres transpile succeeds");
    assert!(res.sql.contains("order_id VARCHAR(36)"));
    assert!(res.sql.contains("user_notes STRING"));
    assert!(res.sql.contains("raw_blob VARBINARY"));
    assert!(res.sql.contains("extra JSON"));
    assert!(res.sql.contains("created_at DATETIME(6)"));
    assert!(res.sql.contains("labels ARRAY<STRING>"));

    assert!(res.sql.contains("CAST(amount AS DECIMAL(18, 2))"));
    assert!(res.sql.contains("CAST(labels AS ARRAY<STRING>)"));
    assert!(res.sql.contains("DATE_TRUNC(created_at, 'month')"));
    assert!(res.sql.contains("GROUP_CONCAT(sku, ',')"));
    assert!(res
        .sql
        .contains("DATE_FORMAT(created_at, '%Y-%m-%d %H:%i:%s')"));
    assert!(res.sql.contains("EXTRACT(YEAR FROM created_at)"));
    assert!(res.sql.contains("INSTR(email, '@')"));
    assert!(res.sql.contains("TRIM(name)"));
    assert!(res.sql.contains("CONCAT(first_name, ' ', last_name)"));

    assert_clean_doris_parse(&res.sql);
}

#[test]
fn trino_to_doris_rewrites_and_round_trips() {
    let trino_sql = r#"
SELECT
  DATE_TRUNC('day', ts) AS dt,
  DATE_ADD('day', 7, ts) AS next_week,
  DATE_DIFF('day', start_dt, end_dt) AS days_elapsed,
  CARDINALITY(items) AS n_items,
  CONTAINS(items, 'book') AS has_book,
  JSON_EXTRACT_SCALAR(meta, '$.tier') AS tier,
  ARBITRARY(country) AS any_country,
  APPROX_DISTINCT(user_id) AS uv,
  a || b AS ab
FROM trino_events
WHERE REGEXP_LIKE(path, '^/api/v1');
"#;

    let res = transpile_sql(trino_sql, SourceDialect::Trino).expect("trino transpile succeeds");
    assert!(res.sql.contains("DATE_TRUNC(ts, 'day')"));
    assert!(res.sql.contains("DATE_ADD(ts, INTERVAL 7 DAY)"));
    assert!(res.sql.contains("DATEDIFF(end_dt, start_dt)"));
    assert!(res.sql.contains("ARRAY_SIZE(items)"));
    assert!(res.sql.contains("ARRAY_CONTAINS(items, 'book')"));
    assert!(res.sql.contains("JSON_EXTRACT_STRING(meta, '$.tier')"));
    assert!(res.sql.contains("ANY_VALUE(country)"));
    assert!(res.sql.contains("APPROX_COUNT_DISTINCT(user_id)"));
    assert!(res.sql.contains("CONCAT(a, b)"));
    assert!(res.sql.contains("path REGEXP '^/api/v1'"));

    assert_clean_doris_parse(&res.sql);
}

#[test]
fn transpiles_karst_model_file_preserving_header() {
    let model_sql = r#"
-- Migrated from Spark SQL
MODEL (
  name lakehouse.silver.sessions,
  kind FULL,
  storage ICEBERG (
    partition_by (days(session_day))
  )
);

SELECT
  DATE_TRUNC('day', started_at) AS session_day,
  NVL(channel, 'direct') AS channel,
  COLLECT_SET(page) AS pages_visited
FROM lakehouse.bronze.pageviews
GROUP BY DATE_TRUNC('day', started_at), NVL(channel, 'direct');
"#;

    let res = transpile_sql(model_sql, SourceDialect::Spark).expect("model transpile succeeds");
    assert!(res.sql.contains("MODEL ("));
    assert!(res.sql.contains("lakehouse.silver.sessions"));
    assert!(res.sql.contains("DATE_TRUNC(started_at, 'day')"));
    assert!(res.sql.contains("COALESCE(channel, 'direct')"));
    assert!(res.sql.contains("ARRAY_AGG(DISTINCT page)"));
    assert_clean_doris_parse(&res.sql);
}

#[test]
fn snowflake_to_doris_rewrites_and_round_trips() {
    let sf_sql = r#"
SELECT
  IFF(flag > 0, NVL(label, 'none'), TO_VARCHAR(code)) AS lbl,
  NVL2(opt, opt, 'fallback') AS opt_val,
  ZEROIFNULL(cnt) AS safe_cnt,
  DATE_TRUNC('day', ts) AS dt,
  DATEADD(day, 7, ts) AS next_wk,
  DATEDIFF(day, s, e) AS day_diff,
  PARSE_JSON(raw_json) AS parsed,
  LISTAGG(tag, ',') AS tags,
  a || b AS ab,
  CAST(raw_json AS VARIANT) AS payload_var,
  CAST(ts AS TIMESTAMP_NTZ) AS ts_ntz,
  CAST(amount AS NUMBER(18, 2)) AS amt
FROM sf_events
WHERE EQUAL_NULL(a, b);
"#;

    let res =
        transpile_sql(sf_sql, SourceDialect::Snowflake).expect("snowflake transpile succeeds");
    assert!(res
        .sql
        .contains("IF(flag > 0, COALESCE(label, 'none'), CAST(code AS STRING))"));
    assert!(res.sql.contains("IF(opt IS NOT NULL, opt, 'fallback')"));
    assert!(res.sql.contains("COALESCE(cnt, 0)"));
    assert!(res.sql.contains("DATE_TRUNC(ts, 'day')"));
    assert!(res.sql.contains("DATE_ADD(ts, INTERVAL 7 DAY)"));
    assert!(res.sql.contains("DATEDIFF(e, s)"));
    assert!(res.sql.contains("JSON_PARSE(raw_json)"));
    assert!(res.sql.contains("GROUP_CONCAT(tag, ',')"));
    assert!(res.sql.contains("CONCAT(a, b)"));
    assert!(res.sql.contains("CAST(raw_json AS JSON)"));
    assert!(res.sql.contains("CAST(ts AS DATETIME(6))"));
    assert!(res.sql.contains("CAST(amount AS DECIMAL(18, 2))"));
    assert!(res.sql.contains("a <=> b"));

    assert_clean_doris_parse(&res.sql);
}

#[test]
fn bigquery_to_doris_rewrites_and_round_trips() {
    let bq_sql = r#"
SELECT
  SAFE_DIVIDE(total_rev, items) AS avg_rev,
  IFNULL(region, 'US') AS rgn,
  ARRAY_LENGTH(tags) AS tag_cnt,
  STRING_AGG(tag, ',') AS all_tags,
  JSON_VALUE(meta, '$.plan') AS plan_tier,
  FORMAT_TIMESTAMP('%Y-%m-%d', created_at) AS fmt_ts,
  PARSE_DATE('%Y-%m-%d', ds) AS parsed_dt,
  DATE_TRUNC(created_at, DAY) AS dt,
  TO_JSON_STRING(meta) AS meta_str,
  SAFE_CAST(user_id AS INT64) AS uid,
  CAST(score AS FLOAT64) AS f_score,
  CAST(raw_bytes AS BYTES) AS bin_val
FROM bq_events
WHERE REGEXP_CONTAINS(path, '^/api');
"#;

    let res = transpile_sql(bq_sql, SourceDialect::BigQuery).expect("bigquery transpile succeeds");
    assert!(res
        .sql
        .contains("IF(items = 0 OR items IS NULL, NULL, total_rev / items)"));
    assert!(res.sql.contains("COALESCE(region, 'US')"));
    assert!(res.sql.contains("ARRAY_SIZE(tags)"));
    assert!(res.sql.contains("GROUP_CONCAT(tag, ',')"));
    assert!(res.sql.contains("JSON_EXTRACT_STRING(meta, '$.plan')"));
    assert!(res.sql.contains("DATE_FORMAT(created_at, '%Y-%m-%d')"));
    assert!(res.sql.contains("STR_TO_DATE(ds, '%Y-%m-%d')"));
    assert!(res.sql.contains("DATE_TRUNC(created_at, 'day')"));
    assert!(res.sql.contains("CAST(meta AS STRING)"));
    assert!(res.sql.contains("TRY_CAST(user_id AS BIGINT)"));
    assert!(res.sql.contains("CAST(score AS DOUBLE)"));
    assert!(res.sql.contains("CAST(raw_bytes AS VARBINARY)"));
    assert!(res.sql.contains("path REGEXP '^/api'"));

    assert_clean_doris_parse(&res.sql);
}

#[test]
fn clickhouse_to_doris_rewrites_and_round_trips() {
    let ch_sql = r#"
CREATE TABLE ch_events (
  event_id UInt64 NOT NULL,
  user_agent Nullable(String) NULL,
  env_tag LowCardinality(String) NULL,
  tags Array(Int64) NULL,
  ts DateTime64(3) NOT NULL
);

SELECT
  uniqExact(user_id) AS exact_uv,
  uniq(user_id) AS approx_uv,
  groupArray(tag) AS tags,
  groupUniqArray(tag) AS uniq_tags,
  toStartOfDay(ts) AS d,
  toStartOfHour(ts) AS h,
  toString(event_id) AS id_str,
  toInt64(raw_id) AS id_num,
  toDate(ts) AS dt,
  ifNull(env_tag, 'prod') AS env,
  position(path, '/v1') AS p,
  JSONExtractString(meta, 'plan') AS plan_tier,
  arrayElement(tags, 1) AS first_tag
FROM ch_events
WHERE match(path, '^/api');
"#;

    let res =
        transpile_sql(ch_sql, SourceDialect::ClickHouse).expect("clickhouse transpile succeeds");
    assert!(res.sql.contains("event_id LARGEINT"));
    assert!(res.sql.contains("user_agent STRING"));
    assert!(res.sql.contains("env_tag STRING"));
    assert!(res.sql.contains("tags ARRAY<BIGINT>"));
    assert!(res.sql.contains("ts DATETIME(3)"));

    assert!(res.sql.contains("COUNT(DISTINCT user_id)"));
    assert!(res.sql.contains("APPROX_COUNT_DISTINCT(user_id)"));
    assert!(res.sql.contains("ARRAY_AGG(tag)"));
    assert!(res.sql.contains("ARRAY_AGG(DISTINCT tag)"));
    assert!(res.sql.contains("DATE_TRUNC(ts, 'day')"));
    assert!(res.sql.contains("DATE_TRUNC(ts, 'hour')"));
    assert!(res.sql.contains("CAST(event_id AS STRING)"));
    assert!(res.sql.contains("CAST(raw_id AS BIGINT)"));
    assert!(res.sql.contains("CAST(ts AS DATE)"));
    assert!(res.sql.contains("COALESCE(env_tag, 'prod')"));
    assert!(res.sql.contains("INSTR(path, '/v1')"));
    assert!(res.sql.contains("JSON_EXTRACT_STRING(meta, 'plan')"));
    assert!(res.sql.contains("ELEMENT_AT(tags, 1)"));
    assert!(res.sql.contains("path REGEXP '^/api'"));

    assert_clean_doris_parse(&res.sql);
}

#[test]
fn duckdb_to_doris_rewrites_and_round_trips() {
    assert_eq!(SourceDialect::parse("duckdb"), Ok(SourceDialect::DuckDb));
    assert_eq!(SourceDialect::parse("duck"), Ok(SourceDialect::DuckDb));

    let duck_sql = r#"
CREATE TABLE duck_events (
  big_id HUGEINT NOT NULL,
  unsigned_id UBIGINT NOT NULL,
  tags LIST(VARCHAR) NULL,
  nums INT[] NULL,
  created_at TIMESTAMPTZ NOT NULL
);

SELECT
  STRING_AGG(tag, ',') AS all_tags,
  LIST(tag) AS tag_list,
  LIST_VALUE(1, 2, 3) AS nums_literal,
  STRFTIME(created_at, '%Y-%m-%d') AS fmt_dt,
  STRPTIME(ds, '%Y-%m-%d') AS parsed_dt,
  EPOCH(created_at) AS epoch_secs,
  TO_TIMESTAMP(epoch_val) AS ts_val,
  DATE_TRUNC('day', created_at) AS day_bucket,
  DATE_DIFF('day', start_dt, end_dt) AS diff_days,
  DATE_DIFF('hour', start_dt, end_dt) AS diff_hours,
  IFNULL(region, 'US') AS rgn,
  STRPOS(path, '/v1') AS pos,
  LEN(path) AS path_len,
  a || b AS ab,
  CAST(big_id AS HUGEINT) AS huge_id
FROM duck_events
WHERE REGEXP_MATCHES(path, '^/api');
"#;

    let res = transpile_sql(duck_sql, SourceDialect::DuckDb).expect("duckdb transpile succeeds");
    assert!(res.sql.contains("big_id LARGEINT"));
    assert!(res.sql.contains("unsigned_id LARGEINT"));
    assert!(res.sql.contains("tags ARRAY<STRING>"));
    assert!(res.sql.contains("nums ARRAY<INT>"));
    assert!(res.sql.contains("created_at DATETIME(6)"));

    assert!(res.sql.contains("GROUP_CONCAT(tag, ',')"));
    assert!(res.sql.contains("ARRAY_AGG(tag)"));
    assert!(res.sql.contains("ARRAY(1, 2, 3)"));
    assert!(res.sql.contains("DATE_FORMAT(created_at, '%Y-%m-%d')"));
    assert!(res.sql.contains("STR_TO_DATE(ds, '%Y-%m-%d')"));
    assert!(res.sql.contains("UNIX_TIMESTAMP(created_at)"));
    assert!(res.sql.contains("FROM_UNIXTIME(epoch_val)"));
    assert!(res.sql.contains("DATE_TRUNC(created_at, 'day')"));
    assert!(res.sql.contains("DATEDIFF(end_dt, start_dt)"));
    assert!(res.sql.contains("TIMESTAMPDIFF(HOUR, start_dt, end_dt)"));
    assert!(res.sql.contains("COALESCE(region, 'US')"));
    assert!(res.sql.contains("INSTR(path, '/v1')"));
    assert!(res.sql.contains("LENGTH(path)"));
    assert!(res.sql.contains("CONCAT(a, b)"));
    assert!(res.sql.contains("CAST(big_id AS LARGEINT)"));
    assert!(res.sql.contains("path REGEXP '^/api'"));
    assert!(!res.notes.is_empty());

    assert_clean_doris_parse(&res.sql);
}

#[test]
fn all_dialects_transpile_output_formats_idempotently() {
    let cases = [
        (
            SourceDialect::Spark,
            "SELECT DATE_TRUNC('day', ts), NVL(a, 'x'), COLLECT_LIST(b) FROM t;",
        ),
        (
            SourceDialect::Hive,
            "SELECT GET_JSON_OBJECT(meta, '$.id'), FROM_UNIXTIME(ts, 'yyyy-MM-dd') FROM t;",
        ),
        (
            SourceDialect::Postgres,
            "SELECT DATE_PART('year', ts), a || b, CAST(id AS TEXT) FROM t;",
        ),
        (
            SourceDialect::Trino,
            "SELECT APPROX_DISTINCT(uid), ELEMENT_AT(arr, 1), TRY_CAST(v AS BIGINT) FROM t;",
        ),
        (
            SourceDialect::Snowflake,
            "SELECT IFF(ok, 1, 0), ZEROIFNULL(x), DATEADD(day, 3, ts) FROM t;",
        ),
        (
            SourceDialect::BigQuery,
            "SELECT SAFE_DIVIDE(a, b), IFNULL(c, 0), DATE_TRUNC(ts, DAY) FROM t;",
        ),
        (
            SourceDialect::ClickHouse,
            "SELECT uniqExact(uid), toStartOfDay(ts), ifNull(a, 0) FROM t;",
        ),
        (
            SourceDialect::DuckDb,
            "SELECT STRING_AGG(tag, ','), DATE_DIFF('day', a, b), CAST(x AS HUGEINT) FROM t;",
        ),
        (
            SourceDialect::MySql,
            "SELECT IFNULL(a, 0), JSON_UNQUOTE(JSON_EXTRACT(meta, '$.k')), LCASE(name) FROM t;",
        ),
        (
            SourceDialect::Redshift,
            "SELECT NVL(a, 'x'), GETDATE(), JSON_EXTRACT_PATH_TEXT(meta, 'plan') FROM t;",
        ),
        (
            SourceDialect::TSql,
            "SELECT ISNULL(a, 0), IIF(ok, 1, 0), DATETRUNC(day, ts) FROM t;",
        ),
        (
            SourceDialect::Oracle,
            "SELECT NVL(a, 0), DECODE(s, 1, 'a', 'b'), TRUNC(ts, 'DAY') FROM t;",
        ),
        (
            SourceDialect::Databricks,
            "SELECT TRY_DIVIDE(a, b), CONTAINS(p, 'x'), DATE_TRUNC('DAY', ts) FROM t;",
        ),
        (
            SourceDialect::Sqlite,
            "SELECT IFNULL(a, 0), TOTAL(amt), STRFTIME('%Y-%m-%d', ts) FROM t;",
        ),
        (
            SourceDialect::StarRocks,
            "SELECT ARRAY_LENGTH(tags), PARSE_JSON(raw), DAYS_ADD(ts, 2) FROM t;",
        ),
    ];

    for (dialect, sql) in cases {
        let res = transpile_sql(sql, dialect).expect("transpile succeeds");
        assert_clean_doris_parse(&res.sql);
        let once = karst_syntax::format_sql(&res.sql);
        let twice = karst_syntax::format_sql(&once.value);
        assert_eq!(
            twice.value,
            once.value,
            "transpiled SQL not idempotent under format_sql for {}",
            dialect.as_str()
        );
    }
}

#[test]
fn mysql_to_doris_rewrites_and_round_trips() {
    assert_eq!(SourceDialect::parse("mysql"), Ok(SourceDialect::MySql));

    let mysql_sql = r#"
CREATE TABLE mysql_events (
  is_active TINYINT(1) NOT NULL,
  user_id INT(11) NOT NULL,
  big_id BIGINT UNSIGNED NOT NULL,
  mid_val MEDIUMINT NULL,
  payload LONGTEXT NULL,
  status ENUM('open', 'closed') NOT NULL,
  ts TIMESTAMP NOT NULL
);

SELECT
  IFNULL(region, 'US') AS rgn,
  ISNULL(deleted_at) AS not_deleted,
  JSON_UNQUOTE(JSON_EXTRACT(meta, '$.plan')) AS plan_tier,
  MID(path, 2, 4) AS prefix,
  LCASE(email) AS lower_email,
  UCASE(code) AS upper_code,
  CURDATE() AS d,
  SYSDATE() AS dt
FROM mysql_events
WHERE REGEXP_LIKE(path, '^/api');
"#;

    let res = transpile_sql(mysql_sql, SourceDialect::MySql).expect("mysql transpile succeeds");
    assert!(res.sql.contains("is_active BOOLEAN"));
    assert!(res.sql.contains("user_id INT"));
    assert!(res.sql.contains("big_id LARGEINT"));
    assert!(res.sql.contains("mid_val INT"));
    assert!(res.sql.contains("payload STRING"));
    assert!(res.sql.contains("status STRING"));
    assert!(res.sql.contains("ts DATETIME(6)"));

    assert!(res.sql.contains("COALESCE(region, 'US')"));
    assert!(res.sql.contains("deleted_at IS NULL"));
    assert!(res.sql.contains("JSON_EXTRACT_STRING(meta, '$.plan')"));
    assert!(res.sql.contains("SUBSTR(path, 2, 4)"));
    assert!(res.sql.contains("LOWER(email)"));
    assert!(res.sql.contains("UPPER(code)"));
    assert!(res.sql.contains("CURRENT_DATE()"));
    assert!(res.sql.contains("NOW()"));
    assert!(res.sql.contains("path REGEXP '^/api'"));
    assert!(!res.notes.is_empty());

    assert_clean_doris_parse(&res.sql);
}

#[test]
fn redshift_to_doris_rewrites_and_round_trips() {
    assert_eq!(
        SourceDialect::parse("redshift"),
        Ok(SourceDialect::Redshift)
    );
    assert_eq!(SourceDialect::parse("rs"), Ok(SourceDialect::Redshift));

    let rs_sql = r#"
CREATE TABLE rs_events (
  meta SUPER NULL,
  notes VARCHAR(MAX) NULL,
  small_id INT2 NOT NULL,
  big_id INT8 NOT NULL,
  ts TIMESTAMPTZ NOT NULL,
  raw VARBYTE NULL
);

SELECT
  NVL(region, 'US') AS rgn,
  NVL2(deleted_at, 'deleted', 'active') AS state,
  GETDATE() AS now_ts,
  LEN(path) AS path_len,
  CHARINDEX('/v1', path) AS pos,
  LISTAGG(tag, ',') AS all_tags,
  DATE_TRUNC('day', ts) AS dt,
  DATEADD(day, 7, ts) AS next_week,
  DATEDIFF(day, start_dt, end_dt) AS diff_days,
  DATEDIFF(hour, start_dt, end_dt) AS diff_hours,
  JSON_EXTRACT_PATH_TEXT(meta, 'user', 'tier') AS tier,
  first_name || last_name AS full_name
FROM rs_events;
"#;

    let res = transpile_sql(rs_sql, SourceDialect::Redshift).expect("redshift transpile succeeds");
    assert!(res.sql.contains("meta JSON"));
    assert!(res.sql.contains("notes STRING"));
    assert!(res.sql.contains("small_id SMALLINT"));
    assert!(res.sql.contains("big_id BIGINT"));
    assert!(res.sql.contains("ts DATETIME(6)"));
    assert!(res.sql.contains("raw VARBINARY"));

    assert!(res.sql.contains("COALESCE(region, 'US')"));
    assert!(res
        .sql
        .contains("IF(deleted_at IS NOT NULL, 'deleted', 'active')"));
    assert!(res.sql.contains("NOW()"));
    assert!(res.sql.contains("LENGTH(path)"));
    assert!(res.sql.contains("LOCATE('/v1', path)"));
    assert!(res.sql.contains("GROUP_CONCAT(tag, ',')"));
    assert!(res.sql.contains("DATE_TRUNC(ts, 'day')"));
    assert!(res.sql.contains("DATE_ADD(ts, INTERVAL 7 DAY)"));
    assert!(res.sql.contains("DATEDIFF(end_dt, start_dt)"));
    assert!(res.sql.contains("TIMESTAMPDIFF(HOUR, start_dt, end_dt)"));
    assert!(res.sql.contains("JSON_EXTRACT_STRING(meta, '$.user.tier')"));
    assert!(res.sql.contains("CONCAT(first_name, last_name)"));
    assert!(!res.notes.is_empty());

    assert_clean_doris_parse(&res.sql);
}

#[test]
fn tsql_to_doris_rewrites_and_round_trips() {
    assert_eq!(SourceDialect::parse("tsql"), Ok(SourceDialect::TSql));
    assert_eq!(SourceDialect::parse("mssql"), Ok(SourceDialect::TSql));
    assert_eq!(SourceDialect::parse("sqlserver"), Ok(SourceDialect::TSql));

    let tsql = r#"
CREATE TABLE tsql_events (
  is_active BIT NOT NULL,
  notes NVARCHAR(MAX) NULL,
  code NVARCHAR(64) NOT NULL,
  ts DATETIME2(3) NOT NULL,
  amount MONEY NULL,
  req_id UNIQUEIDENTIFIER NOT NULL,
  payload VARBINARY(MAX) NULL
);

SELECT
  ISNULL(region, 'US') AS rgn,
  IIF(is_active, 1, 0) AS active_flag,
  GETDATE() AS local_now,
  GETUTCDATE() AS utc_now,
  LEN(code) AS code_len,
  CHARINDEX('x', code) AS pos,
  STRING_AGG(tag, ',') AS all_tags,
  SUBSTRING(code, 1, 3) AS prefix,
  DATEADD(day, 5, ts) AS plus_five,
  DATEDIFF(day, start_dt, end_dt) AS diff_days,
  DATEDIFF(hour, start_dt, end_dt) AS diff_hours,
  DATETRUNC(day, ts) AS day_bucket,
  JSON_VALUE(meta, '$.tier') AS tier,
  NEWID() AS row_uuid
FROM tsql_events;
"#;

    let res = transpile_sql(tsql, SourceDialect::TSql).expect("tsql transpile succeeds");
    assert!(res.sql.contains("is_active BOOLEAN"));
    assert!(res.sql.contains("notes STRING"));
    assert!(res.sql.contains("code VARCHAR(64)"));
    assert!(res.sql.contains("ts DATETIME(3)"));
    assert!(res.sql.contains("amount DECIMAL(19, 4)"));
    assert!(res.sql.contains("req_id STRING"));
    assert!(res.sql.contains("payload VARBINARY"));

    assert!(res.sql.contains("COALESCE(region, 'US')"));
    assert!(res.sql.contains("IF(is_active, 1, 0)"));
    assert!(res.sql.contains("NOW()"));
    assert!(res.sql.contains("UTC_TIMESTAMP()"));
    assert!(res.sql.contains("LENGTH(code)"));
    assert!(res.sql.contains("LOCATE('x', code)"));
    assert!(res.sql.contains("GROUP_CONCAT(tag, ',')"));
    assert!(res.sql.contains("SUBSTR(code, 1, 3)"));
    assert!(res.sql.contains("DATE_ADD(ts, INTERVAL 5 DAY)"));
    assert!(res.sql.contains("DATEDIFF(end_dt, start_dt)"));
    assert!(res.sql.contains("TIMESTAMPDIFF(HOUR, start_dt, end_dt)"));
    assert!(res.sql.contains("DATE_TRUNC(ts, 'day')"));
    assert!(res.sql.contains("JSON_EXTRACT_STRING(meta, '$.tier')"));
    assert!(res.sql.contains("UUID()"));
    assert!(!res.notes.is_empty());

    assert_clean_doris_parse(&res.sql);
}

#[test]
fn oracle_to_doris_rewrites_and_round_trips() {
    assert_eq!(SourceDialect::parse("oracle"), Ok(SourceDialect::Oracle));
    assert_eq!(SourceDialect::parse("ora"), Ok(SourceDialect::Oracle));
    assert_eq!(SourceDialect::parse("plsql"), Ok(SourceDialect::Oracle));

    let ora_sql = r#"
CREATE TABLE ora_events (
  small_num NUMBER(9) NOT NULL,
  big_num NUMBER(18) NOT NULL,
  amount NUMBER(12, 2) NULL,
  unbounded_num NUMBER NULL,
  label VARCHAR2(64 CHAR) NOT NULL,
  alt_label NVARCHAR2(32 BYTE) NULL,
  notes CLOB NULL,
  raw_id RAW(16) NOT NULL,
  score BINARY_DOUBLE NULL,
  created_at DATE NOT NULL
);

SELECT
  NVL(a, 0) AS nvl_a,
  NVL2(b, 'yes', 'no') AS nvl2_b,
  DECODE(status, 1, 'open', 2, 'closed', 'other') AS status_lbl,
  SYSDATE() AS sys_dt,
  SYSTIMESTAMP() AS sys_ts,
  SYS_GUID() AS guid,
  TO_CHAR(ts, '%Y-%m-%d') AS fmt_ts,
  TO_CHAR(n) AS str_n,
  TO_NUMBER(s) AS num_s,
  TO_DATE(d, '%Y-%m-%d') AS parsed_dt,
  LISTAGG(tag, ',') AS all_tags,
  ADD_MONTHS(ts, 3) AS plus_3m,
  TRUNC(ts, 'DAY') AS day_bucket,
  TRUNC(val, 2) AS num_trunc,
  first_name || ' ' || last_name AS full_name
FROM dual
WHERE REGEXP_LIKE(code, '^[A-Z]+$');
"#;

    let res = transpile_sql(ora_sql, SourceDialect::Oracle).expect("oracle transpile succeeds");
    assert!(res.sql.contains("small_num INT"));
    assert!(res.sql.contains("big_num BIGINT"));
    assert!(res.sql.contains("amount DECIMAL(12, 2)"));
    assert!(res.sql.contains("unbounded_num DECIMAL(38, 9)"));
    assert!(res.sql.contains("label VARCHAR(64)"));
    assert!(res.sql.contains("alt_label VARCHAR(32)"));
    assert!(res.sql.contains("notes STRING"));
    assert!(res.sql.contains("raw_id VARBINARY"));
    assert!(res.sql.contains("score DOUBLE"));
    assert!(res.sql.contains("created_at DATETIME(6)"));

    assert!(res.sql.contains("COALESCE(a, 0)"));
    assert!(res.sql.contains("IF(b IS NOT NULL, 'yes', 'no')"));
    assert!(res.sql.contains(
        "CASE WHEN status <=> 1 THEN 'open' WHEN status <=> 2 THEN 'closed' ELSE 'other' END"
    ));
    assert!(res.sql.contains("NOW()"));
    assert!(res.sql.contains("UUID()"));
    assert!(res.sql.contains("DATE_FORMAT(ts, '%Y-%m-%d')"));
    assert!(res.sql.contains("CAST(n AS STRING)"));
    assert!(res.sql.contains("CAST(s AS DOUBLE)"));
    assert!(res.sql.contains("STR_TO_DATE(d, '%Y-%m-%d')"));
    assert!(res.sql.contains("GROUP_CONCAT(tag, ',')"));
    assert!(res.sql.contains("DATE_ADD(ts, INTERVAL 3 MONTH)"));
    assert!(res.sql.contains("DATE_TRUNC(ts, 'day')"));
    assert!(res.sql.contains("TRUNC(val, 2)"));
    assert!(res.sql.contains("CONCAT(first_name, ' ', last_name)"));
    assert!(res.sql.contains("code REGEXP '^[A-Z]+$'"));
    assert!(!res.notes.is_empty());

    assert_clean_doris_parse(&res.sql);
}

#[test]
fn databricks_to_doris_rewrites_and_round_trips() {
    assert_eq!(
        SourceDialect::parse("databricks"),
        Ok(SourceDialect::Databricks)
    );
    assert_eq!(SourceDialect::parse("dbx"), Ok(SourceDialect::Databricks));

    let dbx_sql = r#"
CREATE TABLE dbx_events (
  b BYTE,
  s SHORT,
  i INTEGER,
  l LONG,
  ts TIMESTAMP_NTZ,
  bin BINARY,
  payload VARIANT
);

SELECT
  TRY_DIVIDE(rev, qty) AS unit_rev,
  NVL(a, 0) AS nvl_a,
  IFNULL(b, 'x') AS ifnull_b,
  NVL2(c, 1, 0) AS nvl2_c,
  CONTAINS(path, '/v2') AS has_v2,
  STARTSWITH(path, '/api') AS is_api,
  ENDSWITH(path, '.json') AS is_json,
  DATE_TRUNC('DAY', ts) AS day_bucket,
  DATEADD(day, 7, ts) AS next_wk,
  COLLECT_LIST(tag) AS tags,
  COLLECT_SET(tag) AS uniq_tags,
  GET_JSON_OBJECT(meta, '$.tier') AS tier,
  TO_JSON(payload) AS payload_str,
  SIZE(tags) AS tag_cnt,
  SORT_ARRAY(tags) AS sorted_tags,
  SPLIT(path, '/') AS parts,
  TO_UNIX_TIMESTAMP(ts) AS epoch_s,
  a || '_' || b AS ab
FROM dbx_events
WHERE REGEXP_LIKE(code, '^[A-Z]+$') AND path RLIKE '^/api';
"#;

    let res =
        transpile_sql(dbx_sql, SourceDialect::Databricks).expect("databricks transpile succeeds");
    assert!(res.sql.contains("b TINYINT"));
    assert!(res.sql.contains("s SMALLINT"));
    assert!(res.sql.contains("i INT"));
    assert!(res.sql.contains("l BIGINT"));
    assert!(res.sql.contains("ts DATETIME(6)"));
    assert!(res.sql.contains("bin VARBINARY"));
    assert!(res.sql.contains("payload JSON"));

    assert!(res
        .sql
        .contains("IF(qty = 0 OR qty IS NULL, NULL, rev / qty)"));
    assert!(res.sql.contains("COALESCE(a, 0)"));
    assert!(res.sql.contains("COALESCE(b, 'x')"));
    assert!(res.sql.contains("IF(c IS NOT NULL, 1, 0)"));
    assert!(res.sql.contains("INSTR(path, '/v2') > 0"));
    assert!(res.sql.contains("STARTS_WITH(path, '/api')"));
    assert!(res.sql.contains("ENDS_WITH(path, '.json')"));
    assert!(res.sql.contains("DATE_TRUNC(ts, 'day')"));
    assert!(res.sql.contains("DATE_ADD(ts, INTERVAL 7 DAY)"));
    assert!(res.sql.contains("ARRAY_AGG(tag)"));
    assert!(res.sql.contains("ARRAY_AGG(DISTINCT tag)"));
    assert!(res.sql.contains("JSON_EXTRACT_STRING(meta, '$.tier')"));
    assert!(res.sql.contains("CAST(payload AS STRING)"));
    assert!(res.sql.contains("ARRAY_SIZE(tags)"));
    assert!(res.sql.contains("ARRAY_SORT(tags)"));
    assert!(res.sql.contains("SPLIT_BY_REGEXP(path, '/')"));
    assert!(res.sql.contains("UNIX_TIMESTAMP(ts)"));
    assert!(res.sql.contains("CONCAT(a, '_', b)"));
    assert!(res.sql.contains("code REGEXP '^[A-Z]+$'"));
    assert!(res.sql.contains("path REGEXP '^/api'"));
    assert!(!res.notes.is_empty());

    assert_clean_doris_parse(&res.sql);
}

#[test]
fn sqlite_to_doris_rewrites_and_round_trips() {
    assert_eq!(SourceDialect::parse("sqlite"), Ok(SourceDialect::Sqlite));
    assert_eq!(SourceDialect::parse("sqlite3"), Ok(SourceDialect::Sqlite));

    let sqlite_sql = r#"
CREATE TABLE sqlite_events (
  id INTEGER NOT NULL,
  name TEXT,
  score REAL,
  raw_bin BLOB,
  amt NUMERIC,
  ts DATETIME,
  code NVARCHAR(32)
);

SELECT
  IFNULL(name, 'anon') AS n,
  IIF(score > 0, 1, 0) AS pos,
  TOTAL(amt) AS tot_amt,
  RANDOM() AS rnd,
  STRFTIME('%Y-%m-%d', ts) AS dt_str,
  UNIXEPOCH(ts) AS epoch_s,
  DATETIME('now') AS now_ts,
  DATE('now') AS cur_dt,
  JSON_EXTRACT(meta, '$.tier') AS tier,
  PRINTF('%s:%d', name, id) AS formatted,
  name || '_' || code AS label
FROM sqlite_events;
"#;

    let res = transpile_sql(sqlite_sql, SourceDialect::Sqlite).expect("sqlite transpile succeeds");
    assert!(res.sql.contains("id BIGINT"));
    assert!(res.sql.contains("name STRING"));
    assert!(res.sql.contains("score DOUBLE"));
    assert!(res.sql.contains("raw_bin VARBINARY"));
    assert!(res.sql.contains("amt DECIMAL(38, 9)"));
    assert!(res.sql.contains("ts DATETIME(6)"));
    assert!(res.sql.contains("code VARCHAR(32)"));

    assert!(res.sql.contains("COALESCE(name, 'anon')"));
    assert!(res.sql.contains("IF(score > 0, 1, 0)"));
    assert!(res.sql.contains("COALESCE(SUM(amt), 0)"));
    assert!(res.sql.contains("RAND()"));
    assert!(res.sql.contains("DATE_FORMAT(ts, '%Y-%m-%d')"));
    assert!(res.sql.contains("UNIX_TIMESTAMP(ts)"));
    assert!(res.sql.contains("NOW()"));
    assert!(res.sql.contains("CURRENT_DATE()"));
    assert!(res.sql.contains("JSON_EXTRACT_STRING(meta, '$.tier')"));
    assert!(res.sql.contains("FORMAT('%s:%d', name, id)"));
    assert!(res.sql.contains("CONCAT(name, '_', code)"));
    assert!(!res.notes.is_empty());

    assert_clean_doris_parse(&res.sql);
}

#[test]
fn starrocks_to_doris_rewrites_and_round_trips() {
    assert_eq!(
        SourceDialect::parse("starrocks"),
        Ok(SourceDialect::StarRocks)
    );
    assert_eq!(SourceDialect::parse("sr"), Ok(SourceDialect::StarRocks));

    let sr_sql = r#"
CREATE TABLE sr_events (
  id BIGINT(20) NOT NULL,
  is_ok TINYINT(1),
  raw_bin VARBINARY(64),
  ts DATETIME,
  payload JSON
);

SELECT
  ARRAY_LENGTH(tags) AS tag_cnt,
  PARSE_JSON(raw) AS parsed,
  GET_JSON_STRING(meta, '$.plan') AS plan_tier,
  GET_JSON_INT(meta, '$.cnt') AS cnt_val,
  GET_JSON_DOUBLE(meta, '$.score') AS score_val,
  GET_JSON_BOOL(meta, '$.active') AS active_flag,
  JSON_QUERY(meta, '$.nested') AS nested_json,
  DATE_TRUNC('DAY', ts) AS day_bucket,
  DAYS_ADD(ts, 7) AS plus_7d,
  DAYS_SUB(ts, 1) AS minus_1d,
  IFNULL(code, 'NA') AS safe_code,
  TO_DATE(ts) AS d,
  TO_DATETIME(ts_str) AS dt,
  CURRENT_TIMESTAMP() AS cur_ts,
  a || ':' || b AS ab
FROM sr_events;
"#;

    let res =
        transpile_sql(sr_sql, SourceDialect::StarRocks).expect("starrocks transpile succeeds");
    assert!(res.sql.contains("id BIGINT"));
    assert!(res.sql.contains("is_ok BOOLEAN"));
    assert!(res.sql.contains("raw_bin VARBINARY"));
    assert!(res.sql.contains("ts DATETIME(6)"));
    assert!(res.sql.contains("payload JSON"));

    assert!(res.sql.contains("ARRAY_SIZE(tags)"));
    assert!(res.sql.contains("JSON_PARSE(raw)"));
    assert!(res.sql.contains("JSON_EXTRACT_STRING(meta, '$.plan')"));
    assert!(res.sql.contains("JSON_EXTRACT_INT(meta, '$.cnt')"));
    assert!(res.sql.contains("JSON_EXTRACT_DOUBLE(meta, '$.score')"));
    assert!(res.sql.contains("JSON_EXTRACT_BOOL(meta, '$.active')"));
    assert!(res.sql.contains("JSON_EXTRACT(meta, '$.nested')"));
    assert!(res.sql.contains("DATE_TRUNC(ts, 'day')"));
    assert!(res.sql.contains("DATE_ADD(ts, INTERVAL 7 DAY)"));
    assert!(res.sql.contains("DATE_SUB(ts, INTERVAL 1 DAY)"));
    assert!(res.sql.contains("COALESCE(code, 'NA')"));
    assert!(res.sql.contains("CAST(ts AS DATE)"));
    assert!(res.sql.contains("CAST(ts_str AS DATETIME(6))"));
    assert!(res.sql.contains("NOW()"));
    assert!(res.sql.contains("CONCAT(a, ':', b)"));
    assert!(!res.notes.is_empty());

    assert_clean_doris_parse(&res.sql);
}

#[test]
fn rewrites_ansi_filter_clause_to_doris_case_when() {
    let duckdb_sql = r#"
SELECT
  COUNT(*) FILTER (WHERE status = 'active') AS active_cnt,
  MAX(payor_reference || ':' || kind) FILTER (WHERE DATE_DIFF('day', created_at, CURRENT_DATE) <= 30) AS recent_payor,
  COUNT(DISTINCT patient_id) FILTER (WHERE claim_use = 'preauthorization') AS pa_patients
FROM claims;
"#;
    let duck = transpile_sql(duckdb_sql, SourceDialect::DuckDb).expect("duckdb filter transpile");
    assert!(!duck.sql.contains("FILTER"), "{}", duck.sql);
    assert!(duck
        .sql
        .contains("COUNT(CASE WHEN status = 'active' THEN 1 END)"));
    assert!(duck
        .sql
        .contains("MAX(CASE WHEN DATEDIFF(CURRENT_DATE, created_at) <= 30 THEN CONCAT(payor_reference, ':', kind) END)"));
    assert!(duck
        .sql
        .contains("COUNT(DISTINCT CASE WHEN claim_use = 'preauthorization' THEN patient_id END)"));
    assert_clean_doris_parse(&duck.sql);

    let pg_sql = "SELECT STRING_AGG(code, ',') FILTER (WHERE active = TRUE) AS codes FROM diag;";
    let pg = transpile_sql(pg_sql, SourceDialect::Postgres).expect("pg filter transpile");
    assert!(!pg.sql.contains("FILTER"), "{}", pg.sql);
    assert!(pg
        .sql
        .contains("GROUP_CONCAT(CASE WHEN active = TRUE THEN code END, ',')"));
    assert_clean_doris_parse(&pg.sql);
}
