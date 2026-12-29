//! Live and offline Apache Doris / Iceberg catalog provider inspecting
//! `SHOW TABLES` / `SHOW CREATE TABLE` or `proto2type` / `atlas-doris` DDL directories.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use karst_core::{MigrationProvenance, TableMigrationProvenance};
use karst_semantics::{
    lowercase_preserving_template_vars, parse_data_type, CanonicalTableRef, CatalogSnapshot,
    ColumnMeta, DataType, StorageKind, TableMeta,
};
use karst_syntax::ast::{
    ColumnDef, CreateTableStmt, FileItem, Ident, Statement, StorageSpec, TableRef,
};
use karst_syntax::{interpolate_template_vars, parse_file, Severity, Span};

use crate::executor::SqlExecutor;

/// Options controlling offline DDL catalog ingestion (`catalog-sync --ddl-dir`).
#[derive(Debug, Clone, Default)]
pub struct DdlCatalogSyncOptions {
    pub default_metalake: Option<String>,
    pub default_catalog: Option<String>,
    pub default_schema: Option<String>,
    pub iceberg_catalogs: BTreeSet<String>,
}

fn is_iceberg_property_key(key: &str) -> bool {
    let lc = key.to_ascii_lowercase();
    lc.starts_with("write.")
        || lc.starts_with("iceberg.")
        || lc == "compression_codec"
        || lc == "format-version"
}

fn column_def_to_meta(col: ColumnDef) -> ColumnMeta {
    ColumnMeta {
        name: col.name.value,
        data_type: parse_data_type(&col.data_type).unwrap_or(DataType::String),
        nullable: col.nullable.unwrap_or(true),
        comment: col.comment,
        field_id: None,
    }
}

fn create_table_to_table_meta(
    table: CanonicalTableRef,
    create_stmt: CreateTableStmt,
    iceberg_catalogs: &BTreeSet<String>,
) -> TableMeta {
    let columns = create_stmt
        .columns
        .into_iter()
        .map(column_def_to_meta)
        .collect();

    let catalog_lc = table.catalog.as_deref().map(str::to_ascii_lowercase);
    let catalog_is_iceberg = catalog_lc
        .as_deref()
        .is_some_and(|c| c.starts_with("iceberg") || iceberg_catalogs.contains(c));
    let catalog_is_external = catalog_lc.as_deref().is_some_and(|c| c != "internal");

    let mut storage = match &create_stmt.storage {
        Some(StorageSpec::Iceberg(_)) => StorageKind::Iceberg,
        Some(StorageSpec::Doris(d)) => {
            let no_olap_clauses =
                d.key_model.is_none() && d.distributed_by.is_none() && d.indexes.is_empty();
            let has_iceberg_prop = d.properties.iter().any(|(k, _)| is_iceberg_property_key(k));
            if catalog_is_iceberg || (no_olap_clauses && (catalog_is_external || has_iceberg_prop))
            {
                StorageKind::Iceberg
            } else {
                StorageKind::DorisInternal
            }
        }
        Some(StorageSpec::HybridTiered(_)) => StorageKind::DorisInternal,
        None => {
            if catalog_is_iceberg || catalog_is_external {
                StorageKind::Iceberg
            } else {
                StorageKind::DorisInternal
            }
        }
    };
    let mut properties = BTreeMap::new();
    let mut partition_keys = Vec::new();

    match create_stmt.storage {
        Some(StorageSpec::Doris(d)) => {
            if let Some(km) = d.key_model {
                if km.key_type == karst_syntax::ast::DorisKeyType::Unique && !km.columns.is_empty()
                {
                    let ordered: Vec<String> = km
                        .columns
                        .iter()
                        .map(|c| c.value.trim().trim_matches('`').to_ascii_lowercase())
                        .filter(|s| !s.is_empty())
                        .collect();
                    if !ordered.is_empty() {
                        properties.insert("unique_key_columns".to_string(), ordered.join(","));
                    }
                }
            }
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

    Ok(create_table_to_table_meta(
        table,
        *create_stmt,
        &BTreeSet::new(),
    ))
}

struct TableResolveScope<'a> {
    metalake: Option<&'a str>,
    catalog: Option<&'a str>,
    schema: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AlterColPos {
    End,
    First,
    After(String),
}

fn strip_leading_sql_comments_and_ws(mut s: &str) -> &str {
    loop {
        s = s.trim_start();
        if let Some(after_dash) = s.strip_prefix("--") {
            s = match after_dash.find('\n') {
                Some(nl) => &after_dash[nl + 1..],
                None => "",
            };
        } else if let Some(after_open) = s.strip_prefix("/*") {
            s = match after_open.find("*/") {
                Some(end) => &after_open[end + 2..],
                None => "",
            };
        } else {
            return s;
        }
    }
}

fn starts_with_keyword_ci<'a>(s: &'a str, kw: &str) -> Option<&'a str> {
    let s = strip_leading_sql_comments_and_ws(s);
    if s.len() < kw.len() || !s.is_char_boundary(kw.len()) {
        return None;
    }
    let (head, tail) = s.split_at(kw.len());
    if !head.eq_ignore_ascii_case(kw) {
        return None;
    }
    match tail.chars().next() {
        None => Some(""),
        Some(c) if c.is_ascii_whitespace() || matches!(c, '(' | ';' | '`') => {
            Some(strip_leading_sql_comments_and_ws(tail))
        }
        Some(_) => None,
    }
}

