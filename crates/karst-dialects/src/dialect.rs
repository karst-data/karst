//! Core dialect types and pluggable `RewritePass` trait.

use karst_syntax::ast::{CreateTableStmt, Query};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceDialect {
    Doris,
    Spark,
    Hive,
    Postgres,
    Trino,
    Snowflake,
    BigQuery,
    ClickHouse,
    DuckDb,
    MySql,
    Redshift,
    TSql,
    Oracle,
    Databricks,
    Sqlite,
    StarRocks,
}

impl SourceDialect {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "doris" | "doris4" => Ok(Self::Doris),
            "spark" | "sparksql" => Ok(Self::Spark),
            "hive" | "hiveql" => Ok(Self::Hive),
            "postgres" | "postgresql" | "pg" => Ok(Self::Postgres),
            "trino" | "presto" => Ok(Self::Trino),
            "snowflake" | "sf" => Ok(Self::Snowflake),
            "bigquery" | "bq" => Ok(Self::BigQuery),
            "clickhouse" | "ch" => Ok(Self::ClickHouse),
            "duckdb" | "duck" => Ok(Self::DuckDb),
            "mysql" => Ok(Self::MySql),
            "redshift" | "rs" => Ok(Self::Redshift),
            "tsql" | "mssql" | "sqlserver" => Ok(Self::TSql),
            "oracle" | "ora" | "plsql" => Ok(Self::Oracle),
            "databricks" | "dbx" => Ok(Self::Databricks),
            "sqlite" | "sqlite3" => Ok(Self::Sqlite),
            "starrocks" | "sr" => Ok(Self::StarRocks),
            other => Err(format!(
                "unknown source dialect `{other}` (expected doris, spark, hive, postgres, trino, snowflake, bigquery, clickhouse, duckdb, mysql, redshift, tsql, oracle, databricks, sqlite, or starrocks)"
            )),
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Doris => "doris",
            Self::Spark => "spark",
            Self::Hive => "hive",
            Self::Postgres => "postgres",
            Self::Trino => "trino",
            Self::Snowflake => "snowflake",
            Self::BigQuery => "bigquery",
            Self::ClickHouse => "clickhouse",
            Self::DuckDb => "duckdb",
            Self::MySql => "mysql",
            Self::Redshift => "redshift",
            Self::TSql => "tsql",
            Self::Oracle => "oracle",
            Self::Databricks => "databricks",
            Self::Sqlite => "sqlite",
            Self::StarRocks => "starrocks",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RewriteNote {
    pub rule: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranspileResult {
    pub source_dialect: SourceDialect,
    pub sql: String,
    pub notes: Vec<RewriteNote>,
    pub warnings: Vec<String>,
}

pub trait RewritePass {
    fn name(&self) -> &'static str;

    fn rewrite_query(
        &self,
        query: &mut Query,
        notes: &mut Vec<RewriteNote>,
        warnings: &mut Vec<String>,
    );

    fn rewrite_create_table(
        &self,
        _stmt: &mut CreateTableStmt,
        _notes: &mut Vec<RewriteNote>,
        _warnings: &mut Vec<String>,
    ) {
    }
}
