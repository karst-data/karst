//! Offline `catalog.toml` parser for deterministic `CatalogSnapshot` loading.

use std::collections::{BTreeMap, BTreeSet};

use karst_semantics::{
    lowercase_preserving_template_vars, parse_data_type, CanonicalTableRef, CatalogSnapshot,
    ColumnMeta, SemanticRelation, StorageKind, TableMeta,
};

#[derive(Default)]
struct RawTableBlock {
    name: Option<String>,
    storage: Option<String>,
    upstream_version: Option<String>,
    comment: Option<String>,
    domain: Option<String>,
    relations: Vec<SemanticRelation>,
    tags: BTreeSet<String>,
    columns: Vec<String>,
    col_comments: BTreeMap<String, String>,
    col_tags: BTreeMap<String, BTreeSet<String>>,
    col_enums: BTreeMap<String, Vec<String>>,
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
        let key_owned = unquote(raw_key.trim());
        let key = key_owned.trim();
        let val = unquote(raw_val.trim());

        match key {
            "name" => blk.name = Some(val),
            "storage" => blk.storage = Some(val),
            "upstream_version" => blk.upstream_version = Some(val),
            "comment" => blk.comment = Some(val),
            "domain" => blk.domain = Some(val),
            "relations" => {
                for item in val.split(';').map(str::trim).filter(|s| !s.is_empty()) {
                    if let Some(rel) = SemanticRelation::parse(item) {
                        blk.relations.push(rel);
                    }
                }
            }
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
            _ if key.starts_with("col_comment.") => {
                let col = key["col_comment.".len()..].trim().to_ascii_lowercase();
                if !col.is_empty() && !val.trim().is_empty() {
                    blk.col_comments.insert(col, val);
                }
            }
            _ if key.starts_with("col_tags.") => {
                let col = key["col_tags.".len()..].trim().to_ascii_lowercase();
                if !col.is_empty() {
                    let set: BTreeSet<String> = val
                        .split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect();
                    if !set.is_empty() {
                        blk.col_tags.insert(col, set);
                    }
                }
            }
            _ if key.starts_with("col_enums.") => {
                let col = key["col_enums.".len()..].trim().to_ascii_lowercase();
                if !col.is_empty() {
                    let vals: Vec<String> = val
                        .split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect();
                    if !vals.is_empty() {
                        blk.col_enums.insert(col, vals);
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
            "jdbc" | "postgres" | "postgresql" => StorageKind::Jdbc,
            other => return Err(format!("catalog.toml: unknown storage `{other}`")),
        };

        let mut columns = Vec::with_capacity(blk.columns.len());
        for col_spec in &blk.columns {
            let mut c = parse_column_spec(col_spec)?;
            if let Some(comm) = blk.col_comments.get(&c.name.to_ascii_lowercase()) {
                c.comment = Some(comm.clone());
            }
            columns.push(c);
        }

        let mut meta = TableMeta {
            table: table.clone(),
            storage,
            columns,
            partition_keys: Vec::new(),
            properties: BTreeMap::new(),
            tags: blk.tags,
            upstream_version: blk.upstream_version,
        };
        if let Some(comm) = blk.comment {
            meta.set_comment(comm);
        }
        if let Some(dom) = blk.domain {
            meta.set_domain(dom);
        }
        if !blk.relations.is_empty() {
            meta.set_relations(&blk.relations);
        }
        for (col, tset) in &blk.col_tags {
            meta.set_column_tags(col, tset);
        }
        for (col, evals) in &blk.col_enums {
            meta.set_column_enum_values(col, evals);
        }

        tables.insert(table, meta);
    }

    Ok(CatalogSnapshot { tables })
}

/// Render a `CatalogSnapshot` into deterministic `catalog.toml` format.
#[must_use]
pub fn render_catalog_toml(snapshot: &CatalogSnapshot) -> String {
    use std::fmt::Write;

    let mut out = String::new();
    for (idx, meta) in snapshot.tables.values().enumerate() {
        if idx > 0 {
            out.push('\n');
        }
        out.push_str("[[table]]\n");
        let _ = writeln!(out, "name = \"{}\"", meta.table.display_fqn());
        let storage_str = match meta.storage {
            StorageKind::Iceberg => "iceberg",
            StorageKind::DorisInternal => "doris_internal",
            StorageKind::Hive => "hive",
            StorageKind::Paimon => "paimon",
            StorageKind::Jdbc => "jdbc",
        };
        let _ = writeln!(out, "storage = \"{storage_str}\"");
        if let Some(ver) = &meta.upstream_version {
            let _ = writeln!(out, "upstream_version = \"{}\"", escape_toml_str(ver));
        }
        if let Some(comm) = meta.comment() {
            let _ = writeln!(out, "comment = \"{}\"", escape_toml_str(comm));
        }
        if let Some(dom) = meta.domain() {
            let _ = writeln!(out, "domain = \"{}\"", escape_toml_str(dom));
        }
        let rels = meta.relations();
        if !rels.is_empty() {
            let encoded: Vec<String> = rels.iter().map(SemanticRelation::encode).collect();
            let _ = writeln!(
                out,
                "relations = \"{}\"",
                escape_toml_str(&encoded.join("; "))
            );
        }
        if !meta.tags.is_empty() {
            let tags: Vec<&str> = meta.tags.iter().map(String::as_str).collect();
            let _ = writeln!(out, "tags = \"{}\"", escape_toml_str(&tags.join(", ")));
        }
        let cols: Vec<String> = meta
            .columns
            .iter()
            .map(|c| {
                let null_flag = if c.nullable { "null" } else { "not_null" };
                format!("{}:{}:{null_flag}", c.name, c.data_type.display_sql())
            })
            .collect();
        let _ = writeln!(out, "columns = \"{}\"", cols.join(", "));
        for col in &meta.columns {
            if let Some(comm) = col
                .comment
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let _ = writeln!(
                    out,
                    "col_comment.{} = \"{}\"",
                    col.name,
                    escape_toml_str(comm)
                );
            }
            let ctags = meta.column_tags(&col.name);
            if !ctags.is_empty() {
                let joined: Vec<&str> = ctags.iter().map(String::as_str).collect();
                let _ = writeln!(
                    out,
                    "col_tags.{} = \"{}\"",
                    col.name,
                    escape_toml_str(&joined.join(", "))
                );
            }
            let cenums = meta.column_enum_values(&col.name);
            if !cenums.is_empty() {
                let _ = writeln!(
                    out,
                    "col_enums.{} = \"{}\"",
                    col.name,
                    escape_toml_str(&cenums.join(", "))
                );
            }
        }
    }
    out
}

fn parse_canonical_name(raw: &str) -> Result<CanonicalTableRef, String> {
    let parts: Vec<String> = raw
        .split('.')
        .map(|p| lowercase_preserving_template_vars(p.trim()))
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
        if in_double && bytes[i] == b'\\' {
            i += 2;
            continue;
        }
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

fn escape_toml_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            other => out.push(other),
        }
    }
    out
}

