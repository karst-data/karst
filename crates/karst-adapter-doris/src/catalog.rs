//! Live and offline Apache Doris / Iceberg catalog provider inspecting
//! `SHOW TABLES` / `SHOW CREATE TABLE` or `proto2type` / `atlas-doris` DDL directories.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use karst_semantics::{
    parse_data_type, CanonicalTableRef, CatalogSnapshot, ColumnMeta, DataType, StorageKind,
    TableMeta,
};
use karst_syntax::ast::{CreateTableStmt, FileItem, Statement, StorageSpec};
use karst_syntax::{interpolate_template_vars, parse_file, Severity};

use crate::executor::SqlExecutor;

fn create_table_to_table_meta(table: CanonicalTableRef, create_stmt: CreateTableStmt) -> TableMeta {
    let mut columns = Vec::with_capacity(create_stmt.columns.len());
    for col in create_stmt.columns {
        let data_type = parse_data_type(&col.data_type).unwrap_or(DataType::String);
        columns.push(ColumnMeta {
            name: col.name.value,
            data_type,
            nullable: col.nullable.unwrap_or(true),
            comment: col.comment,
            field_id: None,
        });
    }

    let is_iceberg_catalog = table
        .catalog
        .as_deref()
        .is_some_and(|c| c.to_ascii_lowercase().starts_with("iceberg"));
    let mut storage = if is_iceberg_catalog {
        StorageKind::Iceberg
    } else {
        StorageKind::DorisInternal
    };
    let mut properties = BTreeMap::new();
    let mut partition_keys = Vec::new();

    match create_stmt.storage {
        Some(StorageSpec::Doris(d)) => {
            for (k, v) in d.properties {
                properties.insert(k, v);
            }
            if let Some(pb) = d.partition_by {
                if let (Some(open), Some(close)) = (pb.find('('), pb.find(')')) {
                    if open < close {
                        for part in pb[open + 1..close].split(',') {
                            let trimmed = part.trim().trim_matches('`');
                            if !trimmed.is_empty() {
                                partition_keys.push(trimmed.to_string());
                            }
                        }
                    }
                }
            }
        }
        Some(StorageSpec::Iceberg(ice)) => {
            storage = StorageKind::Iceberg;
            for (k, v) in ice.properties {
                properties.insert(k, v);
            }
            for e in ice.partition_by {
                if let karst_syntax::ast::Expr::Ident(id) = e {
                    partition_keys.push(id.value);
                }
            }
        }
        Some(StorageSpec::HybridTiered(_)) | None => {}
    }

    TableMeta {
        table,
        storage,
        columns,
        partition_keys,
        properties,
        tags: BTreeSet::new(),
        upstream_version: None,
    }
}

/// Parse a `SHOW CREATE TABLE` / `CREATE TABLE` DDL string into canonical `TableMeta`.
pub fn parse_doris_ddl_to_table_meta(
    table: CanonicalTableRef,
    ddl: &str,
) -> Result<TableMeta, String> {
    let parsed = parse_file(ddl);
    let create_stmt = parsed
        .value
        .into_iter()
        .find_map(|item| match item {
            FileItem::Statement(Statement::CreateTable(ct)) => Some(ct),
            _ => None,
        })
        .ok_or_else(|| {
            format!(
                "failed to parse CREATE TABLE DDL for `{}`",
                table.display_fqn()
            )
        })?;

    Ok(create_table_to_table_meta(table, *create_stmt))
}

/// Ingest a DDL SQL string (supporting `${VAR}` template substitution and multiple `CREATE TABLE`
/// statements, such as `proto2type` outputs or `atlas-doris` migrations) into a `CatalogSnapshot`.
pub fn sync_catalog_from_ddl_str(
    ddl_sql: &str,
    vars: &BTreeMap<String, String>,
    default_metalake: Option<&str>,
    default_catalog: Option<&str>,
    default_schema: Option<&str>,
) -> Result<CatalogSnapshot, Vec<String>> {
    let rendered = interpolate_template_vars(ddl_sql, vars);
    let parsed = parse_file(&rendered);
    let errors: Vec<String> = parsed
        .diagnostics
        .iter()
        .filter(|d| d.severity == Severity::Error)
        .map(|d| format!("{}..{}: {}", d.span.start, d.span.end, d.message))
        .collect();
    if !errors.is_empty() {
        return Err(errors);
    }

    let ml = default_metalake.map(str::to_ascii_lowercase);
    let cat = default_catalog.map(str::to_ascii_lowercase);
    let sch = default_schema.map(str::to_ascii_lowercase);

    let mut tables = BTreeMap::new();
    for item in parsed.value {
        if let FileItem::Statement(Statement::CreateTable(ct)) = item {
            let Some(canonical) =
                CanonicalTableRef::resolve(&ct.name, ml.as_deref(), cat.as_deref(), sch.as_deref())
            else {
                continue;
            };
            let meta = create_table_to_table_meta(canonical.clone(), *ct);
            tables.insert(canonical, meta);
        }
    }

    Ok(CatalogSnapshot { tables })
}

