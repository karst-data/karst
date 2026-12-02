//! Source-to-Doris 4.x type mapping pass for `CAST` expressions and `CREATE TABLE` columns.

use karst_syntax::ast::{CreateTableStmt, Expr, Query};

use crate::dialect::{RewriteNote, RewritePass, SourceDialect};
use crate::walk::visit_query_exprs_mut;

#[derive(Debug, Clone, Copy)]
pub struct TypeMappingPass {
    pub source: SourceDialect,
}

impl RewritePass for TypeMappingPass {
    fn name(&self) -> &'static str {
        "type_mapping"
    }

    fn rewrite_query(
        &self,
        query: &mut Query,
        notes: &mut Vec<RewriteNote>,
        _warnings: &mut Vec<String>,
    ) {
        if self.source == SourceDialect::Doris {
            return;
        }
        visit_query_exprs_mut(query, &mut |expr| {
            if let Expr::Cast { data_type, .. } = expr {
                if let Some(mapped) = map_type_to_doris(data_type, self.source) {
                    if !mapped.eq_ignore_ascii_case(data_type) {
                        notes.push(RewriteNote {
                            rule: self.name().to_string(),
                            message: format!("mapped type `{data_type}` -> `{mapped}`"),
                        });
                        *data_type = mapped;
                    }
                }
            }
        });
    }

    fn rewrite_create_table(
        &self,
        stmt: &mut CreateTableStmt,
        notes: &mut Vec<RewriteNote>,
        _warnings: &mut Vec<String>,
    ) {
        if self.source == SourceDialect::Doris {
            return;
        }
        for col in &mut stmt.columns {
            if let Some(mapped) = map_type_to_doris(&col.data_type, self.source) {
                if !mapped.eq_ignore_ascii_case(&col.data_type) {
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: format!(
                            "column `{}` type `{}` -> `{mapped}`",
                            col.name.value, col.data_type
                        ),
                    });
                    col.data_type = mapped;
                }
            }
        }
    }
}