fn parse_sql_ident(s: &str) -> Option<(String, &str)> {
    let s = strip_leading_sql_comments_and_ws(s);
    if let Some(rest) = s.strip_prefix('`') {
        let mut ident = String::new();
        let mut chars = rest.char_indices().peekable();
        while let Some((idx, ch)) = chars.next() {
            if ch == '`' {
                if let Some((_, '`')) = chars.peek().copied() {
                    ident.push('`');
                    chars.next();
                    continue;
                }
                return (!ident.is_empty()).then(|| (ident, &rest[idx + 1..]));
            }
            ident.push(ch);
        }
        return None;
    }

    let bytes = s.as_bytes();
    let mut end = 0usize;
    while end < bytes.len() {
        if bytes[end] == b'$' && bytes.get(end + 1) == Some(&b'{') {
            if let Some(first) = bytes.get(end + 2).copied() {
                if first.is_ascii_alphabetic() || first == b'_' {
                    let mut j = end + 3;
                    while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_')
                    {
                        j += 1;
                    }
                    if bytes.get(j) == Some(&b'}') {
                        end = j + 1;
                        continue;
                    }
                }
            }
        }
        if bytes[end].is_ascii_alphanumeric() || matches!(bytes[end], b'_' | b'$') {
            end += 1;
        } else {
            break;
        }
    }
    if end == 0 {
        return None;
    }
    Some((s[..end].to_string(), &s[end..]))
}

fn parse_sql_string_literal(s: &str) -> Option<(String, &str)> {
    let s = strip_leading_sql_comments_and_ws(s);
    let mut chars = s.char_indices().peekable();
    let (_, quote) = chars.next()?;
    if quote != '\'' && quote != '"' {
        return None;
    }
    let mut out = String::new();
    while let Some((idx, ch)) = chars.next() {
        if ch == '\\' {
            if let Some((_, esc)) = chars.next() {
                match esc {
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    '\\' => out.push('\\'),
                    '\'' => out.push('\''),
                    '"' => out.push('"'),
                    other => {
                        out.push('\\');
                        out.push(other);
                    }
                }
                continue;
            }
            return None;
        }
        if ch == quote {
            if let Some(&(_, next)) = chars.peek() {
                if next == quote {
                    chars.next();
                    out.push(quote);
                    continue;
                }
            }
            return Some((out, &s[idx + quote.len_utf8()..]));
        }
        out.push(ch);
    }
    None
}

fn unquote_ident_token(tok: &str) -> Option<String> {
    parse_sql_ident(tok).and_then(|(ident, rem)| rem.trim().is_empty().then_some(ident))
}