fn collect_sql_files_sorted(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries = fs::read_dir(dir)
        .map_err(|e| format!("failed to read directory `{}`: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("failed to inspect `{}`: {e}", dir.display()))?;
        let path = entry.path();
        if path.is_dir() {
            collect_sql_files_sorted(&path, out)?;
        } else if path.extension().is_some_and(|e| e == "sql") {
            out.push(path);
        }
    }
    Ok(())
}

/// Ingest an offline directory (or single `.sql` file) of `CREATE TABLE` DDL files in lexical
/// order into a frozen `CatalogSnapshot` without connecting to a live cluster.
pub fn sync_catalog_from_ddl_dir(
    path: &Path,
    vars: &BTreeMap<String, String>,
    default_metalake: Option<&str>,
    default_catalog: Option<&str>,
    default_schema: Option<&str>,
) -> Result<CatalogSnapshot, Vec<String>> {
    let files = if path.is_file() {
        vec![path.to_path_buf()]
    } else if path.is_dir() {
        let mut collected = Vec::new();
        collect_sql_files_sorted(path, &mut collected).map_err(|e| vec![e])?;
        collected.sort();
        collected
    } else {
        return Err(vec![format!(
            "DDL path `{}` does not exist",
            path.display()
        )]);
    };

    let mut merged = BTreeMap::new();
    let mut errors = Vec::new();

    for file in files {
        let src = match fs::read_to_string(&file) {
            Ok(s) => s,
            Err(e) => {
                errors.push(format!("failed to read `{}`: {e}", file.display()));
                continue;
            }
        };
        match sync_catalog_from_ddl_str(
            &src,
            vars,
            default_metalake,
            default_catalog,
            default_schema,
        ) {
            Ok(snap) => {
                for (k, v) in snap.tables {
                    merged.insert(k, v);
                }
            }
            Err(errs) => {
                for e in errs {
                    errors.push(format!("{}: {e}", file.display()));
                }
            }
        }
    }

    if !errors.is_empty() {
        return Err(errors);
    }

    Ok(CatalogSnapshot { tables: merged })
}

/// Inspect live Doris FE schema tables and return a frozen `CatalogSnapshot`.
pub fn sync_doris_schema(
    exec: &mut dyn SqlExecutor,
    metalake: Option<&str>,
    catalog: &str,
    schema: &str,
) -> Result<CatalogSnapshot, String> {
    let show_tables_sql = if catalog.trim().is_empty() {
        format!("SHOW TABLES FROM {schema};")
    } else {
        format!("SHOW TABLES FROM {catalog}.{schema};")
    };
    let tables_res = exec.execute(&show_tables_sql)?;

    let mut tables = BTreeMap::new();
    for row in &tables_res.rows {
        let Some(tbl_name) = row
            .first()
            .and_then(|c| c.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };

        let fqn = if catalog.trim().is_empty() {
            format!("{schema}.{tbl_name}")
        } else {
            format!("{catalog}.{schema}.{tbl_name}")
        };
        let ddl_res = exec.execute(&format!("SHOW CREATE TABLE {fqn};"))?;
        let first_row = ddl_res
            .rows
            .first()
            .ok_or_else(|| format!("SHOW CREATE TABLE `{fqn}` returned no rows"))?;
        let live_ddl = first_row
            .get(1)
            .and_then(|c| c.as_deref())
            .or_else(|| first_row.first().and_then(|c| c.as_deref()))
            .ok_or_else(|| format!("SHOW CREATE TABLE `{fqn}` had empty DDL column"))?;

        let canonical = CanonicalTableRef {
            metalake: metalake.map(str::to_ascii_lowercase),
            catalog: (!catalog.trim().is_empty()).then(|| catalog.to_ascii_lowercase()),
            schema: Some(schema.to_ascii_lowercase()),
            table: tbl_name.to_ascii_lowercase(),
        };
        let meta = parse_doris_ddl_to_table_meta(canonical.clone(), live_ddl)?;
        tables.insert(canonical, meta);
    }

    Ok(CatalogSnapshot { tables })
}
