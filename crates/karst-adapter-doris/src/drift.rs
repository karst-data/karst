//! Live physical drift detector comparing desired Doris storage/schema specs against
//! `SHOW CREATE TABLE` DDL parsed via `karst-syntax`.

use std::collections::{BTreeMap, BTreeSet};

use karst_semantics::{parse_data_type, types_equivalent_for_target, ColumnMeta, StorageTarget};
use karst_syntax::ast::{
    DorisBuckets, DorisDistribution, DorisIndex, DorisStorageSpec, FileItem, Statement, StorageSpec,
};
use karst_syntax::parse_file;

use crate::executor::SqlExecutor;

const IMMUTABLE_PROPS: &[&str] = &[
    "function_column.sequence_col",
    "storage_vault_name",
    "enable_unique_key_merge_on_write",
    "colocate_with",
];

fn format_add_index_sql(table: &str, idx: &DorisIndex) -> String {
    let cols: Vec<&str> = idx.columns.iter().map(|c| c.value.as_str()).collect();
    let using_clause = idx
        .using
        .as_deref()
        .map(|u| format!(" USING {u}"))
        .unwrap_or_default();
    let props_clause = if idx.properties.is_empty() {
        String::new()
    } else {
        let pairs: Vec<String> = idx
            .properties
            .iter()
            .map(|(k, v)| format!("'{k}' = '{v}'"))
            .collect();
        format!(" PROPERTIES ({})", pairs.join(", "))
    };
    format!(
        "ALTER TABLE {table} ADD INDEX {} ({}){using_clause}{props_clause};",
        idx.name.value,
        cols.join(", ")
    )
}