fn parse_qualified_table_name<'a>(
    mut s: &'a str,
    scope: &TableResolveScope<'_>,
) -> Option<(CanonicalTableRef, &'a str)> {
    let mut parts = Vec::with_capacity(4);
    let (first, mut rest) = parse_sql_ident(s)?;
    parts.push(Ident::new(first, false, Span::default()));
    s = rest;
    for _ in 0..3 {
        let trimmed = strip_leading_sql_comments_and_ws(s);
        let Some(after_dot) = trimmed.strip_prefix('.') else {
            break;
        };
        let (part, next_rest) = parse_sql_ident(after_dot)?;
        parts.push(Ident::new(part, false, Span::default()));
        rest = next_rest;
        s = rest;
    }
    let tref = TableRef {
        parts,
        span: Span::default(),
    };
    let canonical = CanonicalTableRef::resolve(&tref, scope.metalake, scope.catalog, scope.schema)?;
    Some((canonical, strip_leading_sql_comments_and_ws(s)))
}

fn advance_quoted_or_comment(bytes: &[u8], i: usize) -> Option<usize> {
    match bytes[i] {
        b'\'' | b'"' => {
            let quote = bytes[i];
            let mut j = i + 1;
            while j < bytes.len() {
                if bytes[j] == b'\\' && j + 1 < bytes.len() {
                    j += 2;
                    continue;
                }
                if bytes[j] == quote {
                    if j + 1 < bytes.len() && bytes[j + 1] == quote {
                        j += 2;
                        continue;
                    }
                    return Some(j + 1);
                }
                j += 1;
            }
            Some(bytes.len())
        }
        b'`' => {
            let mut j = i + 1;
            while j < bytes.len() {
                if bytes[j] == b'`' {
                    if j + 1 < bytes.len() && bytes[j + 1] == b'`' {
                        j += 2;
                        continue;
                    }
                    return Some(j + 1);
                }
                j += 1;
            }
            Some(bytes.len())
        }
        b'-' if i + 1 < bytes.len() && bytes[i + 1] == b'-' => {
            let mut j = i + 2;
            while j < bytes.len() && bytes[j] != b'\n' {
                j += 1;
            }
            Some(j)
        }
        b'/' if i + 1 < bytes.len() && bytes[i + 1] == b'*' => {
            let mut j = i + 2;
            while j + 1 < bytes.len() {
                if bytes[j] == b'*' && bytes[j + 1] == b'/' {
                    return Some(j + 2);
                }
                j += 1;
            }
            Some(bytes.len())
        }
        _ => None,
    }
}

