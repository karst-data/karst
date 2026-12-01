//! Offline `catalog.toml` parser for deterministic `CatalogSnapshot` loading.

use std::collections::{BTreeMap, BTreeSet};

use karst_semantics::{
    parse_data_type, CanonicalTableRef, CatalogSnapshot, ColumnMeta, StorageKind, TableMeta,
};

#[derive(Default)]
struct RawTableBlock {
    name: Option<String>,
    storage: Option<String>,
    upstream_version: Option<String>,
    tags: BTreeSet<String>,
    columns: Vec<String>,
}

/// Parse an offline `catalog.toml` file containing `[[table]]` definitions.
pub fn parse_catalog_toml(source: &str) -> Result<CatalogSnapshot, String> {
    let mut blocks: Vec<RawTableBlock> = Vec::new();
    let mut current: Option<RawTableBlock> = None;

    for (line_idx, raw_line) in source.lines().enumerate() {
        let line = strip_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line == "[[table]]" {
            if let Some(blk) = current.take() {
                blocks.push(blk);
            }
            current = Some(RawTableBlock::default());
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            return Err(format!(
                "catalog.toml line {}: unsupported section `{line}`; expected `[[table]]`",
                line_idx + 1
            ));
        }

        let Some(blk) = current.as_mut() else {
            return Err(format!(
                "catalog.toml line {}: key/value outside `[[table]]`",
                line_idx + 1
            ));
        };
        let Some((raw_key, raw_val)) = line.split_once('=') else {
            return Err(format!(
                "catalog.toml line {}: expected `key = value`",
                line_idx + 1
            ));
        };
        let key = raw_key.trim();
        let val = unquote(raw_val.trim());

        match key {
            "name" => blk.name = Some(val),
            "storage" => blk.storage = Some(val),
            "upstream_version" => blk.upstream_version = Some(val),
            "tags" => {
                for tag in val.split(',').map(str::trim).filter(|t| !t.is_empty()) {
                    blk.tags.insert(tag.to_string());
                }
            }
            "columns" => {
                for spec in split_outside_delims(&val) {
                    if !spec.is_empty() {
                        blk.columns.push(spec);
                    }
                }
            }
            _ => {}
        }
    }

    if let Some(blk) = current.take() {
        blocks.push(blk);
    }

    let mut tables = BTreeMap::new();
    for blk in blocks {
        let raw_name = blk
            .name
            .ok_or_else(|| "catalog.toml: `[[table]]` is missing `name`".to_string())?;
        let table = parse_canonical_name(&raw_name)?;
        let storage = match blk
            .storage
            .as_deref()
            .unwrap_or("iceberg")
            .to_ascii_lowercase()
            .as_str()
        {
            "iceberg" => StorageKind::Iceberg,
            "doris" | "doris_internal" => StorageKind::DorisInternal,
            "hive" => StorageKind::Hive,
            "paimon" => StorageKind::Paimon,
            other => return Err(format!("catalog.toml: unknown storage `{other}`")),
        };

        let mut columns = Vec::with_capacity(blk.columns.len());
        for col_spec in &blk.columns {
            columns.push(parse_column_spec(col_spec)?);
        }

        tables.insert(
            table.clone(),
            TableMeta {
                table,
                storage,
                columns,
                partition_keys: Vec::new(),
                properties: BTreeMap::new(),
                tags: blk.tags,
                upstream_version: blk.upstream_version,
            },
        );
    }

    Ok(CatalogSnapshot { tables })
}

fn parse_canonical_name(raw: &str) -> Result<CanonicalTableRef, String> {
    let parts: Vec<String> = raw
        .split('.')
        .map(|p| p.trim().to_ascii_lowercase())
        .collect();
    match parts.as_slice() {
        [t] => Ok(CanonicalTableRef {
            metalake: None,
            catalog: None,
            schema: None,
            table: t.clone(),
        }),
        [s, t] => Ok(CanonicalTableRef {
            metalake: None,
            catalog: None,
            schema: Some(s.clone()),
            table: t.clone(),
        }),
        [c, s, t] => Ok(CanonicalTableRef {
            metalake: None,
            catalog: Some(c.clone()),
            schema: Some(s.clone()),
            table: t.clone(),
        }),
        [m, c, s, t] => Ok(CanonicalTableRef {
            metalake: Some(m.clone()),
            catalog: Some(c.clone()),
            schema: Some(s.clone()),
            table: t.clone(),
        }),
        _ => Err(format!("catalog.toml: invalid table name `{raw}`")),
    }
}

fn parse_column_spec(spec: &str) -> Result<ColumnMeta, String> {
    let mut parts = spec.split(':').map(str::trim);
    let name = parts
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("catalog.toml: invalid column spec `{spec}`"))?
        .to_string();
    let ty_str = parts
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("catalog.toml: column `{name}` missing type"))?;
    let data_type = parse_data_type(ty_str)
        .ok_or_else(|| format!("catalog.toml: unrecognized type `{ty_str}` for `{name}`"))?;
    let nullable = match parts.next() {
        Some(flag) if flag.eq_ignore_ascii_case("not_null") => false,
        Some(flag) if flag.eq_ignore_ascii_case("null") => true,
        None | Some("") => true,
        Some(other) => {
            return Err(format!(
                "catalog.toml: unknown nullability flag `{other}` on `{name}`"
            ))
        }
    };

    Ok(ColumnMeta {
        name,
        data_type,
        nullable,
        comment: None,
        field_id: None,
    })
}

fn split_outside_delims(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut paren = 0usize;
    let mut angle = 0usize;
    let mut start = 0usize;

    for (idx, ch) in s.char_indices() {
        match ch {
            '(' => paren += 1,
            ')' => paren = paren.saturating_sub(1),
            '<' => angle += 1,
            '>' => angle = angle.saturating_sub(1),
            ',' if paren == 0 && angle == 0 => {
                out.push(s[start..idx].trim().to_string());
                start = idx + 1;
            }
            _ => {}
        }
    }
    let tail = s[start..].trim();
    if !tail.is_empty() {
        out.push(tail.to_string());
    }
    out
}

fn strip_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' if !in_single => in_double = !in_double,
            b'\'' if !in_double => in_single = !in_single,
            b'#' if !in_single && !in_double => return &line[..i],
            _ => {}
        }
        i += 1;
    }
    line
}

fn unquote(s: &str) -> String {
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        s[1..s.len() - 1].to_string()
    } else {
        s.to_string()
    }
}