/// Map a dialect type string (e.g. Postgres `TEXT[]`, `TIMESTAMPTZ`, `NUMERIC(18, 2)`,
/// Spark `LONG`) into its canonical Doris 4.x SQL type string.
#[must_use]
pub fn map_type_to_doris(raw: &str, source: SourceDialect) -> Option<String> {
    if source == SourceDialect::Doris {
        return None;
    }

    let trimmed = raw.trim();
    if let Some(elem) = trimmed.strip_suffix("[]") {
        let mapped_elem =
            map_type_to_doris(elem, source).unwrap_or_else(|| elem.trim().to_ascii_uppercase());
        return Some(format!("ARRAY<{mapped_elem}>"));
    }

    let upper = trimmed.to_ascii_uppercase();
    if let Some(inner) = upper
        .strip_prefix("ARRAY<")
        .and_then(|s| s.strip_suffix('>'))
    {
        let mapped = map_type_to_doris(inner, source).unwrap_or_else(|| inner.trim().to_string());
        return Some(format!("ARRAY<{mapped}>"));
    }

    if let Some(inner) = upper.strip_prefix("MAP<").and_then(|s| s.strip_suffix('>')) {
        if let Some((k, v)) = split_top_level_comma(inner) {
            let mk = map_type_to_doris(k, source).unwrap_or_else(|| k.trim().to_string());
            let mv = map_type_to_doris(v, source).unwrap_or_else(|| v.trim().to_string());
            return Some(format!("MAP<{mk}, {mv}>"));
        }
    }

    if source == SourceDialect::ClickHouse {
        if let Some(inner) = upper
            .strip_prefix("NULLABLE(")
            .or_else(|| upper.strip_prefix("LOWCARDINALITY("))
            .and_then(|s| s.strip_suffix(')'))
        {
            return Some(
                map_type_to_doris(inner, source).unwrap_or_else(|| inner.trim().to_string()),
            );
        }
        if let Some(inner) = upper
            .strip_prefix("ARRAY(")
            .and_then(|s| s.strip_suffix(')'))
        {
            let mapped =
                map_type_to_doris(inner, source).unwrap_or_else(|| inner.trim().to_string());
            return Some(format!("ARRAY<{mapped}>"));
        }
        if let Some(params) = upper
            .strip_prefix("DATETIME64(")
            .and_then(|s| s.strip_suffix(')'))
        {
            let precision = params.split(',').next().unwrap_or("3").trim();
            return Some(format!("DATETIME({precision})"));
        }
    }

    if source == SourceDialect::DuckDb {
        if let Some(inner) = upper
            .strip_prefix("LIST(")
            .and_then(|s| s.strip_suffix(')'))
        {
            let mapped =
                map_type_to_doris(inner, source).unwrap_or_else(|| inner.trim().to_string());
            return Some(format!("ARRAY<{mapped}>"));
        }
    }

    if let Some(params) = upper
        .strip_prefix("NUMERIC(")
        .or_else(|| upper.strip_prefix("BIGNUMERIC("))
        .or_else(|| upper.strip_prefix("NUMBER("))
        .and_then(|s| s.strip_suffix(')'))
    {
        return Some(format!("DECIMAL({params})"));
    }

    if let Some(params) = upper
        .strip_prefix("TIMESTAMP_NTZ(")
        .or_else(|| upper.strip_prefix("TIMESTAMP_LTZ("))
        .or_else(|| upper.strip_prefix("TIMESTAMP_TZ("))
        .or_else(|| upper.strip_prefix("TIMESTAMP("))
        .and_then(|s| s.strip_suffix(')'))
    {
        return Some(format!("DATETIME({params})"));
    }

    let mapped = match source {
        SourceDialect::Postgres => match upper.as_str() {
            "TEXT" | "CITEXT" => Some("STRING"),
            "BYTEA" => Some("VARBINARY"),
            "BOOL" => Some("BOOLEAN"),
            "INT2" | "SMALLSERIAL" => Some("SMALLINT"),
            "INT4" | "INTEGER" | "SERIAL" => Some("INT"),
            "INT8" | "BIGSERIAL" => Some("BIGINT"),
            "FLOAT4" | "REAL" => Some("FLOAT"),
            "FLOAT8" | "DOUBLE PRECISION" => Some("DOUBLE"),
            "NUMERIC" => Some("DECIMAL(38, 9)"),
            "TIMESTAMPTZ"
            | "TIMESTAMP"
            | "TIMESTAMP WITH TIME ZONE"
            | "TIMESTAMP WITHOUT TIME ZONE" => Some("DATETIME(6)"),
            "JSONB" => Some("JSON"),
            "UUID" => Some("VARCHAR(36)"),
            _ => None,
        },
        SourceDialect::Spark | SourceDialect::Hive => match upper.as_str() {
            "BYTE" => Some("TINYINT"),
            "SHORT" => Some("SMALLINT"),
            "INTEGER" => Some("INT"),
            "LONG" => Some("BIGINT"),
            "TIMESTAMP" | "TIMESTAMP_NTZ" | "TIMESTAMP_LTZ" => Some("DATETIME(6)"),
            "BINARY" => Some("VARBINARY"),
            _ => None,
        },
        SourceDialect::Trino => match upper.as_str() {
            "INTEGER" => Some("INT"),
            "REAL" => Some("FLOAT"),
            "VARCHAR" => Some("STRING"),
            "VARBINARY" => Some("VARBINARY"),
            "TIMESTAMP" | "TIMESTAMP WITH TIME ZONE" => Some("DATETIME(6)"),
            _ => None,
        },
        SourceDialect::Snowflake => match upper.as_str() {
            "NUMBER" => Some("DECIMAL(38, 0)"),
            "INTEGER" => Some("INT"),
            "FLOAT4" | "REAL" => Some("FLOAT"),
            "FLOAT8" | "DOUBLE PRECISION" => Some("DOUBLE"),
            "TEXT" | "VARCHAR" => Some("STRING"),
            "VARIANT" | "OBJECT" => Some("JSON"),
            "TIMESTAMP" | "TIMESTAMP_NTZ" | "TIMESTAMP_LTZ" | "TIMESTAMP_TZ" => Some("DATETIME(6)"),
            "BINARY" => Some("VARBINARY"),
            _ => None,
        },
        SourceDialect::BigQuery => match upper.as_str() {
            "INT64" => Some("BIGINT"),
            "FLOAT64" => Some("DOUBLE"),
            "BOOL" => Some("BOOLEAN"),
            "BYTES" => Some("VARBINARY"),
            "NUMERIC" | "BIGNUMERIC" => Some("DECIMAL(38, 9)"),
            "TIMESTAMP" => Some("DATETIME(6)"),
            "GEOGRAPHY" => Some("STRING"),
            _ => None,
        },
        SourceDialect::ClickHouse => match upper.as_str() {
            "INT8" | "UINT8" => Some("TINYINT"),
            "INT16" => Some("SMALLINT"),
            "INT32" | "UINT16" => Some("INT"),
            "INT64" | "UINT32" => Some("BIGINT"),
            "UINT64" => Some("LARGEINT"),
            "FLOAT32" => Some("FLOAT"),
            "FLOAT64" => Some("DOUBLE"),
            "STRING" | "FIXEDSTRING" => Some("STRING"),
            "DATETIME" => Some("DATETIME(6)"),
            "UUID" => Some("VARCHAR(36)"),
            _ => None,
        },
        SourceDialect::DuckDb => match upper.as_str() {
            "HUGEINT" | "UHUGEINT" | "UBIGINT" => Some("LARGEINT"),
            "UINTEGER" | "UINT" | "INT8" => Some("BIGINT"),
            "USMALLINT" | "INT4" | "INTEGER" => Some("INT"),
            "UTINYINT" | "INT2" => Some("SMALLINT"),
            "INT1" => Some("TINYINT"),
            "FLOAT4" | "REAL" => Some("FLOAT"),
            "FLOAT8" | "DOUBLE PRECISION" => Some("DOUBLE"),
            "BOOL" => Some("BOOLEAN"),
            "VARCHAR" | "TEXT" | "BPCHAR" | "UUID" => Some("STRING"),
            "BLOB" | "BYTEA" => Some("VARBINARY"),
            "TIMESTAMPTZ"
            | "TIMESTAMP"
            | "TIMESTAMP WITH TIME ZONE"
            | "TIMESTAMP WITHOUT TIME ZONE" => Some("DATETIME(6)"),
            _ => None,
        },
        SourceDialect::Doris => None,
    };

    mapped.map(str::to_string)
}

fn split_top_level_comma(s: &str) -> Option<(&str, &str)> {
    let mut depth = 0usize;
    for (idx, ch) in s.char_indices() {
        match ch {
            '<' | '(' => depth += 1,
            '>' | ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => return Some((&s[..idx], &s[idx + 1..])),
            _ => {}
        }
    }
    None
}
