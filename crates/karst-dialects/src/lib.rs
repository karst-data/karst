//! Composable AST-level source dialect transpilation passes (Spark/Hive, Postgres, Trino, Snowflake, BigQuery, ClickHouse, DuckDB, MySQL, Redshift, T-SQL, Oracle, Databricks, SQLite, StarRocks -> Doris 4.x).

pub mod bigquery;
pub mod clickhouse;
pub mod databricks;
pub mod dialect;
pub mod duckdb;
pub mod mysql;
pub mod oracle;
pub mod pipeline;
pub mod postgres;
pub mod redshift;
pub mod snowflake;
pub mod spark_hive;
pub mod sqlite;
pub mod starrocks;
pub mod trino;
pub mod tsql;
pub mod types;
pub mod walk;

pub use bigquery::BigQueryPass;
pub use clickhouse::ClickHousePass;
pub use databricks::DatabricksPass;
pub use dialect::{RewriteNote, RewritePass, SourceDialect, TranspileResult};
pub use duckdb::DuckDbPass;
pub use mysql::MySqlPass;
pub use oracle::OraclePass;
pub use pipeline::{transpile_sql, TranspilePipeline};
pub use postgres::PostgresPass;
pub use redshift::RedshiftPass;
pub use snowflake::SnowflakePass;
pub use spark_hive::SparkHivePass;
pub use sqlite::SqlitePass;
pub use starrocks::StarRocksPass;
pub use trino::TrinoPass;
pub use tsql::TSqlPass;
pub use types::{map_type_to_doris, TypeMappingPass};