fn index_props_map(props: &[(String, String)]) -> BTreeMap<String, String> {
    props
        .iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), v.clone()))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriftStatus {
    NoDrift,
    OnlineAlter(Vec<String>),
    ImmutableRebuild(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriftReport {
    pub table: String,
    pub status: DriftStatus,
    pub live_ddl: String,
}

/// Inspect `SHOW CREATE TABLE <table>` via `exec` and classify physical/schema drift.
pub fn detect_doris_drift(
    exec: &mut dyn SqlExecutor,
    table: &str,
    desired_storage: &DorisStorageSpec,
    desired_columns: &[ColumnMeta],
) -> Result<DriftReport, String> {
    let res = exec.execute(&format!("SHOW CREATE TABLE {table};"))?;
    let row = res
        .rows
        .first()
        .ok_or_else(|| format!("SHOW CREATE TABLE `{table}` returned no rows"))?;
    let live_ddl = row
        .get(1)
        .and_then(|c| c.as_deref())
        .or_else(|| row.first().and_then(|c| c.as_deref()))
        .ok_or_else(|| format!("SHOW CREATE TABLE `{table}` had empty DDL column"))?
        .to_string();

    detect_doris_drift_from_ddl(table, desired_storage, desired_columns, &live_ddl)
}

/// Compare `desired_storage` + `desired_columns` against an already fetched `SHOW CREATE TABLE` string.
pub fn detect_doris_drift_from_ddl(
    table: &str,
    desired_storage: &DorisStorageSpec,
    desired_columns: &[ColumnMeta],
    live_ddl: &str,
) -> Result<DriftReport, String> {
    let parsed = parse_file(live_ddl);
    let create_stmt = parsed
        .value
        .into_iter()
        .find_map(|item| match item {
            FileItem::Statement(Statement::CreateTable(ct)) => Some(ct),
            _ => None,
        })
        .ok_or_else(|| format!("failed to parse `CREATE TABLE` DDL for `{table}`"))?;

    let live_doris = match create_stmt.storage {
        Some(StorageSpec::Doris(d)) => d,
        None => DorisStorageSpec::default(),
        Some(_) => {
            return Ok(DriftReport {
                table: table.to_string(),
                status: DriftStatus::ImmutableRebuild(vec![
                    "live table storage engine is not Doris internal OLAP".to_string(),
                ]),
                live_ddl: live_ddl.to_string(),
            })
        }
    };

    let mut immutable_reasons = Vec::new();
    let mut online_alters = Vec::new();

    // 1. Key model immutability check
    if let Some(desired_km) = &desired_storage.key_model {
        match &live_doris.key_model {
            None => immutable_reasons.push("live table is missing expected key model".to_string()),
            Some(live_km) => {
                let desired_cols: Vec<String> = desired_km
                    .columns
                    .iter()
                    .map(|c| c.value.to_ascii_lowercase())
                    .collect();
                let live_cols: Vec<String> = live_km
                    .columns
                    .iter()
                    .map(|c| c.value.to_ascii_lowercase())
                    .collect();
                if desired_km.key_type != live_km.key_type || desired_cols != live_cols {
                    immutable_reasons.push(format!(
                        "Doris key model changed (live={:?} {:?}, desired={:?} {:?})",
                        live_km.key_type, live_cols, desired_km.key_type, desired_cols
                    ));
                }
            }
        }
    }

    // 2. Distribution / bucket immutability check
    if let Some(desired_dist) = &desired_storage.distributed_by {
        match &live_doris.distributed_by {
            None => immutable_reasons.push("live table missing DISTRIBUTED BY spec".to_string()),
            Some(live_dist) => match (desired_dist, live_dist) {
                (
                    DorisDistribution::Hash {
                        columns: d_cols,
                        buckets: d_b,
                    },
                    DorisDistribution::Hash {
                        columns: l_cols,
                        buckets: l_b,
                    },
                ) => {
                    let d_names: Vec<String> = d_cols
                        .iter()
                        .map(|c| c.value.to_ascii_lowercase())
                        .collect();
                    let l_names: Vec<String> = l_cols
                        .iter()
                        .map(|c| c.value.to_ascii_lowercase())
                        .collect();
                    if d_names != l_names {
                        immutable_reasons.push(format!(
                            "hash distribution columns changed (live={l_names:?}, desired={d_names:?})"
                        ));
                    }
                    if let (DorisBuckets::Count(dn), DorisBuckets::Count(ln)) = (d_b, l_b) {
                        if dn != ln {
                            immutable_reasons.push(format!(
                                "bucket count changed from {ln} to {dn} (immutable in Doris)"
                            ));
                        }
                    } else if let (DorisBuckets::Template(dt), DorisBuckets::Template(lt)) =
                        (d_b, l_b)
                    {
                        if dt != lt {
                            immutable_reasons.push(format!(
                                "bucket template changed from {lt} to {dt} (immutable in Doris)"
                            ));
                        }
                    }
                }
                (
                    DorisDistribution::Random { buckets: d_b },
                    DorisDistribution::Random { buckets: l_b },
                ) => {
                    if let (DorisBuckets::Count(dn), DorisBuckets::Count(ln)) = (d_b, l_b) {
                        if dn != ln {
                            immutable_reasons.push(format!(
                                "random bucket count changed from {ln} to {dn} (immutable)"
                            ));
                        }
                    } else if let (DorisBuckets::Template(dt), DorisBuckets::Template(lt)) =
                        (d_b, l_b)
                    {
                        if dt != lt {
                            immutable_reasons.push(format!(
                                "random bucket template changed from {lt} to {dt} (immutable)"
                            ));
                        }
                    }
                }
                _ => immutable_reasons
                    .push("distribution strategy changed between HASH and RANDOM".to_string()),
            },
        }
    }

    // 3. Column checks (removed / type change / online ADD COLUMN)
    if !desired_columns.is_empty() {
        let mut live_cols = BTreeMap::new();
        for c in &create_stmt.columns {
            live_cols.insert(c.name.value.to_ascii_lowercase(), c);
        }
        let desired_names: BTreeSet<String> = desired_columns
            .iter()
            .map(|c| c.name.to_ascii_lowercase())
            .collect();

        for live_name in live_cols.keys() {
            if !desired_names.contains(live_name) {
                immutable_reasons.push(format!("column `{live_name}` removed from model"));
            }
        }

        for d_col in desired_columns {
            let key = d_col.name.to_ascii_lowercase();
            match live_cols.get(&key) {
                None => {
                    if !d_col.nullable {
                        immutable_reasons.push(format!(
                            "added non-nullable column `{}` requires table rebuild or DEFAULT",
                            d_col.name
                        ));
                    } else {
                        online_alters.push(format!(
                            "ALTER TABLE {table} ADD COLUMN {} {} NULL;",
                            d_col.name,
                            d_col.data_type.display_sql()
                        ));
                    }
                }
                Some(l_col) => {
                    if let Some(live_ty) = parse_data_type(&l_col.data_type) {
                        if !types_equivalent_for_target(
                            &d_col.data_type,
                            &live_ty,
                            StorageTarget::DorisInternal,
                        ) {
                            immutable_reasons.push(format!(
                                "column `{}` type changed from {} to {}",
                                d_col.name,
                                live_ty.display_sql(),
                                d_col.data_type.display_sql()
                            ));
                        }
                    }
                }
            }
        }
    }

    let live_props: BTreeMap<String, &str> = live_doris
        .properties
        .iter()
        .map(|(k, v)| (k.to_ascii_lowercase(), v.as_str()))
        .collect();

    if let Some(d_colocate) = &desired_storage.colocate_with {
        let live_colocate = live_doris
            .colocate_with
            .as_deref()
            .or_else(|| live_props.get("colocate_with").copied());
        if live_colocate != Some(d_colocate.as_str()) {
            immutable_reasons.push(format!(
                "immutable property `colocate_with` changed (live={live_colocate:?}, desired={d_colocate:?})"
            ));
        }
    }

    for (k, v) in &desired_storage.properties {
        let k_lc = k.to_ascii_lowercase();
        if IMMUTABLE_PROPS.contains(&k_lc.as_str()) {
            let live_val = live_props.get(&k_lc).copied();
            if live_val != Some(v.as_str()) {
                immutable_reasons.push(format!(
                    "immutable property `{k}` changed (live={live_val:?}, desired={v:?})"
                ));
            }
        }
    }

    if !immutable_reasons.is_empty() {
        return Ok(DriftReport {
            table: table.to_string(),
            status: DriftStatus::ImmutableRebuild(immutable_reasons),
            live_ddl: live_ddl.to_string(),
        });
    }

    // 4. Online-alterable missing or changed indexes (including ANN/INVERTED properties)
    let live_idx_map: BTreeMap<String, &DorisIndex> = live_doris
        .indexes
        .iter()
        .map(|i| (i.name.value.to_ascii_lowercase(), i))
        .collect();
    for idx in &desired_storage.indexes {
        match live_idx_map.get(&idx.name.value.to_ascii_lowercase()) {
            None => {
                online_alters.push(format_add_index_sql(table, idx));
            }
            Some(live_idx) => {
                let d_cols: Vec<String> = idx
                    .columns
                    .iter()
                    .map(|c| c.value.to_ascii_lowercase())
                    .collect();
                let l_cols: Vec<String> = live_idx
                    .columns
                    .iter()
                    .map(|c| c.value.to_ascii_lowercase())
                    .collect();
                let d_using = idx.using.as_deref().map(str::to_ascii_uppercase);
                let l_using = live_idx.using.as_deref().map(str::to_ascii_uppercase);
                if d_cols != l_cols
                    || d_using != l_using
                    || index_props_map(&idx.properties) != index_props_map(&live_idx.properties)
                {
                    online_alters.push(format!(
                        "ALTER TABLE {table} DROP INDEX {};",
                        idx.name.value
                    ));
                    online_alters.push(format_add_index_sql(table, idx));
                }
            }
        }
    }

    // 5. Online-alterable properties
    for (k, v) in &desired_storage.properties {
        let k_lc = k.to_ascii_lowercase();
        if IMMUTABLE_PROPS.contains(&k_lc.as_str()) {
            continue;
        }
        if live_props.get(&k_lc).copied() != Some(v.as_str()) {
            online_alters.push(format!("ALTER TABLE {table} SET ('{k}' = '{v}');"));
        }
    }

    let status = if online_alters.is_empty() {
        DriftStatus::NoDrift
    } else {
        DriftStatus::OnlineAlter(online_alters)
    };

    Ok(DriftReport {
        table: table.to_string(),
        status,
        live_ddl: live_ddl.to_string(),
    })
}