fn unquote(s: &str) -> String {
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        let inner = &s[1..s.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some('"') => out.push('"'),
                    Some('\\') => out.push('\\'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(ch);
            }
        }
        out
    } else if s.len() >= 2 && s.starts_with('\'') && s.ends_with('\'') {
        s[1..s.len() - 1].to_string()
    } else {
        s.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use karst_semantics::{DataType, TimestampTz};

    #[test]
    fn render_and_parse_catalog_toml_round_trip() {
        let mut snap = CatalogSnapshot::default();
        let t = CanonicalTableRef {
            metalake: Some("prod_lake".to_string()),
            catalog: Some("lakehouse".to_string()),
            schema: Some("bronze".to_string()),
            table: "raw_orders".to_string(),
        };
        let mut tags = BTreeSet::new();
        tags.insert("tier:bronze".to_string());
        tags.insert("pii".to_string());
        snap.tables.insert(
            t.clone(),
            TableMeta {
                table: t.clone(),
                storage: StorageKind::Iceberg,
                columns: vec![
                    ColumnMeta {
                        name: "order_id".to_string(),
                        data_type: DataType::String,
                        nullable: false,
                        comment: None,
                        field_id: Some(1),
                    },
                    ColumnMeta {
                        name: "amount".to_string(),
                        data_type: DataType::Decimal {
                            precision: 18,
                            scale: 2,
                        },
                        nullable: true,
                        comment: None,
                        field_id: Some(2),
                    },
                    ColumnMeta {
                        name: "created_at".to_string(),
                        data_type: DataType::Timestamp {
                            precision: 6,
                            tz: TimestampTz::Utc,
                        },
                        nullable: false,
                        comment: None,
                        field_id: Some(3),
                    },
                ],
                partition_keys: Vec::new(),
                properties: BTreeMap::new(),
                tags,
                upstream_version: Some("9007199254740993".to_string()),
            },
        );

        let rendered = render_catalog_toml(&snap);
        let parsed = parse_catalog_toml(&rendered).expect("rendered catalog.toml must parse");
        let got = parsed
            .tables
            .get(&t)
            .expect("table present after round-trip");
        assert_eq!(got.storage, StorageKind::Iceberg);
        assert_eq!(got.upstream_version.as_deref(), Some("9007199254740993"));
        assert!(got.tags.contains("pii"));
        assert!(got.tags.contains("tier:bronze"));
        assert_eq!(got.columns.len(), 3);
        assert_eq!(got.columns[0].name, "order_id");
        assert!(!got.columns[0].nullable);
        assert_eq!(
            got.columns[1].data_type,
            DataType::Decimal {
                precision: 18,
                scale: 2
            }
        );
        assert!(got.columns[1].nullable);
        assert_eq!(
            got.columns[2].data_type,
            DataType::Timestamp {
                precision: 6,
                tz: TimestampTz::Utc
            }
        );
    }
}