fn split_alter_actions(actions: &str) -> Vec<&str> {
    let bytes = actions.as_bytes();
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut paren_depth = 0usize;
    let mut angle_depth = 0usize;
    let mut i = 0usize;

    while i < bytes.len() {
        if let Some(next_i) = advance_quoted_or_comment(bytes, i) {
            i = next_i;
            continue;
        }
        match bytes[i] {
            b'(' => paren_depth += 1,
            b')' => paren_depth = paren_depth.saturating_sub(1),
            b'<' => angle_depth += 1,
            b'>' => angle_depth = angle_depth.saturating_sub(1),
            b',' if paren_depth == 0 && angle_depth == 0 => {
                let after = strip_leading_sql_comments_and_ws(&actions[i + 1..]);
                let is_action_start = ["ADD", "DROP", "MODIFY", "RENAME", "ENABLE", "SET"]
                    .iter()
                    .any(|kw| starts_with_keyword_ci(after, kw).is_some());
                if is_action_start {
                    let seg = strip_leading_sql_comments_and_ws(&actions[start..i]).trim_end();
                    if !seg.is_empty() {
                        out.push(seg);
                    }
                    start = i + 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    let tail = strip_leading_sql_comments_and_ws(&actions[start..]).trim_end();
    if !tail.is_empty() {
        out.push(tail);
    }
    out
}

fn split_top_level_tokens(s: &str) -> Vec<(usize, usize, &str, bool)> {
    let bytes = s.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0usize;

    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        if let Some(next_i) = advance_quoted_or_comment(bytes, i) {
            let tok = &s[i..next_i];
            let is_comment = tok.starts_with("--") || tok.starts_with("/*");
            if !is_comment {
                tokens.push((i, next_i, tok, false));
            }
            i = next_i;
            continue;
        }

        let tok_start = i;
        let mut paren_depth = 0usize;
        let mut angle_depth = 0usize;
        let mut bare_word = true;
        while i < bytes.len() {
            if bytes[i] == b'$' && bytes.get(i + 1) == Some(&b'{') {
                if let Some(first) = bytes.get(i + 2).copied() {
                    if first.is_ascii_alphabetic() || first == b'_' {
                        let mut j = i + 3;
                        while j < bytes.len()
                            && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_')
                        {
                            j += 1;
                        }
                        if bytes.get(j) == Some(&b'}') {
                            bare_word = false;
                            i = j + 1;
                            continue;
                        }
                    }
                }
            }
            if let Some(next_i) = advance_quoted_or_comment(bytes, i) {
                bare_word = false;
                i = next_i;
                continue;
            }
            match bytes[i] {
                b'(' => {
                    bare_word = false;
                    paren_depth += 1;
                }
                b')' => {
                    bare_word = false;
                    paren_depth = paren_depth.saturating_sub(1);
                }
                b'<' => {
                    bare_word = false;
                    angle_depth += 1;
                }
                b'>' => {
                    bare_word = false;
                    angle_depth = angle_depth.saturating_sub(1);
                }
                c if c.is_ascii_whitespace() && paren_depth == 0 && angle_depth == 0 => break,
                c if !c.is_ascii_alphanumeric() && !matches!(c, b'_' | b'$') => {
                    bare_word = false;
                }
                _ => {}
            }
            i += 1;
        }
        tokens.push((tok_start, i, &s[tok_start..i], bare_word));
    }

    tokens
}

fn strip_trailing_alter_clauses(action: &str) -> (&str, AlterColPos) {
    let tokens = split_top_level_tokens(action);
    let mut end = tokens.len();

    if end >= 4 && tokens[end - 2].3 {
        let kw = tokens[end - 2].2;
        if (kw.eq_ignore_ascii_case("TO") || kw.eq_ignore_ascii_case("FROM"))
            && unquote_ident_token(tokens[end - 1].2).is_some()
        {
            end -= 2;
        }
    }

    let mut pos = AlterColPos::End;
    if end >= 4
        && tokens[end - 2].3
        && tokens[end - 2].2.eq_ignore_ascii_case("AFTER")
        && unquote_ident_token(tokens[end - 1].2).is_some()
    {
        if let Some(after_col) = unquote_ident_token(tokens[end - 1].2) {
            pos = AlterColPos::After(after_col);
            end -= 2;
        }
    } else if end >= 3 && tokens[end - 1].3 && tokens[end - 1].2.eq_ignore_ascii_case("FIRST") {
        pos = AlterColPos::First;
        end -= 1;
    }

    let cutoff = end.checked_sub(1).map_or(0, |idx| tokens[idx].1);
    (action[..cutoff].trim(), pos)
}

fn extract_paren_body(s: &str) -> Option<&str> {
    let trimmed = strip_leading_sql_comments_and_ws(s);
    if !trimmed.starts_with('(') {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let mut depth = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if let Some(next_i) = advance_quoted_or_comment(bytes, i) {
            i = next_i;
            continue;
        }
        match bytes[i] {
            b'(' => depth += 1,
            b')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(&trimmed[1..i]);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn parse_alter_column_defs(cols_sql: &str) -> Vec<ColumnMeta> {
    let trimmed = cols_sql.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let synthetic = format!("CREATE TABLE __karst_alter_tmp ({trimmed});");
    let parsed = parse_file(&synthetic);
    let has_err = parsed
        .diagnostics
        .iter()
        .any(|d| d.severity == Severity::Error);
    if has_err {
        return Vec::new();
    }
    parsed
        .value
        .into_iter()
        .find_map(|item| match item {
            FileItem::Statement(Statement::CreateTable(ct)) => {
                Some(ct.columns.into_iter().map(column_def_to_meta).collect())
            }
            _ => None,
        })
        .unwrap_or_default()
}

fn insert_column_at(columns: &mut Vec<ColumnMeta>, col: ColumnMeta, pos: &AlterColPos) {
    match pos {
        AlterColPos::End => columns.push(col),
        AlterColPos::First => columns.insert(0, col),
        AlterColPos::After(prev_name) => {
            if let Some(idx) = columns
                .iter()
                .position(|c| c.name.eq_ignore_ascii_case(prev_name))
            {
                columns.insert(idx + 1, col);
            } else {
                columns.push(col);
            }
        }
    }
}

fn strip_optional_if_not_exists(s: &str) -> &str {
    starts_with_keyword_ci(s, "IF")
        .and_then(|r| starts_with_keyword_ci(r, "NOT"))
        .and_then(|r| starts_with_keyword_ci(r, "EXISTS"))
        .unwrap_or_else(|| strip_leading_sql_comments_and_ws(s))
}

fn strip_optional_if_exists(s: &str) -> &str {
    starts_with_keyword_ci(s, "IF")
        .and_then(|r| starts_with_keyword_ci(r, "EXISTS"))
        .unwrap_or_else(|| strip_leading_sql_comments_and_ws(s))
}

struct MigrationTracker<'a> {
    chain: &'a str,
    version: &'a str,
    provenance: &'a mut MigrationProvenance,
}

fn apply_alter_action(
    table: &mut TableMeta,
    canonical: &CanonicalTableRef,
    action: &str,
    mut tracker: Option<&mut MigrationTracker<'_>>,
) {
    if let Some(after_add) = starts_with_keyword_ci(action, "ADD") {
        if let Some(after_cols) = starts_with_keyword_ci(after_add, "COLUMNS") {
            let body_src = strip_optional_if_not_exists(after_cols);
            if let Some(inner) = extract_paren_body(body_src) {
                for col in parse_alter_column_defs(inner) {
                    if !table
                        .columns
                        .iter()
                        .any(|c| c.name.eq_ignore_ascii_case(&col.name))
                    {
                        if let Some(t) = tracker.as_deref_mut() {
                            if let Some(prov) = t.provenance.tables.get_mut(canonical) {
                                prov.column_versions
                                    .insert(col.name.to_ascii_lowercase(), t.version.to_string());
                            }
                        }
                        table.columns.push(col);
                    }
                }
            }
            return;
        }
        if let Some(after_col) = starts_with_keyword_ci(after_add, "COLUMN") {
            let col_src = strip_optional_if_not_exists(after_col);
            let (col_def_sql, pos) = strip_trailing_alter_clauses(col_src);
            if let Some(col) = parse_alter_column_defs(col_def_sql).into_iter().next() {
                if !table
                    .columns
                    .iter()
                    .any(|c| c.name.eq_ignore_ascii_case(&col.name))
                {
                    if let Some(t) = tracker.as_deref_mut() {
                        if let Some(prov) = t.provenance.tables.get_mut(canonical) {
                            prov.column_versions
                                .insert(col.name.to_ascii_lowercase(), t.version.to_string());
                        }
                    }
                    insert_column_at(&mut table.columns, col, &pos);
                }
            }
            return;
        }
        return;
    }

    if let Some(after_drop) = starts_with_keyword_ci(action, "DROP") {
        if let Some(after_col) = starts_with_keyword_ci(after_drop, "COLUMN") {
            let name_src = strip_optional_if_exists(after_col);
            if let Some((col_name, _)) = parse_sql_ident(name_src) {
                table
                    .columns
                    .retain(|c| !c.name.eq_ignore_ascii_case(&col_name));
                if let Some(t) = tracker {
                    if let Some(prov) = t.provenance.tables.get_mut(canonical) {
                        prov.column_versions.remove(&col_name.to_ascii_lowercase());
                    }
                }
            }
        }
        return;
    }

    if let Some(after_modify) = starts_with_keyword_ci(action, "MODIFY") {
        if let Some(after_comment) = starts_with_keyword_ci(after_modify, "COMMENT") {
            if let Some((comment, _)) = parse_sql_string_literal(after_comment) {
                table.set_comment(comment);
            }
            return;
        }
        if let Some(after_col) = starts_with_keyword_ci(after_modify, "COLUMN") {
            if let Some((col_name, after_col_name)) = parse_sql_ident(after_col) {
                if let Some(after_comment) = starts_with_keyword_ci(after_col_name, "COMMENT") {
                    if let Some((comment, _)) = parse_sql_string_literal(after_comment) {
                        if let Some(col) = table
                            .columns
                            .iter_mut()
                            .find(|c| c.name.eq_ignore_ascii_case(&col_name))
                        {
                            col.comment = if comment.is_empty() {
                                None
                            } else {
                                Some(comment)
                            };
                        }
                    }
                    return;
                }
            }
            let (col_def_sql, pos) = strip_trailing_alter_clauses(after_col);
            if let Some(updated) = parse_alter_column_defs(col_def_sql).into_iter().next() {
                if let Some(idx) = table
                    .columns
                    .iter()
                    .position(|c| c.name.eq_ignore_ascii_case(&updated.name))
                {
                    if let Some(t) = tracker.as_deref_mut() {
                        if let Some(prov) = t.provenance.tables.get_mut(canonical) {
                            prov.column_versions
                                .insert(updated.name.to_ascii_lowercase(), t.version.to_string());
                        }
                    }
                    let mut existing = table.columns.remove(idx);
                    existing.data_type = updated.data_type;
                    existing.nullable = updated.nullable;
                    existing.comment = updated.comment;
                    match pos {
                        AlterColPos::End => table.columns.insert(idx, existing),
                        AlterColPos::First | AlterColPos::After(_) => {
                            insert_column_at(&mut table.columns, existing, &pos);
                        }
                    }
                }
            }
        }
        return;
    }

    if let Some(after_rename) = starts_with_keyword_ci(action, "RENAME") {
        if let Some(after_col) = starts_with_keyword_ci(after_rename, "COLUMN") {
            let Some((old_name, after_old)) = parse_sql_ident(after_col) else {
                return;
            };
            let new_src = starts_with_keyword_ci(after_old, "TO").unwrap_or(after_old);
            let Some((new_name, _)) = parse_sql_ident(new_src) else {
                return;
            };
            if let Some(col) = table
                .columns
                .iter_mut()
                .find(|c| c.name.eq_ignore_ascii_case(&old_name))
            {
                if let Some(t) = tracker {
                    if let Some(prov) = t.provenance.tables.get_mut(canonical) {
                        prov.column_versions.remove(&old_name.to_ascii_lowercase());
                        prov.column_versions
                            .insert(new_name.to_ascii_lowercase(), t.version.to_string());
                    }
                }
                col.name = new_name;
            }
        }
    }
}

fn apply_admin_ddl_into(
    raw_sql: &str,
    scope: &TableResolveScope<'_>,
    tables: &mut BTreeMap<CanonicalTableRef, TableMeta>,
    mut tracker: Option<&mut MigrationTracker<'_>>,
) {
    let trimmed = strip_leading_sql_comments_and_ws(raw_sql)
        .trim_end()
        .trim_end_matches(';')
        .trim_end();
    if trimmed.is_empty() {
        return;
    }

    if let Some(after_drop) = starts_with_keyword_ci(trimmed, "DROP") {
        if let Some(after_table) = starts_with_keyword_ci(after_drop, "TABLE") {
            let target = strip_optional_if_exists(after_table);
            if let Some((canonical, _)) = parse_qualified_table_name(target, scope) {
                tables.remove(&canonical);
                if let Some(t) = tracker.as_deref_mut() {
                    t.provenance.tables.remove(&canonical);
                }
            }
        }
        return;
    }

    if let Some(after_alter) = starts_with_keyword_ci(trimmed, "ALTER") {
        if let Some(after_table) = starts_with_keyword_ci(after_alter, "TABLE") {
            let Some((canonical, actions_sql)) = parse_qualified_table_name(after_table, scope)
            else {
                return;
            };
            let Some(table) = tables.get_mut(&canonical) else {
                return;
            };
            for action in split_alter_actions(actions_sql) {
                apply_alter_action(table, &canonical, action, tracker.as_deref_mut());
            }
        }
    }
}

fn apply_ddl_str_into(
    ddl_sql: &str,
    vars: &BTreeMap<String, String>,
    options: &DdlCatalogSyncOptions,
    tables: &mut BTreeMap<CanonicalTableRef, TableMeta>,
    mut tracker: Option<&mut MigrationTracker<'_>>,
) -> Result<(), Vec<String>> {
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

    let ml = options
        .default_metalake
        .as_deref()
        .map(lowercase_preserving_template_vars);
    let cat = options
        .default_catalog
        .as_deref()
        .map(lowercase_preserving_template_vars);
    let sch = options
        .default_schema
        .as_deref()
        .map(lowercase_preserving_template_vars);
    let scope = TableResolveScope {
        metalake: ml.as_deref(),
        catalog: cat.as_deref(),
        schema: sch.as_deref(),
    };
    let iceberg_cats: BTreeSet<String> = options
        .iceberg_catalogs
        .iter()
        .map(|s| s.to_ascii_lowercase())
        .collect();

    for item in parsed.value {
        match item {
            FileItem::Statement(Statement::CreateTable(ct)) => {
                let Some(canonical) = CanonicalTableRef::resolve(
                    &ct.name,
                    scope.metalake,
                    scope.catalog,
                    scope.schema,
                ) else {
                    continue;
                };
                let meta = create_table_to_table_meta(canonical.clone(), *ct, &iceberg_cats);
                if let Some(t) = tracker.as_deref_mut() {
                    let mut col_vers = BTreeMap::new();
                    for col in &meta.columns {
                        col_vers.insert(col.name.to_ascii_lowercase(), t.version.to_string());
                    }
                    t.provenance.tables.insert(
                        canonical.clone(),
                        TableMigrationProvenance {
                            chain: t.chain.to_string(),
                            table_version: t.version.to_string(),
                            column_versions: col_vers,
                        },
                    );
                }
                tables.insert(canonical, meta);
            }
            FileItem::Statement(Statement::AdminDdl { sql, .. }) => {
                apply_admin_ddl_into(&sql, &scope, tables, tracker.as_deref_mut());
            }
            _ => {}
        }
    }

    Ok(())
}

/// Ingest a DDL SQL string with configurable Iceberg catalog overrides, replaying
/// `CREATE TABLE`, `ALTER TABLE` column migrations, and `DROP TABLE` in statement order.
pub fn sync_catalog_from_ddl_str_with_options(
    ddl_sql: &str,
    vars: &BTreeMap<String, String>,
    options: &DdlCatalogSyncOptions,
) -> Result<CatalogSnapshot, Vec<String>> {
    let mut tables = BTreeMap::new();
    apply_ddl_str_into(ddl_sql, vars, options, &mut tables, None)?;
    Ok(CatalogSnapshot { tables })
}

/// Ingest a DDL SQL string (supporting `${VAR}` template substitution and multiple `CREATE TABLE`
/// or `ALTER TABLE` statements, such as `proto2type` outputs or `atlas-doris` migrations) into a
/// `CatalogSnapshot`.
pub fn sync_catalog_from_ddl_str(
    ddl_sql: &str,
    vars: &BTreeMap<String, String>,
    default_metalake: Option<&str>,
    default_catalog: Option<&str>,
    default_schema: Option<&str>,
) -> Result<CatalogSnapshot, Vec<String>> {
    let options = DdlCatalogSyncOptions {
        default_metalake: default_metalake.map(str::to_string),
        default_catalog: default_catalog.map(str::to_string),
        default_schema: default_schema.map(str::to_string),
        iceberg_catalogs: BTreeSet::new(),
    };
    sync_catalog_from_ddl_str_with_options(ddl_sql, vars, &options)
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

fn apply_ddl_dir_into(
    path: &Path,
    vars: &BTreeMap<String, String>,
    options: &DdlCatalogSyncOptions,
    tables: &mut BTreeMap<CanonicalTableRef, TableMeta>,
) -> Result<(), Vec<String>> {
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

    let mut errors = Vec::new();

    for file in files {
        let src = match fs::read_to_string(&file) {
            Ok(s) => s,
            Err(e) => {
                errors.push(format!("failed to read `{}`: {e}", file.display()));
                continue;
            }
        };
        if let Err(errs) = apply_ddl_str_into(&src, vars, options, tables, None) {
            for e in errs {
                errors.push(format!("{}: {e}", file.display()));
            }
        }
    }

    if !errors.is_empty() {
        return Err(errors);
    }

    Ok(())
}

/// Replay all `<chain>/` (or `<chain>/migrations/`) SQL migration directories under `root`
/// in lexical order, returning both the folded `CatalogSnapshot` and per-table/per-column
/// `MigrationProvenance` for automatic `requires_chains` emission.
pub fn sync_migrations_root(
    root: &Path,
    vars: &BTreeMap<String, String>,
    options: &DdlCatalogSyncOptions,
) -> Result<(CatalogSnapshot, MigrationProvenance), Vec<String>> {
    if !root.is_dir() {
        return Err(vec![format!(
            "migrations root `{}` is not a directory",
            root.display()
        )]);
    }

    let mut chain_dirs: Vec<PathBuf> = Vec::new();
    let entries = fs::read_dir(root)
        .map_err(|e| vec![format!("failed to read `{}`: {e}", root.display())])?;
    for entry in entries {
        let entry =
            entry.map_err(|e| vec![format!("failed to inspect `{}`: {e}", root.display())])?;
        let p = entry.path();
        if p.is_dir() {
            let name = p.file_name().and_then(|s| s.to_str()).unwrap_or_default();
            if !name.starts_with('.') {
                chain_dirs.push(p);
            }
        }
    }
    chain_dirs.sort();

    let mut tables = BTreeMap::new();
    let mut provenance = MigrationProvenance::default();
    let mut errors = Vec::new();

    for chain_dir in chain_dirs {
        let chain_name = chain_dir
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string();
        let migrations_sub = chain_dir.join("migrations");
        let scan_dir = if migrations_sub.is_dir() {
            migrations_sub
        } else {
            chain_dir.clone()
        };

        let mut sql_files = Vec::new();
        if let Err(e) = collect_sql_files_sorted(&scan_dir, &mut sql_files) {
            errors.push(e);
            continue;
        }
        sql_files.sort();

        for file in sql_files {
            let stem = file
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            let version = extract_migration_version(stem);
            let src = match fs::read_to_string(&file) {
                Ok(s) => s,
                Err(e) => {
                    errors.push(format!("failed to read `{}`: {e}", file.display()));
                    continue;
                }
            };
            let mut tracker = MigrationTracker {
                chain: &chain_name,
                version: &version,
                provenance: &mut provenance,
            };
            if let Err(errs) =
                apply_ddl_str_into(&src, vars, options, &mut tables, Some(&mut tracker))
            {
                for e in errs {
                    errors.push(format!("{}: {e}", file.display()));
                }
            }
        }
    }

    if !errors.is_empty() {
        return Err(errors);
    }

    Ok((CatalogSnapshot { tables }, provenance))
}

fn extract_migration_version(stem: &str) -> String {
    let prefix = stem.split('_').next().unwrap_or(stem);
    if !prefix.is_empty() && prefix.chars().all(|c| c.is_ascii_digit()) {
        prefix.to_string()
    } else {
        let digits: String = stem.chars().take_while(char::is_ascii_digit).collect();
        if !digits.is_empty() {
            digits
        } else {
            stem.to_string()
        }
    }
}

/// Ingest an offline directory (or single `.sql` file) with configurable Iceberg catalog overrides,
/// replaying `CREATE TABLE`, `ALTER TABLE` column migrations, and `DROP TABLE` across lexically
/// sorted files.
pub fn sync_catalog_from_ddl_dir_with_options(
    path: &Path,
    vars: &BTreeMap<String, String>,
    options: &DdlCatalogSyncOptions,
) -> Result<CatalogSnapshot, Vec<String>> {
    let mut tables = BTreeMap::new();
    apply_ddl_dir_into(path, vars, options, &mut tables)?;
    Ok(CatalogSnapshot { tables })
}

/// Ingest multiple offline DDL directories/files in argument order into a unified `CatalogSnapshot`.
pub fn sync_catalog_from_ddl_dirs_with_options(
    paths: &[&Path],
    vars: &BTreeMap<String, String>,
    options: &DdlCatalogSyncOptions,
) -> Result<CatalogSnapshot, Vec<String>> {
    let mut tables = BTreeMap::new();
    let mut errors = Vec::new();
    for path in paths {
        if let Err(errs) = apply_ddl_dir_into(path, vars, options, &mut tables) {
            errors.extend(errs);
        }
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    Ok(CatalogSnapshot { tables })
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
    let options = DdlCatalogSyncOptions {
        default_metalake: default_metalake.map(str::to_string),
        default_catalog: default_catalog.map(str::to_string),
        default_schema: default_schema.map(str::to_string),
        iceberg_catalogs: BTreeSet::new(),
    };
    sync_catalog_from_ddl_dir_with_options(path, vars, &options)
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
