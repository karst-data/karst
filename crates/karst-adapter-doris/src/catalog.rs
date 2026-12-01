//! Live Apache Doris catalog provider inspecting `SHOW TABLES` and `SHOW CREATE TABLE`.

use std::collections::{BTreeMap, BTreeSet};

use karst_semantics::{
    parse_data_type, CanonicalTableRef, CatalogSnapshot, ColumnMeta, DataType, StorageKind,
    TableMeta,
};
use karst_syntax::ast::{FileItem, Statement, StorageSpec};
use karst_syntax::parse_file;

use crate::executor::SqlExecutor;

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

    let mut storage = StorageKind::DorisInternal;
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

    Ok(TableMeta {
        table,
        storage,
        columns,
        partition_keys,
        properties,
        tags: BTreeSet::new(),
        upstream_version: None,
    })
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
