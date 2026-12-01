//! CSV seed resolver, RFC 4180 parser, type inference, and Doris `INSERT OVERWRITE` renderer.

use std::fmt::Write;
use std::fs;
use std::path::{Path, PathBuf};

use karst_syntax::ast::Expr;

use crate::loader::LoadedModel;
use crate::plan::PlannedColumn;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SeedData {
    pub path: PathBuf,
    pub columns: Vec<PlannedColumn>,
    pub rows: Vec<Vec<String>>,
}

/// Resolve the CSV path for a `MODEL (... kind SEED ...)` from `path '...'` or `seeds/<table_name>.csv`.
#[must_use]
pub fn resolve_seed_path(project_root: &Path, model: &LoadedModel) -> Option<PathBuf> {
    for (k, v) in &model.def.header.raw_props {
        if k.value.eq_ignore_ascii_case("path") {
            if let Expr::String(rel) = v {
                let direct = Path::new(rel);
                if direct.is_absolute() {
                    return Some(direct.to_path_buf());
                }
                let from_root = project_root.join(rel);
                if from_root.exists() {
                    return Some(from_root);
                }
                if let Some(parent) = model.path.parent() {
                    let from_model = parent.join(rel);
                    if from_model.exists() {
                        return Some(from_model);
                    }
                }
                return Some(from_root);
            }
        }
    }

    let default_path = project_root
        .join("seeds")
        .join(format!("{}.csv", model.canonical_name.table));
    if default_path.exists() {
        Some(default_path)
    } else {
        None
    }
}

/// Parse an RFC 4180 CSV file with header row and infer `BIGINT` / `DOUBLE` / `BOOLEAN` / `STRING` columns.
pub fn parse_csv_seed(path: &Path) -> Result<SeedData, String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("failed to read seed CSV `{}`: {e}", path.display()))?;
    let records = parse_csv_records(&raw)?;
    let mut rec_iter = records.into_iter();
    let Some(header) = rec_iter.next() else {
        return Err(format!("seed CSV `{}` is empty", path.display()));
    };
    if header.is_empty() || header.iter().all(|h| h.trim().is_empty()) {
        return Err(format!(
            "seed CSV `{}` has empty header row",
            path.display()
        ));
    }

    let col_count = header.len();
    let rows: Vec<Vec<String>> = rec_iter
        .filter(|r| !(r.len() == 1 && r[0].trim().is_empty()))
        .collect();

    let mut columns = Vec::with_capacity(col_count);
    for (idx, col_name) in header.iter().enumerate() {
        let mut all_int = true;
        let mut all_float = true;
        let mut all_bool = true;
        let mut saw_non_empty = false;
        let mut nullable = false;

        for row in &rows {
            let cell = row.get(idx).map(String::as_str).unwrap_or("").trim();
            if cell.is_empty() {
                nullable = true;
                continue;
            }
            saw_non_empty = true;
            if cell.parse::<i64>().is_err() {
                all_int = false;
            }
            if cell.parse::<f64>().is_err() {
                all_float = false;
            }
            if !cell.eq_ignore_ascii_case("true") && !cell.eq_ignore_ascii_case("false") {
                all_bool = false;
            }
        }

        let inferred = if !saw_non_empty {
            "STRING"
        } else if all_bool {
            "BOOLEAN"
        } else if all_int {
            "BIGINT"
        } else if all_float {
            "DOUBLE"
        } else {
            "STRING"
        };

        columns.push(PlannedColumn {
            name: col_name.trim().to_string(),
            data_type: Some(inferred.to_string()),
            nullable,
        });
    }

    Ok(SeedData {
        path: path.to_path_buf(),
        columns,
        rows,
    })
}

/// Render an explicit-column Doris `INSERT OVERWRITE TABLE ... SELECT ... UNION ALL` statement for `seed`.
#[must_use]
pub fn render_seed_insert_sql(physical_table: &str, label: &str, seed: &SeedData) -> String {
    let cols_csv: String = seed
        .columns
        .iter()
        .map(|c| c.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    if seed.rows.is_empty() {
        return format!("-- seed `{physical_table}` ({cols_csv}): 0 rows");
    }

    let mut out =
        format!("INSERT OVERWRITE TABLE {physical_table} WITH LABEL {label} ({cols_csv})\n");
    for (r_idx, row) in seed.rows.iter().enumerate() {
        if r_idx > 0 {
            out.push_str("\nUNION ALL\n");
        }
        out.push_str("SELECT ");
        for (c_idx, col) in seed.columns.iter().enumerate() {
            if c_idx > 0 {
                out.push_str(", ");
            }
            let raw = row.get(c_idx).map(String::as_str).unwrap_or("").trim();
            let lit = if raw.is_empty() {
                "NULL".to_string()
            } else {
                match col.data_type.as_deref() {
                    Some("BIGINT" | "DOUBLE") => raw.to_string(),
                    Some("BOOLEAN") => {
                        if raw.eq_ignore_ascii_case("true") {
                            "TRUE".to_string()
                        } else {
                            "FALSE".to_string()
                        }
                    }
                    _ => format!("'{}'", raw.replace('\'', "''")),
                }
            };
            if r_idx == 0 {
                let _ = write!(out, "{lit} AS {}", col.name);
            } else {
                out.push_str(&lit);
            }
        }
    }
    out.push(';');
    out
}

fn parse_csv_records(input: &str) -> Result<Vec<Vec<String>>, String> {
    let mut records = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut chars = input.chars().peekable();
    let mut in_quotes = false;
    let mut field_started = false;

    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(ch);
            }
            continue;
        }

        match ch {
            '"' if !field_started => {
                in_quotes = true;
                field_started = true;
            }
            ',' => {
                row.push(std::mem::take(&mut field));
                field_started = false;
            }
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                row.push(std::mem::take(&mut field));
                records.push(std::mem::take(&mut row));
                field_started = false;
            }
            '\n' => {
                row.push(std::mem::take(&mut field));
                records.push(std::mem::take(&mut row));
                field_started = false;
            }
            other => {
                field.push(other);
                field_started = true;
            }
        }
    }

    if in_quotes {
        return Err("unterminated quoted field in CSV seed".to_string());
    }
    if field_started || !row.is_empty() {
        row.push(field);
        records.push(row);
    }

    Ok(records)
}
