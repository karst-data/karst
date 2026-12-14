//! Composable `TranspilePipeline` orchestrating AST passes and preserving comments.

use karst_syntax::ast::{FileItem, Statement};
use karst_syntax::{format_file, parse_file, Severity};

use crate::bigquery::BigQueryPass;
use crate::clickhouse::ClickHousePass;
use crate::databricks::DatabricksPass;
use crate::dialect::{RewriteNote, RewritePass, SourceDialect, TranspileResult};
use crate::duckdb::DuckDbPass;
use crate::filter::FilterClausePass;
use crate::mysql::MySqlPass;
use crate::oracle::OraclePass;
use crate::postgres::PostgresPass;
use crate::redshift::RedshiftPass;
use crate::snowflake::SnowflakePass;
use crate::spark_hive::SparkHivePass;
use crate::sqlite::SqlitePass;
use crate::starrocks::StarRocksPass;
use crate::trino::TrinoPass;
use crate::tsql::TSqlPass;
use crate::types::TypeMappingPass;

pub struct TranspilePipeline {
    source: SourceDialect,
    passes: Vec<Box<dyn RewritePass>>,
}

impl TranspilePipeline {
    #[must_use]
    pub fn for_source(source: SourceDialect) -> Self {
        let mut passes: Vec<Box<dyn RewritePass>> = Vec::new();
        match source {
            SourceDialect::Doris => {}
            SourceDialect::Spark | SourceDialect::Hive => {
                passes.push(Box::new(SparkHivePass));
                passes.push(Box::new(TypeMappingPass { source }));
            }
            SourceDialect::Postgres => {
                passes.push(Box::new(PostgresPass));
                passes.push(Box::new(TypeMappingPass { source }));
            }
            SourceDialect::Trino => {
                passes.push(Box::new(TrinoPass));
                passes.push(Box::new(TypeMappingPass { source }));
            }
            SourceDialect::Snowflake => {
                passes.push(Box::new(SnowflakePass));
                passes.push(Box::new(TypeMappingPass { source }));
            }
            SourceDialect::BigQuery => {
                passes.push(Box::new(BigQueryPass));
                passes.push(Box::new(TypeMappingPass { source }));
            }
            SourceDialect::ClickHouse => {
                passes.push(Box::new(ClickHousePass));
                passes.push(Box::new(TypeMappingPass { source }));
            }
            SourceDialect::DuckDb => {
                passes.push(Box::new(DuckDbPass));
                passes.push(Box::new(TypeMappingPass { source }));
            }
            SourceDialect::MySql => {
                passes.push(Box::new(MySqlPass));
                passes.push(Box::new(TypeMappingPass { source }));
            }
            SourceDialect::Redshift => {
                passes.push(Box::new(RedshiftPass));
                passes.push(Box::new(TypeMappingPass { source }));
            }
            SourceDialect::TSql => {
                passes.push(Box::new(TSqlPass));
                passes.push(Box::new(TypeMappingPass { source }));
            }
            SourceDialect::Oracle => {
                passes.push(Box::new(OraclePass));
                passes.push(Box::new(TypeMappingPass { source }));
            }
            SourceDialect::Databricks => {
                passes.push(Box::new(DatabricksPass));
                passes.push(Box::new(TypeMappingPass { source }));
            }
            SourceDialect::Sqlite => {
                passes.push(Box::new(SqlitePass));
                passes.push(Box::new(TypeMappingPass { source }));
            }
            SourceDialect::StarRocks => {
                passes.push(Box::new(StarRocksPass));
                passes.push(Box::new(TypeMappingPass { source }));
            }
        }
        if source != SourceDialect::Doris {
            passes.push(Box::new(FilterClausePass));
        }
        Self { source, passes }
    }

    #[must_use]
    pub fn with_pass(mut self, pass: Box<dyn RewritePass>) -> Self {
        self.passes.push(pass);
        self
    }

    pub fn transpile_sql(&self, sql: &str) -> Result<TranspileResult, Vec<String>> {
        let parsed = parse_file(sql);
        let errors: Vec<String> = parsed
            .diagnostics
            .iter()
            .filter(|d| d.severity == Severity::Error)
            .map(|d| d.render("<input>", sql))
            .collect();
        if !errors.is_empty() {
            return Err(errors);
        }

        let mut items = parsed.value;
        let mut notes: Vec<RewriteNote> = Vec::new();
        let mut warnings: Vec<String> = Vec::new();

        for pass in &self.passes {
            for item in &mut items {
                match item {
                    FileItem::Model(m) => {
                        if let Some(q) = &mut m.query {
                            pass.rewrite_query(q, &mut notes, &mut warnings);
                        }
                    }
                    FileItem::Audit(a) => {
                        pass.rewrite_query(&mut a.query, &mut notes, &mut warnings);
                    }
                    FileItem::Statement(stmt) => match stmt {
                        Statement::Query(q) => pass.rewrite_query(q, &mut notes, &mut warnings),
                        Statement::CreateTable(ct) => {
                            pass.rewrite_create_table(ct, &mut notes, &mut warnings);
                        }
                        Statement::CreateView(cv) => {
                            pass.rewrite_query(&mut cv.query, &mut notes, &mut warnings);
                        }
                        Statement::CreateMaterializedView(cmv) => {
                            pass.rewrite_query(&mut cmv.query, &mut notes, &mut warnings);
                        }
                        Statement::Insert(ins) => {
                            pass.rewrite_query(&mut ins.source, &mut notes, &mut warnings);
                        }
                        _ => {}
                    },
                    FileItem::Macro(_) | FileItem::Error(_) => {}
                }
            }
        }

        let out_sql = format_file(&items, &parsed.trivia);
        Ok(TranspileResult {
            source_dialect: self.source,
            sql: out_sql,
            notes,
            warnings,
        })
    }
}

/// Transpile source SQL from `from` dialect into Apache Doris 4.x Nereids SQL.
pub fn transpile_sql(sql: &str, from: SourceDialect) -> Result<TranspileResult, Vec<String>> {
    TranspilePipeline::for_source(from).transpile_sql(sql)
}
