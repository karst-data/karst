//! Pure-Rust Protobuf (`.proto`) lakehouse contract importer supporting
//! `(azra.common.v1.table_meta)` and `(azra.common.v1.column_meta)` annotations.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use karst_semantics::{
    parse_data_type, CanonicalTableRef, CatalogSnapshot, ColumnMeta, DataType, SemanticRelation,
    StorageKind, TableMeta, TimestampTz,
};
use karst_syntax::interpolate_template_vars;

/// Options controlling Protobuf lakehouse schema ingestion (`catalog-sync --proto-dir`).
#[derive(Debug, Clone)]
pub struct ProtoCatalogSyncOptions {
    pub default_metalake: Option<String>,
    pub doris_catalog: String,
    pub iceberg_catalog: String,
    pub default_schema: Option<String>,
}

impl Default for ProtoCatalogSyncOptions {
    fn default() -> Self {
        Self {
            default_metalake: None,
            doris_catalog: "internal".to_string(),
            iceberg_catalog: "azra_lake".to_string(),
            default_schema: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ProtoTok {
    Ident(String),
    Str(String),
    LBrace,
    RBrace,
    LParen,
    RParen,
    LBracket,
    RBracket,
    LAngle,
    RAngle,
    Semi,
    Eq,
    Comma,
    Dot,
    Colon,
}

fn push_proto_tok(
    tok: ProtoTok,
    out: &mut Vec<ProtoTok>,
    comments_before: &mut Vec<Vec<String>>,
    pending_comments: &mut Vec<String>,
) {
    out.push(tok);
    comments_before.push(std::mem::take(pending_comments));
}

fn lex_proto(src: &str) -> Result<(Vec<ProtoTok>, Vec<Vec<String>>), String> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut out = Vec::new();
    let mut comments_before = Vec::new();
    let mut pending_comments = Vec::new();

    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Line comment `// ...`
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
            i += 2;
            let start = i;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            pending_comments.push(src[start..i].trim().to_string());
            continue;
        }
        // Block comment `/* ... */`
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
            continue;
        }
        // Quoted string `"..."` or `'...'`
        if b == b'"' || b == b'\'' {
            let quote = b;
            i += 1;
            let mut s = String::new();
            let mut closed = false;
            while i < len {
                let c = bytes[i];
                if c == b'\\' && i + 1 < len {
                    let esc = bytes[i + 1];
                    match esc {
                        b'n' => s.push('\n'),
                        b't' => s.push('\t'),
                        b'r' => s.push('\r'),
                        other => s.push(other as char),
                    }
                    i += 2;
                } else if c == quote {
                    i += 1;
                    closed = true;
                    break;
                } else {
                    let ch = src[i..].chars().next().unwrap_or('\0');
                    s.push(ch);
                    i += ch.len_utf8();
                }
            }
            if !closed {
                return Err("unterminated string literal in .proto".to_string());
            }
            if let Some(ProtoTok::Str(prev)) = out.last_mut() {
                prev.push_str(&s);
            } else {
                push_proto_tok(
                    ProtoTok::Str(s),
                    &mut out,
                    &mut comments_before,
                    &mut pending_comments,
                );
            }
            continue;
        }
        match b {
            b'{' => {
                push_proto_tok(
                    ProtoTok::LBrace,
                    &mut out,
                    &mut comments_before,
                    &mut pending_comments,
                );
                i += 1;
            }
            b'}' => {
                push_proto_tok(
                    ProtoTok::RBrace,
                    &mut out,
                    &mut comments_before,
                    &mut pending_comments,
                );
                i += 1;
            }
            b'(' => {
                push_proto_tok(
                    ProtoTok::LParen,
                    &mut out,
                    &mut comments_before,
                    &mut pending_comments,
                );
                i += 1;
            }
            b')' => {
                push_proto_tok(
                    ProtoTok::RParen,
                    &mut out,
                    &mut comments_before,
                    &mut pending_comments,
                );
                i += 1;
            }
            b'[' => {
                push_proto_tok(
                    ProtoTok::LBracket,
                    &mut out,
                    &mut comments_before,
                    &mut pending_comments,
                );
                i += 1;
            }
            b']' => {
                push_proto_tok(
                    ProtoTok::RBracket,
                    &mut out,
                    &mut comments_before,
                    &mut pending_comments,
                );
                i += 1;
            }
            b'<' => {
                push_proto_tok(
                    ProtoTok::LAngle,
                    &mut out,
                    &mut comments_before,
                    &mut pending_comments,
                );
                i += 1;
            }
            b'>' => {
                push_proto_tok(
                    ProtoTok::RAngle,
                    &mut out,
                    &mut comments_before,
                    &mut pending_comments,
                );
                i += 1;
            }
            b';' => {
                push_proto_tok(
                    ProtoTok::Semi,
                    &mut out,
                    &mut comments_before,
                    &mut pending_comments,
                );
                i += 1;
            }
            b'=' => {
                push_proto_tok(
                    ProtoTok::Eq,
                    &mut out,
                    &mut comments_before,
                    &mut pending_comments,
                );
                i += 1;
            }
            b',' => {
                push_proto_tok(
                    ProtoTok::Comma,
                    &mut out,
                    &mut comments_before,
                    &mut pending_comments,
                );
                i += 1;
            }
            b'.' => {
                push_proto_tok(
                    ProtoTok::Dot,
                    &mut out,
                    &mut comments_before,
                    &mut pending_comments,
                );
                i += 1;
            }
            b':' => {
                push_proto_tok(
                    ProtoTok::Colon,
                    &mut out,
                    &mut comments_before,
                    &mut pending_comments,
                );
                i += 1;
            }
            _ if b.is_ascii_alphanumeric() || b == b'_' || b == b'-' => {
                let start = i;
                while i < len
                    && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'-')
                {
                    i += 1;
                }
                push_proto_tok(
                    ProtoTok::Ident(src[start..i].to_string()),
                    &mut out,
                    &mut comments_before,
                    &mut pending_comments,
                );
            }
            _ => {
                let ch = src[i..].chars().next().unwrap_or('\0');
                i += ch.len_utf8();
            }
        }
    }
    Ok((out, comments_before))
}

fn clean_proto_doc_comment(doc_lines: &[String]) -> Option<String> {
    let mut parts = Vec::new();
    for line in doc_lines {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((key, val)) = trimmed.split_once(':') {
            let k = key.trim();
            let v = val.trim();
            if (k.eq_ignore_ascii_case("doris") || k.eq_ignore_ascii_case("iceberg"))
                && !v.is_empty()
                && parse_data_type(v).is_some()
            {
                continue;
            }
        }
        parts.push(trimmed);
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" "))
    }
}

fn camel_to_upper_snake(name: &str) -> String {
    let chars: Vec<char> = name.chars().collect();
    let mut out = String::with_capacity(name.len() + 4);
    for (i, &ch) in chars.iter().enumerate() {
        if ch.is_ascii_uppercase() && i > 0 {
            let prev = chars[i - 1];
            let next_is_lower = chars.get(i + 1).is_some_and(|c| c.is_ascii_lowercase());
            if prev.is_ascii_lowercase()
                || prev.is_ascii_digit()
                || (prev.is_ascii_uppercase() && next_is_lower)
            {
                out.push('_');
            }
        }
        out.push(ch.to_ascii_uppercase());
    }
    out
}

fn normalize_classification_tag(raw: &str) -> Option<String> {
    let t = raw.trim().to_ascii_uppercase();
    let stripped = t.strip_prefix("DATA_CLASSIFICATION_").unwrap_or(&t).trim();
    if stripped.is_empty() || stripped == "UNSPECIFIED" {
        return None;
    }
    let lower = stripped.to_ascii_lowercase();
    let canonical = match lower.as_str() {
        "part2_protected" | "part2_sud" | "part_2" => "part2",
        other => other,
    };
    Some(format!("classification:{canonical}"))
}

fn normalize_rls_dimension_tag(raw: &str) -> Option<String> {
    let t = raw.trim().to_ascii_uppercase();
    let stripped = t.strip_prefix("RLS_DIMENSION_").unwrap_or(&t).trim();
    if stripped.is_empty() || stripped == "UNSPECIFIED" {
        return None;
    }
    Some(format!("rls:{}", stripped.to_ascii_lowercase()))
}

#[derive(Debug, Clone)]
struct ProtoColRef {
    target_table: String,
    target_column: String,
    cardinality: String,
    entity: Option<String>,
}

#[derive(Debug, Clone)]
struct ParsedEnum {
    name: String,
    values: Vec<String>,
}

impl ParsedEnum {
    fn sql_domain_values(&self) -> Vec<String> {
        let prefix = format!("{}_", camel_to_upper_snake(&self.name));
        let mut out = Vec::new();
        for v in &self.values {
            let trimmed = v.trim();
            if trimmed.is_empty()
                || trimmed.eq_ignore_ascii_case("UNSPECIFIED")
                || trimmed.to_ascii_uppercase().ends_with("_UNSPECIFIED")
            {
                continue;
            }
            let stripped = trimmed.strip_prefix(&prefix).unwrap_or(trimmed).to_string();
            if !stripped.is_empty()
                && !stripped.eq_ignore_ascii_case("UNSPECIFIED")
                && !out.contains(&stripped)
            {
                out.push(stripped);
            }
        }
        out
    }
}

fn infer_documented_storage_meta(doc_lines: &[String]) -> Option<ColumnMetaSpec> {
    let mut doris_type = None;
    let mut iceberg_type = None;
    for line in doc_lines {
        let Some((key, val)) = line.trim().split_once(':') else {
            continue;
        };
        let val = val.trim();
        if val.is_empty() || parse_data_type(val).is_none() {
            continue;
        }
        if key.trim().eq_ignore_ascii_case("doris") {
            doris_type = Some(val.to_string());
        } else if key.trim().eq_ignore_ascii_case("iceberg") {
            iceberg_type = Some(val.to_string());
        }
    }
    if doris_type.is_some() || iceberg_type.is_some() {
        Some(ColumnMetaSpec {
            doris_type,
            iceberg_type,
            ..Default::default()
        })
    } else {
        None
    }
}

fn normalize_database_scope(scope: &str) -> String {
    let trimmed = scope.trim().to_ascii_uppercase();
    let stripped = trimmed
        .strip_prefix("LAKEHOUSE_DATABASE_SCOPE_")
        .unwrap_or(&trimmed);
    if stripped == "UNSPECIFIED" {
        String::new()
    } else {
        stripped.to_string()
    }
}

fn normalize_sync_tier(tier: &str) -> String {
    let trimmed = tier.trim().to_ascii_uppercase();
    let stripped = trimmed
        .strip_prefix("LAKEHOUSE_SYNC_TIER_")
        .unwrap_or(&trimmed);
    if stripped == "UNSPECIFIED" {
        String::new()
    } else {
        stripped.to_string()
    }
}

#[derive(Debug, Clone, Default)]
struct TableMetaSpec {
    table_name: String,
    database_scope: String,
    sync_tier: String,
    database_name: String,
    iceberg_catalog: String,
    domain: Option<String>,
    tags: Vec<String>,
    foreign_keys: Vec<SemanticRelation>,
    unique_key_columns: Vec<String>,
    partition_by_columns: Vec<String>,
    writer_service: String,
    reader_services: Vec<String>,
    from_legacy_doris_ext: bool,
    has_doris_table_option: bool,
}

impl TableMetaSpec {
    fn has_doris_specific_fields(&self) -> bool {
        self.from_legacy_doris_ext
            || !normalize_database_scope(&self.database_scope).is_empty()
            || !normalize_sync_tier(&self.sync_tier).is_empty()
            || !self.unique_key_columns.is_empty()
            || !self.partition_by_columns.is_empty()
            || !self.database_name.trim().is_empty()
            || !self.iceberg_catalog.trim().is_empty()
            || self.has_doris_table_option
    }
}

#[derive(Debug, Clone, Default)]
struct ColumnMetaSpec {
    doris_type: Option<String>,
    iceberg_type: Option<String>,
    column_name: Option<String>,
    nullable: Option<bool>,
    doris_nullable: Option<bool>,
    inline_nested: bool,
    is_partition_key: bool,
    is_unique_key: bool,
    classification: Option<String>,
    rls_dimension: Option<String>,
    tags: Vec<String>,
    semantic_ref: Option<ProtoColRef>,
    from_legacy_doris_ext: bool,
    has_doris_col_option: bool,
    has_postgres_only_option: bool,
}

impl ColumnMetaSpec {
    fn has_doris_specific_fields(&self) -> bool {
        self.doris_type
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
            || self
                .iceberg_type
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
            || self.is_unique_key
            || self.is_partition_key
            || self.inline_nested
            || self.doris_nullable.is_some()
            || self.has_doris_col_option
    }

    fn is_doris_effective(&self) -> bool {
        if self.from_legacy_doris_ext || self.has_doris_specific_fields() {
            return true;
        }
        if self.has_postgres_only_option || self.nullable.is_some() {
            return false;
        }
        self.column_name
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
    }
}

#[derive(Debug, Clone)]
struct ParsedField {
    field_type: String,
    name: String,
    comment: Option<String>,
    is_optional: bool,
    is_repeated: bool,
    is_map: bool,
    is_buf_required: bool,
    column_meta: Option<ColumnMetaSpec>,
}

#[derive(Debug, Clone)]
struct ParsedMessage {
    fqn: String,
    package: String,
    comment: Option<String>,
    table_meta: Option<TableMetaSpec>,
    fields: Vec<ParsedField>,
}

struct ProtoParser {
    toks: Vec<ProtoTok>,
    comments_before: Vec<Vec<String>>,
    pos: usize,
}

impl ProtoParser {
    fn peek(&self) -> Option<&ProtoTok> {
        self.toks.get(self.pos)
    }

    fn next(&mut self) -> Option<ProtoTok> {
        let tok = self.toks.get(self.pos).cloned();
        if tok.is_some() {
            self.pos += 1;
        }
        tok
    }

    fn eat(&mut self, expected: &ProtoTok) -> bool {
        if self.peek() == Some(expected) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn skip_balanced(&mut self, open: &ProtoTok, close: &ProtoTok) -> Result<(), String> {
        if !self.eat(open) {
            return Err(format!("expected {open:?} in .proto"));
        }
        let mut depth = 1usize;
        while depth > 0 {
            match self.next() {
                Some(ref t) if t == open => depth += 1,
                Some(ref t) if t == close => depth -= 1,
                Some(_) => {}
                None => return Err(format!("unexpected EOF before {close:?} in .proto")),
            }
        }
        Ok(())
    }

    fn skip_stmt(&mut self) {
        let mut brace_depth = 0usize;
        while let Some(tok) = self.next() {
            match tok {
                ProtoTok::LBrace => brace_depth += 1,
                ProtoTok::RBrace => {
                    if brace_depth <= 1 {
                        break;
                    }
                    brace_depth -= 1;
                }
                ProtoTok::Semi if brace_depth == 0 => break,
                _ => {}
            }
        }
    }

    fn read_dotted_path(&mut self) -> String {
        let mut parts = Vec::new();
        if self.eat(&ProtoTok::Dot) {
            parts.push(String::new());
        }
        if let Some(ProtoTok::Ident(first)) = self.next() {
            parts.push(first);
        } else {
            return String::new();
        }
        while self.eat(&ProtoTok::Dot) {
            if let Some(ProtoTok::Ident(seg)) = self.next() {
                parts.push(seg);
            } else {
                break;
            }
        }
        if parts.first().is_some_and(String::is_empty) {
            parts[1..].join(".")
        } else {
            parts.join(".")
        }
    }

    fn read_textproto_strings(&mut self) -> Result<Vec<String>, String> {
        if self.eat(&ProtoTok::LBracket) {
            let mut vals = Vec::new();
            while !matches!(self.peek(), Some(ProtoTok::RBracket) | None) {
                match self.next() {
                    Some(ProtoTok::Str(s)) => vals.push(s),
                    Some(ProtoTok::Ident(s)) => vals.push(s),
                    Some(ProtoTok::Comma) => {}
                    Some(_) => {}
                    None => return Err("unexpected EOF inside `[...]`".to_string()),
                }
            }
            self.eat(&ProtoTok::RBracket);
            Ok(vals)
        } else {
            match self.next() {
                Some(ProtoTok::Str(s)) => Ok(vec![s]),
                Some(ProtoTok::Ident(s)) => Ok(vec![s]),
                _ => Ok(Vec::new()),
            }
        }
    }

    fn skip_textproto_value(&mut self) -> Result<(), String> {
        match self.peek() {
            Some(ProtoTok::LBrace) => self.skip_balanced(&ProtoTok::LBrace, &ProtoTok::RBrace),
            Some(ProtoTok::LBracket) => {
                self.skip_balanced(&ProtoTok::LBracket, &ProtoTok::RBracket)
            }
            Some(ProtoTok::Str(_)) | Some(ProtoTok::Ident(_)) => {
                self.next();
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn parse_proto_col_ref_block(&mut self) -> Result<Option<ProtoColRef>, String> {
        if !self.eat(&ProtoTok::LBrace) {
            self.skip_textproto_value()?;
            return Ok(None);
        }
        let mut target_table = String::new();
        let mut target_column = String::new();
        let mut cardinality = "N:1".to_string();
        let mut entity = None;

        while !matches!(self.peek(), Some(ProtoTok::RBrace) | None) {
            match self.next() {
                Some(ProtoTok::Comma) | Some(ProtoTok::Semi) => {}
                Some(ProtoTok::Ident(k)) => {
                    let _ = self.eat(&ProtoTok::Colon);
                    match k.as_str() {
                        "target_table" | "ref_table" => {
                            if let Some(s) = self.read_textproto_strings()?.into_iter().next() {
                                target_table = s;
                            }
                        }
                        "target_column" | "ref_column" => {
                            if let Some(s) = self.read_textproto_strings()?.into_iter().next() {
                                target_column = s;
                            }
                        }
                        "cardinality" => {
                            if let Some(s) = self.read_textproto_strings()?.into_iter().next() {
                                if !s.trim().is_empty() {
                                    cardinality = s;
                                }
                            }
                        }
                        "entity" | "entity_kind" => {
                            if let Some(s) = self.read_textproto_strings()?.into_iter().next() {
                                if !s.trim().is_empty() {
                                    entity = Some(s);
                                }
                            }
                        }
                        _ => self.skip_textproto_value()?,
                    }
                }
                Some(_) => {}
                None => return Err("unexpected EOF in reference block".to_string()),
            }
        }
        self.eat(&ProtoTok::RBrace);
        if target_table.trim().is_empty() || target_column.trim().is_empty() {
            Ok(None)
        } else {
            Ok(Some(ProtoColRef {
                target_table,
                target_column,
                cardinality,
                entity,
            }))
        }
    }

    fn parse_table_fk_entry(&mut self) -> Result<Vec<SemanticRelation>, String> {
        if matches!(self.peek(), Some(ProtoTok::Str(_))) {
            if let Some(ProtoTok::Str(s)) = self.next() {
                return Ok(SemanticRelation::parse(&s).into_iter().collect());
            }
        }
        if !self.eat(&ProtoTok::LBrace) {
            self.skip_textproto_value()?;
            return Ok(Vec::new());
        }
        let mut cols = Vec::new();
        let mut ref_table = String::new();
        let mut ref_cols = Vec::new();
        while !matches!(self.peek(), Some(ProtoTok::RBrace) | None) {
            match self.next() {
                Some(ProtoTok::Comma) | Some(ProtoTok::Semi) => {}
                Some(ProtoTok::Ident(k)) => {
                    let _ = self.eat(&ProtoTok::Colon);
                    match k.as_str() {
                        "columns" => cols.extend(self.read_textproto_strings()?),
                        "ref_table" | "target_table" => {
                            if let Some(s) = self.read_textproto_strings()?.into_iter().next() {
                                ref_table = s;
                            }
                        }
                        "ref_columns" | "target_columns" => {
                            ref_cols.extend(self.read_textproto_strings()?);
                        }
                        _ => self.skip_textproto_value()?,
                    }
                }
                Some(_) => {}
                None => return Err("unexpected EOF in `foreign_keys`".to_string()),
            }
        }
        self.eat(&ProtoTok::RBrace);
        let mut out = Vec::new();
        if !ref_table.trim().is_empty() {
            for (c, rc) in cols.into_iter().zip(ref_cols) {
                if !c.trim().is_empty() && !rc.trim().is_empty() {
                    out.push(SemanticRelation {
                        column: c,
                        target_table: ref_table.clone(),
                        target_column: rc,
                        cardinality: "N:1".to_string(),
                        entity: None,
                    });
                }
            }
        }
        Ok(out)
    }

    fn parse_table_meta_block(
        &mut self,
        from_legacy_doris_ext: bool,
    ) -> Result<TableMetaSpec, String> {
        if !self.eat(&ProtoTok::LBrace) {
            return Err("expected `{` for `table_meta`".to_string());
        }
        let mut spec = TableMetaSpec {
            from_legacy_doris_ext,
            ..Default::default()
        };
        while !matches!(self.peek(), Some(ProtoTok::RBrace) | None) {
            match self.next() {
                Some(ProtoTok::Comma) | Some(ProtoTok::Semi) => {}
                Some(ProtoTok::Ident(key)) => {
                    let _ = self.eat(&ProtoTok::Colon);
                    match key.as_str() {
                        "table_name" => {
                            if let Some(s) = self.read_textproto_strings()?.into_iter().next() {
                                spec.table_name = s;
                            }
                        }
                        "database_scope" => {
                            if let Some(s) = self.read_textproto_strings()?.into_iter().next() {
                                spec.database_scope = s;
                            }
                        }
                        "sync_tier" => {
                            if let Some(s) = self.read_textproto_strings()?.into_iter().next() {
                                spec.sync_tier = s;
                            }
                        }
                        "database_name" => {
                            if let Some(s) = self.read_textproto_strings()?.into_iter().next() {
                                spec.database_name = s;
                            }
                        }
                        "iceberg_catalog" => {
                            if let Some(s) = self.read_textproto_strings()?.into_iter().next() {
                                spec.iceberg_catalog = s;
                            }
                        }
                        "writer_service" => {
                            if let Some(s) = self.read_textproto_strings()?.into_iter().next() {
                                spec.writer_service = s;
                            }
                        }
                        "unique_key_columns" => {
                            spec.unique_key_columns
                                .extend(self.read_textproto_strings()?);
                        }
                        "partition_by_columns" => {
                            spec.partition_by_columns
                                .extend(self.read_textproto_strings()?);
                        }
                        "reader_services" => {
                            spec.reader_services.extend(self.read_textproto_strings()?);
                        }
                        "domain" => {
                            spec.domain = self
                                .read_textproto_strings()?
                                .into_iter()
                                .next()
                                .filter(|s| !s.trim().is_empty());
                        }
                        "tags" => {
                            spec.tags.extend(self.read_textproto_strings()?);
                        }
                        "foreign_keys" => {
                            if self.eat(&ProtoTok::LBracket) {
                                while !matches!(self.peek(), Some(ProtoTok::RBracket) | None) {
                                    if self.eat(&ProtoTok::Comma) {
                                        continue;
                                    }
                                    spec.foreign_keys.extend(self.parse_table_fk_entry()?);
                                }
                                self.eat(&ProtoTok::RBracket);
                            } else {
                                spec.foreign_keys.extend(self.parse_table_fk_entry()?);
                            }
                        }
                        "colocate_group"
                        | "sequence_col"
                        | "inverted_index_columns"
                        | "ngram_bf_columns"
                        | "bloom_filter_columns"
                        | "distributed_by_column"
                        | "duplicate_key_columns"
                        | "file_cache_ttl_seconds"
                        | "storage_vault_name"
                        | "embedding_dimension"
                        | "buckets"
                        | "dynamic_partition_time_unit"
                        | "dynamic_partition_start"
                        | "dynamic_partition_end"
                        | "dynamic_partition_prefix" => {
                            if matches!(self.peek(), Some(ProtoTok::LBrace)) {
                                self.skip_textproto_value()?;
                            } else if self.read_textproto_strings()?.into_iter().any(|v| {
                                let t = v.trim();
                                !t.is_empty() && t != "0" && !t.eq_ignore_ascii_case("false")
                            }) {
                                spec.has_doris_table_option = true;
                            }
                        }
                        _ => self.skip_textproto_value()?,
                    }
                }
                Some(_) => {}
                None => return Err("unexpected EOF in `table_meta`".to_string()),
            }
        }
        self.eat(&ProtoTok::RBrace);
        Ok(spec)
    }

    fn parse_column_meta_block(
        &mut self,
        from_legacy_doris_ext: bool,
    ) -> Result<ColumnMetaSpec, String> {
        if !self.eat(&ProtoTok::LBrace) {
            return Err("expected `{` for `column_meta`".to_string());
        }
        let mut spec = ColumnMetaSpec {
            from_legacy_doris_ext,
            ..Default::default()
        };
        while !matches!(self.peek(), Some(ProtoTok::RBrace) | None) {
            match self.next() {
                Some(ProtoTok::Comma) | Some(ProtoTok::Semi) => {}
                Some(ProtoTok::Ident(key)) => {
                    let _ = self.eat(&ProtoTok::Colon);
                    match key.as_str() {
                        "doris_type" => {
                            spec.doris_type = self.read_textproto_strings()?.into_iter().next();
                        }
                        "iceberg_type" => {
                            spec.iceberg_type = self.read_textproto_strings()?.into_iter().next();
                        }
                        "column_name" => {
                            spec.column_name = self.read_textproto_strings()?.into_iter().next();
                        }
                        "nullable" => {
                            if let Some(v) = self.read_textproto_strings()?.into_iter().next() {
                                if v.eq_ignore_ascii_case("true")
                                    || v.eq_ignore_ascii_case("OPTIONAL_BOOL_TRUE")
                                {
                                    spec.nullable = Some(true);
                                } else if v.eq_ignore_ascii_case("false")
                                    || v.eq_ignore_ascii_case("OPTIONAL_BOOL_FALSE")
                                {
                                    spec.nullable = Some(false);
                                }
                            }
                        }
                        "doris_nullable" => {
                            if let Some(v) = self.read_textproto_strings()?.into_iter().next() {
                                if v.eq_ignore_ascii_case("true") {
                                    spec.doris_nullable = Some(true);
                                } else if v.eq_ignore_ascii_case("false") {
                                    spec.doris_nullable = Some(false);
                                }
                            }
                        }
                        "inline_nested" => {
                            if let Some(v) = self.read_textproto_strings()?.into_iter().next() {
                                spec.inline_nested = v.eq_ignore_ascii_case("true");
                            }
                        }
                        "is_partition_key" => {
                            if let Some(v) = self.read_textproto_strings()?.into_iter().next() {
                                spec.is_partition_key = v.eq_ignore_ascii_case("true");
                            }
                        }
                        "is_unique_key" => {
                            if let Some(v) = self.read_textproto_strings()?.into_iter().next() {
                                spec.is_unique_key = v.eq_ignore_ascii_case("true");
                            }
                        }
                        "inverted_index" | "is_sequence_col" | "strip_enum_prefix" => {
                            if let Some(v) = self.read_textproto_strings()?.into_iter().next() {
                                if v.eq_ignore_ascii_case("true") {
                                    spec.has_doris_col_option = true;
                                }
                            }
                        }
                        "classification" => {
                            spec.classification = self
                                .read_textproto_strings()?
                                .into_iter()
                                .next()
                                .filter(|s| !s.trim().is_empty());
                        }
                        "rls_dimension" => {
                            spec.rls_dimension = self
                                .read_textproto_strings()?
                                .into_iter()
                                .next()
                                .filter(|s| !s.trim().is_empty());
                        }
                        "tags" => {
                            spec.tags.extend(self.read_textproto_strings()?);
                        }
                        "ref" | "semantic_ref" => {
                            spec.semantic_ref = self.parse_proto_col_ref_block()?;
                        }
                        "foreign_key" => {
                            spec.has_postgres_only_option = true;
                            if let Some(r) = self.parse_proto_col_ref_block()? {
                                spec.semantic_ref = Some(r);
                            }
                        }
                        "sql_type" | "postgres_type" | "jsonb" | "length" | "primary_key"
                        | "index" | "unique" | "identity" => {
                            spec.has_postgres_only_option = true;
                            self.skip_textproto_value()?;
                        }
                        _ => self.skip_textproto_value()?,
                    }
                }
                Some(_) => {}
                None => return Err("unexpected EOF in `column_meta`".to_string()),
            }
        }
        self.eat(&ProtoTok::RBrace);
        Ok(spec)
    }

    fn parse_proto2type_message_block(&mut self) -> Result<Option<TableMetaSpec>, String> {
        if !self.eat(&ProtoTok::LBrace) {
            return Err("expected `{` for `proto2type.message`".to_string());
        }
        let mut table_meta = None;
        while !matches!(self.peek(), Some(ProtoTok::RBrace) | None) {
            match self.next() {
                Some(ProtoTok::Comma) | Some(ProtoTok::Semi) => {}
                Some(ProtoTok::Ident(key)) => {
                    let _ = self.eat(&ProtoTok::Colon);
                    if key == "table" && matches!(self.peek(), Some(ProtoTok::LBrace)) {
                        table_meta = Some(self.parse_table_meta_block(false)?);
                    } else {
                        self.skip_textproto_value()?;
                    }
                }
                Some(_) => {}
                None => return Err("unexpected EOF in `proto2type.message`".to_string()),
            }
        }
        self.eat(&ProtoTok::RBrace);
        Ok(table_meta)
    }

    fn parse_proto2type_field_block(&mut self) -> Result<Option<ColumnMetaSpec>, String> {
        if !self.eat(&ProtoTok::LBrace) {
            return Err("expected `{` for `proto2type.field`".to_string());
        }
        let mut column_meta: Option<ColumnMetaSpec> = None;
        let mut outer_fk: Option<ProtoColRef> = None;
        while !matches!(self.peek(), Some(ProtoTok::RBrace) | None) {
            match self.next() {
                Some(ProtoTok::Comma) | Some(ProtoTok::Semi) => {}
                Some(ProtoTok::Ident(key)) => {
                    let _ = self.eat(&ProtoTok::Colon);
                    if key == "column" && matches!(self.peek(), Some(ProtoTok::LBrace)) {
                        column_meta = Some(self.parse_column_meta_block(false)?);
                    } else if key == "foreign_key" && matches!(self.peek(), Some(ProtoTok::LBrace))
                    {
                        outer_fk = self.parse_proto_col_ref_block()?;
                    } else {
                        self.skip_textproto_value()?;
                    }
                }
                Some(_) => {}
                None => return Err("unexpected EOF in `proto2type.field`".to_string()),
            }
        }
        self.eat(&ProtoTok::RBrace);
        if let Some(fk) = outer_fk {
            if let Some(cm) = &mut column_meta {
                if cm.semantic_ref.is_none() {
                    cm.semantic_ref = Some(fk);
                }
            }
        }
        Ok(column_meta)
    }

    fn parse_option_name(&mut self) -> String {
        if self.eat(&ProtoTok::LParen) {
            let mut name = String::new();
            let mut depth = 1usize;
            while depth > 0 {
                match self.next() {
                    Some(ProtoTok::LParen) => depth += 1,
                    Some(ProtoTok::RParen) => depth -= 1,
                    Some(ProtoTok::Ident(s)) => name.push_str(&s),
                    Some(ProtoTok::Dot) => name.push('.'),
                    Some(_) => {}
                    None => break,
                }
            }
            while self.eat(&ProtoTok::Dot) {
                if let Some(ProtoTok::Ident(s)) = self.next() {
                    name.push('.');
                    name.push_str(&s);
                }
            }
            name
        } else {
            self.read_dotted_path()
        }
    }

    fn skip_option_rhs_until_comma_or_rbracket(&mut self) {
        let mut brace = 0usize;
        let mut paren = 0usize;
        let mut bracket = 0usize;
        while let Some(tok) = self.peek() {
            match tok {
                ProtoTok::Comma | ProtoTok::RBracket
                    if brace == 0 && paren == 0 && bracket == 0 =>
                {
                    break
                }
                ProtoTok::LBrace => {
                    brace += 1;
                    self.next();
                }
                ProtoTok::RBrace => {
                    brace = brace.saturating_sub(1);
                    self.next();
                }
                ProtoTok::LParen => {
                    paren += 1;
                    self.next();
                }
                ProtoTok::RParen => {
                    paren = paren.saturating_sub(1);
                    self.next();
                }
                ProtoTok::LBracket => {
                    bracket += 1;
                    self.next();
                }
                ProtoTok::RBracket => {
                    bracket = bracket.saturating_sub(1);
                    self.next();
                }
                _ => {
                    self.next();
                }
            }
        }
    }

    fn parse_buf_validate_required_block(&mut self) -> Result<bool, String> {
        if !self.eat(&ProtoTok::LBrace) {
            return Err("expected `{` for `buf.validate.field`".to_string());
        }
        let mut required = false;
        let mut depth = 1usize;
        while depth > 0 {
            match self.peek().cloned() {
                Some(ProtoTok::LBrace) => {
                    depth += 1;
                    self.next();
                }
                Some(ProtoTok::RBrace) => {
                    depth -= 1;
                    self.next();
                }
                Some(ProtoTok::Ident(k)) if depth == 1 && k == "required" => {
                    self.next();
                    let _ = self.eat(&ProtoTok::Colon);
                    if let Some(ProtoTok::Ident(v)) = self.peek() {
                        if v.eq_ignore_ascii_case("true") {
                            required = true;
                        }
                        self.next();
                    }
                }
                Some(_) => {
                    self.next();
                }
                None => return Err("unexpected EOF in `buf.validate.field`".to_string()),
            }
        }
        Ok(required)
    }

    fn parse_field_options(&mut self) -> Result<(Option<ColumnMetaSpec>, bool), String> {
        if !self.eat(&ProtoTok::LBracket) {
            return Ok((None, false));
        }
        let mut found = None;
        let mut is_buf_required = false;
        while !matches!(self.peek(), Some(ProtoTok::RBracket) | None) {
            if self.eat(&ProtoTok::Comma) {
                continue;
            }
            let opt_name = self.parse_option_name();
            if self.eat(&ProtoTok::Eq) {
                let is_legacy_col_meta =
                    opt_name == "column_meta" || opt_name.ends_with(".column_meta");
                let is_proto2type_col_meta =
                    opt_name == "proto2type.field.column" || opt_name.ends_with(".field.column");
                let is_proto2type_field =
                    opt_name == "proto2type.field" || opt_name.ends_with(".proto2type.field");
                let is_validate_block =
                    opt_name == "buf.validate.field" || opt_name.ends_with(".buf.validate.field");
                let is_validate_required = opt_name == "buf.validate.field.required"
                    || opt_name.ends_with(".buf.validate.field.required");
                if is_legacy_col_meta && matches!(self.peek(), Some(ProtoTok::LBrace)) {
                    found = Some(self.parse_column_meta_block(true)?);
                } else if is_proto2type_col_meta && matches!(self.peek(), Some(ProtoTok::LBrace)) {
                    found = Some(self.parse_column_meta_block(false)?);
                } else if is_proto2type_field && matches!(self.peek(), Some(ProtoTok::LBrace)) {
                    if let Some(col) = self.parse_proto2type_field_block()? {
                        found = Some(col);
                    }
                } else if is_validate_block && matches!(self.peek(), Some(ProtoTok::LBrace)) {
                    if self.parse_buf_validate_required_block()? {
                        is_buf_required = true;
                    }
                } else if is_validate_required {
                    if matches!(self.peek(), Some(ProtoTok::Ident(v)) if v.eq_ignore_ascii_case("true"))
                    {
                        is_buf_required = true;
                    }
                    self.skip_option_rhs_until_comma_or_rbracket();
                } else {
                    self.skip_option_rhs_until_comma_or_rbracket();
                }
            } else {
                self.skip_option_rhs_until_comma_or_rbracket();
            }
        }
        self.eat(&ProtoTok::RBracket);
        Ok((found, is_buf_required))
    }

    fn parse_enum_body(
        &mut self,
        fqn: &str,
        name: &str,
        out_enums: &mut BTreeMap<String, ParsedEnum>,
    ) -> Result<(), String> {
        if !self.eat(&ProtoTok::LBrace) {
            return Err(format!("expected `{{` after `enum {fqn}`"));
        }
        let mut values = Vec::new();
        while !matches!(self.peek(), Some(ProtoTok::RBrace) | None) {
            if self.eat(&ProtoTok::Semi) {
                continue;
            }
            match self.peek().cloned() {
                Some(ProtoTok::Ident(kw)) if matches!(kw.as_str(), "option" | "reserved") => {
                    self.skip_stmt();
                }
                Some(ProtoTok::Ident(variant_name)) => {
                    self.next();
                    if self.eat(&ProtoTok::Eq) {
                        values.push(variant_name);
                    }
                    self.skip_stmt();
                }
                Some(_) => {
                    self.next();
                }
                None => break,
            }
        }
        self.eat(&ProtoTok::RBrace);
        out_enums.insert(
            fqn.to_string(),
            ParsedEnum {
                name: name.to_string(),
                values,
            },
        );
        Ok(())
    }

    fn parse_message_body(
        &mut self,
        package: &str,
        fqn: &str,
        msg_comment: Option<String>,
        out_messages: &mut BTreeMap<String, ParsedMessage>,
        out_enums: &mut BTreeMap<String, ParsedEnum>,
    ) -> Result<(), String> {
        if !self.eat(&ProtoTok::LBrace) {
            return Err(format!("expected `{{` after `message {fqn}`"));
        }
        let mut table_meta = None;
        let mut fields = Vec::new();

        while !matches!(self.peek(), Some(ProtoTok::RBrace) | None) {
            if self.eat(&ProtoTok::Semi) {
                continue;
            }
            match self.peek().cloned() {
                Some(ProtoTok::Ident(kw)) if kw == "message" => {
                    let nested_docs = self
                        .comments_before
                        .get(self.pos)
                        .cloned()
                        .unwrap_or_default();
                    self.next();
                    if let Some(ProtoTok::Ident(nested_name)) = self.next() {
                        let nested_fqn = format!("{fqn}.{nested_name}");
                        self.parse_message_body(
                            package,
                            &nested_fqn,
                            clean_proto_doc_comment(&nested_docs),
                            out_messages,
                            out_enums,
                        )?;
                    }
                }
                Some(ProtoTok::Ident(kw)) if kw == "enum" => {
                    self.next();
                    if let Some(ProtoTok::Ident(enum_name)) = self.next() {
                        let enum_fqn = format!("{fqn}.{enum_name}");
                        self.parse_enum_body(&enum_fqn, &enum_name, out_enums)?;
                    } else {
                        self.skip_stmt();
                    }
                }
                Some(ProtoTok::Ident(kw)) if kw == "extend" => {
                    self.skip_stmt();
                }
                Some(ProtoTok::Ident(kw)) if matches!(kw.as_str(), "reserved" | "extensions") => {
                    self.skip_stmt();
                }
                Some(ProtoTok::Ident(kw)) if kw == "option" => {
                    self.next();
                    let opt_name = self.parse_option_name();
                    let _ = self.eat(&ProtoTok::Eq);
                    let is_legacy_tbl_meta =
                        opt_name == "table_meta" || opt_name.ends_with(".table_meta");
                    let is_proto2type_tbl_meta = opt_name == "proto2type.message.table"
                        || opt_name.ends_with(".message.table");
                    let is_proto2type_msg = opt_name == "proto2type.message"
                        || opt_name.ends_with(".proto2type.message");
                    if is_legacy_tbl_meta && matches!(self.peek(), Some(ProtoTok::LBrace)) {
                        table_meta = Some(self.parse_table_meta_block(true)?);
                        let _ = self.eat(&ProtoTok::Semi);
                    } else if is_proto2type_tbl_meta
                        && matches!(self.peek(), Some(ProtoTok::LBrace))
                    {
                        table_meta = Some(self.parse_table_meta_block(false)?);
                        let _ = self.eat(&ProtoTok::Semi);
                    } else if is_proto2type_msg && matches!(self.peek(), Some(ProtoTok::LBrace)) {
                        if let Some(tbl) = self.parse_proto2type_message_block()? {
                            table_meta = Some(tbl);
                        }
                        let _ = self.eat(&ProtoTok::Semi);
                    } else {
                        self.skip_stmt();
                    }
                }
                Some(ProtoTok::Ident(kw)) if kw == "oneof" => {
                    self.next();
                    let _ = self.next(); // oneof name
                    if self.eat(&ProtoTok::LBrace) {
                        while !matches!(self.peek(), Some(ProtoTok::RBrace) | None) {
                            if self.eat(&ProtoTok::Semi) {
                                continue;
                            }
                            if matches!(
                                self.peek(),
                                Some(ProtoTok::Ident(s)) if s == "option"
                            ) {
                                self.skip_stmt();
                                continue;
                            }
                            let doc_lines = self
                                .comments_before
                                .get(self.pos)
                                .cloned()
                                .unwrap_or_default();
                            if let Some(mut f) = self.parse_field(false)? {
                                f.is_optional = true;
                                f.comment = clean_proto_doc_comment(&doc_lines);
                                fields.push(f);
                            }
                        }
                        self.eat(&ProtoTok::RBrace);
                    }
                }
                Some(ProtoTok::Ident(_)) | Some(ProtoTok::Dot) => {
                    let doc_lines = self
                        .comments_before
                        .get(self.pos)
                        .cloned()
                        .unwrap_or_default();
                    if let Some(mut f) = self.parse_field(true)? {
                        if f.column_meta.is_none() && f.is_repeated {
                            f.column_meta = infer_documented_storage_meta(&doc_lines);
                        }
                        f.comment = clean_proto_doc_comment(&doc_lines);
                        fields.push(f);
                    }
                }
                Some(_) => {
                    self.next();
                }
                None => break,
            }
        }
        self.eat(&ProtoTok::RBrace);

        out_messages.insert(
            fqn.to_string(),
            ParsedMessage {
                fqn: fqn.to_string(),
                package: package.to_string(),
                comment: msg_comment,
                table_meta,
                fields,
            },
        );
        Ok(())
    }

    fn parse_field(&mut self, allow_label: bool) -> Result<Option<ParsedField>, String> {
        let mut is_optional = false;
        let mut is_repeated = false;
        if allow_label {
            match self.peek() {
                Some(ProtoTok::Ident(lbl)) if lbl == "optional" => {
                    is_optional = true;
                    self.next();
                }
                Some(ProtoTok::Ident(lbl)) if lbl == "repeated" => {
                    is_repeated = true;
                    self.next();
                }
                Some(ProtoTok::Ident(lbl)) if lbl == "required" => {
                    self.next();
                }
                _ => {}
            }
        }

        let (field_type, is_map) = match self.peek() {
            Some(ProtoTok::Ident(id)) if id == "map" => {
                self.next();
                let mut inner_type = "map".to_string();
                if matches!(self.peek(), Some(ProtoTok::LAngle)) {
                    self.skip_balanced(&ProtoTok::LAngle, &ProtoTok::RAngle)?;
                    inner_type = "map<string,string>".to_string();
                }
                (inner_type, true)
            }
            _ => (self.read_dotted_path(), false),
        };
        if field_type.is_empty() {
            self.skip_stmt();
            return Ok(None);
        }

        let Some(ProtoTok::Ident(name)) = self.next() else {
            self.skip_stmt();
            return Ok(None);
        };
        if !self.eat(&ProtoTok::Eq) {
            self.skip_stmt();
            return Ok(None);
        }
        // consume tag number
        let _ = self.next();

        let (column_meta, is_buf_required) = if matches!(self.peek(), Some(ProtoTok::LBracket)) {
            self.parse_field_options()?
        } else {
            (None, false)
        };
        let _ = self.eat(&ProtoTok::Semi);

        Ok(Some(ParsedField {
            field_type,
            name,
            comment: None,
            is_optional,
            is_repeated,
            is_map,
            is_buf_required,
            column_meta,
        }))
    }

    fn parse_file(
        &mut self,
        out_messages: &mut BTreeMap<String, ParsedMessage>,
        out_enums: &mut BTreeMap<String, ParsedEnum>,
    ) -> Result<(), String> {
        let mut package = String::new();
        while let Some(tok) = self.peek().cloned() {
            if self.eat(&ProtoTok::Semi) {
                continue;
            }
            match tok {
                ProtoTok::Ident(kw) if kw == "package" => {
                    self.next();
                    package = self.read_dotted_path();
                    let _ = self.eat(&ProtoTok::Semi);
                }
                ProtoTok::Ident(kw) if kw == "message" => {
                    let doc_lines = self
                        .comments_before
                        .get(self.pos)
                        .cloned()
                        .unwrap_or_default();
                    self.next();
                    if let Some(ProtoTok::Ident(msg_name)) = self.next() {
                        let fqn = if package.is_empty() {
                            msg_name
                        } else {
                            format!("{package}.{msg_name}")
                        };
                        self.parse_message_body(
                            &package,
                            &fqn,
                            clean_proto_doc_comment(&doc_lines),
                            out_messages,
                            out_enums,
                        )?;
                    }
                }
                ProtoTok::Ident(kw) if kw == "enum" => {
                    self.next();
                    if let Some(ProtoTok::Ident(enum_name)) = self.next() {
                        let fqn = if package.is_empty() {
                            enum_name.clone()
                        } else {
                            format!("{package}.{enum_name}")
                        };
                        self.parse_enum_body(&fqn, &enum_name, out_enums)?;
                    } else {
                        self.skip_stmt();
                    }
                }
                ProtoTok::Ident(_) => {
                    self.skip_stmt();
                }
                _ => {
                    self.next();
                }
            }
        }
        Ok(())
    }
}

fn proto_scalar_to_data_type(field_type: &str, is_repeated: bool, is_map: bool) -> DataType {
    if is_map {
        return DataType::Map(Box::new(DataType::String), Box::new(DataType::String));
    }
    let base = match field_type {
        "string" => DataType::String,
        "bool" => DataType::Boolean,
        "int32" | "sint32" | "sfixed32" | "uint32" | "fixed32" => DataType::Int,
        "int64" | "sint64" | "sfixed64" | "uint64" | "fixed64" => DataType::BigInt,
        "float" => DataType::Float,
        "double" => DataType::Double,
        "bytes" => DataType::Binary,
        "google.protobuf.Timestamp" | "Timestamp" => DataType::Timestamp {
            precision: 6,
            tz: TimestampTz::Utc,
        },
        "google.type.Date" | "Date" => DataType::Date,
        _ => DataType::String,
    };
    if is_repeated {
        DataType::Array(Box::new(base))
    } else {
        base
    }
}

fn resolve_message_ref<'a>(
    messages: &'a BTreeMap<String, ParsedMessage>,
    current_msg: &ParsedMessage,
    type_name: &str,
) -> Option<&'a ParsedMessage> {
    if let Some(exact) = messages.get(type_name) {
        return Some(exact);
    }
    let nested_candidate = format!("{}.{type_name}", current_msg.fqn);
    if let Some(found) = messages.get(&nested_candidate) {
        return Some(found);
    }
    if !current_msg.package.is_empty() {
        let pkg_candidate = format!("{}.{type_name}", current_msg.package);
        if let Some(found) = messages.get(&pkg_candidate) {
            return Some(found);
        }
    }
    let suffix = format!(".{type_name}");
    let mut matches = messages
        .iter()
        .filter(|(k, _)| k.ends_with(&suffix))
        .map(|(_, v)| v);
    let first = matches.next()?;
    if matches.next().is_none() {
        Some(first)
    } else {
        None
    }
}

fn message_has_doris_column_options(
    msg: &ParsedMessage,
    messages: &BTreeMap<String, ParsedMessage>,
    visited: &mut BTreeSet<String>,
) -> bool {
    if !visited.insert(msg.fqn.clone()) {
        return false;
    }
    let found = msg.fields.iter().any(|field| {
        let Some(cm) = &field.column_meta else {
            return false;
        };
        if cm.from_legacy_doris_ext || cm.has_doris_specific_fields() {
            return true;
        }
        if cm.inline_nested {
            if let Some(nested) = resolve_message_ref(messages, msg, &field.field_type) {
                return message_has_doris_column_options(nested, messages, visited);
            }
        }
        false
    });
    visited.remove(&msg.fqn);
    found
}

fn resolve_enum_ref<'a>(
    enums: &'a BTreeMap<String, ParsedEnum>,
    current_msg: &ParsedMessage,
    type_name: &str,
) -> Option<&'a ParsedEnum> {
    if let Some(exact) = enums.get(type_name) {
        return Some(exact);
    }
    let nested_candidate = format!("{}.{type_name}", current_msg.fqn);
    if let Some(found) = enums.get(&nested_candidate) {
        return Some(found);
    }
    if !current_msg.package.is_empty() {
        let pkg_candidate = format!("{}.{type_name}", current_msg.package);
        if let Some(found) = enums.get(&pkg_candidate) {
            return Some(found);
        }
    }
    let suffix = format!(".{type_name}");
    let mut matches = enums
        .iter()
        .filter(|(k, _)| k.ends_with(&suffix))
        .map(|(_, v)| v);
    let first = matches.next()?;
    if matches.next().is_none() {
        Some(first)
    } else {
        None
    }
}

fn is_string_backed_type(dt: &DataType) -> bool {
    match dt {
        DataType::String | DataType::VarChar(_) | DataType::Char(_) => true,
        DataType::Array(inner) => is_string_backed_type(inner),
        _ => false,
    }
}

struct ColumnCollectCtx<'a> {
    messages: &'a BTreeMap<String, ParsedMessage>,
    enums: &'a BTreeMap<String, ParsedEnum>,
    for_iceberg: bool,
    unique_keys: &'a mut Vec<String>,
    visited: BTreeSet<String>,
    columns: Vec<ColumnMeta>,
    partition_keys: Vec<String>,
    col_tags: BTreeMap<String, BTreeSet<String>>,
    col_enums: BTreeMap<String, Vec<String>>,
    relations: Vec<SemanticRelation>,
}

fn push_unique_key(keys: &mut Vec<String>, col: &str) {
    let lc = col.trim().to_ascii_lowercase();
    if !lc.is_empty() && !keys.iter().any(|k| k == &lc) {
        keys.push(lc);
    }
}

fn collect_resolved_columns(
    msg: &ParsedMessage,
    include_unannotated_scalars: bool,
    ctx: &mut ColumnCollectCtx<'_>,
) {
    if !ctx.visited.insert(msg.fqn.clone()) {
        return;
    }

    for field in &msg.fields {
        if let Some(cm) = &field.column_meta {
            if cm.inline_nested {
                if let Some(nested) = resolve_message_ref(ctx.messages, msg, &field.field_type) {
                    let include_nested_unannotated = !nested.fields.iter().any(|f| {
                        f.column_meta
                            .as_ref()
                            .is_some_and(ColumnMetaSpec::is_doris_effective)
                    });
                    collect_resolved_columns(nested, include_nested_unannotated, ctx);
                }
                continue;
            }
            if !include_unannotated_scalars && !cm.is_doris_effective() {
                continue;
            }
        } else if !include_unannotated_scalars {
            continue;
        }

        let col_name = field
            .column_meta
            .as_ref()
            .and_then(|c| c.column_name.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| field.name.clone());

        let col_lc = col_name.to_ascii_lowercase();
        let is_unique = field.column_meta.as_ref().is_some_and(|c| c.is_unique_key)
            || ctx.unique_keys.iter().any(|k| k == &col_lc);
        if is_unique {
            push_unique_key(ctx.unique_keys, &col_lc);
        }
        let is_message_type = matches!(
            field.field_type.as_str(),
            "google.protobuf.Timestamp" | "Timestamp" | "google.type.Date" | "Date"
        );
        let inferred_nullable = if is_message_type {
            !is_unique && !field.is_buf_required
        } else {
            field.is_optional && !is_unique
        };
        let nullable = field
            .column_meta
            .as_ref()
            .and_then(|c| c.doris_nullable.or(c.nullable))
            .unwrap_or(inferred_nullable);

        let preferred_str = field.column_meta.as_ref().and_then(|c| {
            if ctx.for_iceberg {
                c.iceberg_type.as_deref().or(c.doris_type.as_deref())
            } else {
                c.doris_type.as_deref().or(c.iceberg_type.as_deref())
            }
        });

        let data_type = preferred_str.and_then(parse_data_type).unwrap_or_else(|| {
            proto_scalar_to_data_type(&field.field_type, field.is_repeated, field.is_map)
        });

        if field
            .column_meta
            .as_ref()
            .is_some_and(|c| c.is_partition_key)
            && !ctx.partition_keys.contains(&col_name)
        {
            ctx.partition_keys.push(col_name.clone());
        }

        if let Some(cm) = &field.column_meta {
            let entry = ctx.col_tags.entry(col_name.clone()).or_default();
            if let Some(cls) = cm
                .classification
                .as_deref()
                .and_then(normalize_classification_tag)
            {
                entry.insert(cls);
            }
            if let Some(rls) = cm
                .rls_dimension
                .as_deref()
                .and_then(normalize_rls_dimension_tag)
            {
                entry.insert(rls);
            }
            for t in &cm.tags {
                let trimmed = t.trim();
                if !trimmed.is_empty() {
                    entry.insert(trimmed.to_string());
                }
            }
            if entry.is_empty() {
                ctx.col_tags.remove(&col_name);
            }
            if let Some(sref) = &cm.semantic_ref {
                ctx.relations.push(SemanticRelation {
                    column: col_name.clone(),
                    target_table: sref.target_table.clone(),
                    target_column: sref.target_column.clone(),
                    cardinality: sref.cardinality.clone(),
                    entity: sref.entity.clone(),
                });
            }
        }

        if is_string_backed_type(&data_type) {
            if let Some(en) = resolve_enum_ref(ctx.enums, msg, &field.field_type) {
                let vals = en.sql_domain_values();
                if !vals.is_empty() {
                    ctx.col_enums.insert(col_name.clone(), vals);
                }
            }
        }

        ctx.columns.push(ColumnMeta {
            name: col_name,
            data_type,
            nullable,
            comment: field.comment.clone(),
            field_id: None,
        });
    }

    ctx.visited.remove(&msg.fqn);
}

fn target_catalogs_for_scope(
    tmeta: &TableMetaSpec,
    vars: &BTreeMap<String, String>,
    options: &ProtoCatalogSyncOptions,
) -> Vec<(Option<String>, Option<String>, StorageKind)> {
    let scope_norm = normalize_database_scope(&tmeta.database_scope);
    let tier_norm = normalize_sync_tier(&tmeta.sync_tier);
    let iceberg_catalog = if !tmeta.iceberg_catalog.trim().is_empty() {
        tmeta.iceberg_catalog.trim().to_ascii_lowercase()
    } else {
        options.iceberg_catalog.to_ascii_lowercase()
    };
    let internal_only = matches!(tier_norm.as_str(), "INTERNAL_ONLY" | "DORIS_INTERNAL_ONLY");
    let iceberg_only = tier_norm == "ICEBERG_ONLY";
    match scope_norm.as_str() {
        "TENANT" => {
            let schema = vars
                .get("TENANT_SLUG")
                .filter(|s| !s.trim().is_empty())
                .map(|slug| format!("tenant_{}", slug.trim()).to_ascii_lowercase())
                .or_else(|| {
                    options
                        .default_schema
                        .as_deref()
                        .map(str::to_ascii_lowercase)
                })
                .or_else(|| Some("tenant".to_string()));
            let mut targets = Vec::new();
            if !iceberg_only {
                targets.push((
                    Some(options.doris_catalog.to_ascii_lowercase()),
                    schema.clone(),
                    StorageKind::DorisInternal,
                ));
            }
            if !internal_only {
                targets.push((Some(iceberg_catalog), schema, StorageKind::Iceberg));
            }
            targets
        }
        "GLOBAL_TERMINOLOGY" => {
            let schema = Some("terminology".to_string());
            if internal_only {
                vec![(
                    Some(options.doris_catalog.to_ascii_lowercase()),
                    schema,
                    StorageKind::DorisInternal,
                )]
            } else {
                vec![(Some(iceberg_catalog), schema, StorageKind::Iceberg)]
            }
        }
        "GLOBAL_TERMINOLOGY_RAG" => vec![(
            Some(options.doris_catalog.to_ascii_lowercase()),
            Some("terminology_rag".to_string()),
            StorageKind::DorisInternal,
        )],
        "GLOBAL_TELEMETRY" => {
            let schema = Some("telemetry".to_string());
            if internal_only {
                vec![(
                    Some(options.doris_catalog.to_ascii_lowercase()),
                    schema,
                    StorageKind::DorisInternal,
                )]
            } else {
                vec![(Some(iceberg_catalog), schema, StorageKind::Iceberg)]
            }
        }
        "GLOBAL_PLATFORM" => {
            let schema = if !tmeta.database_name.trim().is_empty() {
                Some(tmeta.database_name.trim().to_ascii_lowercase())
            } else {
                options
                    .default_schema
                    .as_deref()
                    .map(str::to_ascii_lowercase)
                    .or_else(|| Some("default".to_string()))
            };
            let mut targets = Vec::new();
            if !iceberg_only {
                targets.push((
                    Some(options.doris_catalog.to_ascii_lowercase()),
                    schema.clone(),
                    StorageKind::DorisInternal,
                ));
            }
            if !internal_only {
                targets.push((Some(iceberg_catalog), schema, StorageKind::Iceberg));
            }
            targets
        }
        _ => {
            let schema = options
                .default_schema
                .as_deref()
                .map(str::to_ascii_lowercase)
                .or_else(|| Some("default".to_string()));
            if iceberg_only {
                vec![(Some(iceberg_catalog), schema, StorageKind::Iceberg)]
            } else {
                vec![(
                    Some(options.doris_catalog.to_ascii_lowercase()),
                    schema,
                    StorageKind::DorisInternal,
                )]
            }
        }
    }
}

/// Ingest one or more `.proto` source strings into a `CatalogSnapshot`.
pub fn sync_catalog_from_proto_sources(
    sources: &[&str],
    vars: &BTreeMap<String, String>,
    options: &ProtoCatalogSyncOptions,
) -> Result<CatalogSnapshot, Vec<String>> {
    let mut messages = BTreeMap::new();
    let mut enums = BTreeMap::new();
    let mut errors = Vec::new();

    for src in sources {
        let rendered = interpolate_template_vars(src, vars);
        match lex_proto(&rendered) {
            Ok((toks, comments_before)) => {
                let mut parser = ProtoParser {
                    toks,
                    comments_before,
                    pos: 0,
                };
                if let Err(e) = parser.parse_file(&mut messages, &mut enums) {
                    errors.push(e);
                }
            }
            Err(e) => errors.push(e),
        }
    }

    if !errors.is_empty() {
        return Err(errors);
    }

    let metalake = options
        .default_metalake
        .as_deref()
        .map(str::to_ascii_lowercase);
    let mut tables = BTreeMap::new();

    for msg in messages.values() {
        let Some(tmeta) = &msg.table_meta else {
            continue;
        };
        if tmeta.table_name.trim().is_empty() {
            continue;
        }
        if !tmeta.has_doris_specific_fields()
            && !message_has_doris_column_options(msg, &messages, &mut BTreeSet::new())
        {
            continue;
        }
        let include_unannotated = !msg.fields.iter().any(|f| {
            f.column_meta
                .as_ref()
                .is_some_and(ColumnMetaSpec::is_doris_effective)
        });

        let mut tags = BTreeSet::new();
        tags.insert("source:proto".to_string());
        if !tmeta.writer_service.trim().is_empty() {
            tags.insert(format!("writer:{}", tmeta.writer_service.trim()));
        }
        for reader in &tmeta.reader_services {
            if !reader.trim().is_empty() {
                tags.insert(format!("reader:{}", reader.trim()));
            }
        }
        if !tmeta.sync_tier.trim().is_empty() {
            tags.insert(format!("sync_tier:{}", tmeta.sync_tier.trim()));
        }
        for t in &tmeta.tags {
            let trimmed = t.trim();
            if !trimmed.is_empty() {
                tags.insert(trimmed.to_string());
            }
        }

        let mut unique_keys: Vec<String> = Vec::new();
        for col in &tmeta.unique_key_columns {
            push_unique_key(&mut unique_keys, col);
        }

        let targets = target_catalogs_for_scope(tmeta, vars, options);
        for (catalog, schema, storage) in targets {
            let mut table_unique_keys = unique_keys.clone();
            let mut ctx = ColumnCollectCtx {
                messages: &messages,
                enums: &enums,
                for_iceberg: storage == StorageKind::Iceberg,
                unique_keys: &mut table_unique_keys,
                visited: BTreeSet::new(),
                columns: Vec::new(),
                partition_keys: tmeta.partition_by_columns.clone(),
                col_tags: BTreeMap::new(),
                col_enums: BTreeMap::new(),
                relations: tmeta.foreign_keys.clone(),
            };
            collect_resolved_columns(msg, include_unannotated, &mut ctx);
            let columns = ctx.columns;
            let partition_keys = ctx.partition_keys;
            let col_tags = ctx.col_tags;
            let col_enums = ctx.col_enums;
            let relations = ctx.relations;
            let mut properties = BTreeMap::new();
            if !table_unique_keys.is_empty() {
                let joined: Vec<&str> = table_unique_keys.iter().map(String::as_str).collect();
                properties.insert("unique_key_columns".to_string(), joined.join(","));
            }

            let canonical = CanonicalTableRef {
                metalake: metalake.clone(),
                catalog,
                schema,
                table: tmeta.table_name.trim().to_ascii_lowercase(),
            };
            let mut tbl_meta = TableMeta {
                table: canonical.clone(),
                storage,
                columns,
                partition_keys,
                properties,
                tags: tags.clone(),
                upstream_version: None,
            };
            if let Some(comm) = &msg.comment {
                tbl_meta.set_comment(comm.clone());
            }
            if let Some(dom) = &tmeta.domain {
                tbl_meta.set_domain(dom.clone());
            }
            if !relations.is_empty() {
                tbl_meta.set_relations(&relations);
            }
            for (col, ctags) in &col_tags {
                tbl_meta.set_column_tags(col, ctags);
            }
            for (col, evals) in &col_enums {
                tbl_meta.set_column_enum_values(col, evals);
            }
            tables.insert(canonical, tbl_meta);
        }
    }

    Ok(CatalogSnapshot { tables })
}

fn collect_proto_files_sorted(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries = fs::read_dir(dir)
        .map_err(|e| format!("failed to read directory `{}`: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("failed to inspect `{}`: {e}", dir.display()))?;
        let path = entry.path();
        if path.is_dir() {
            collect_proto_files_sorted(&path, out)?;
        } else if path.extension().is_some_and(|e| e == "proto") {
            out.push(path);
        }
    }
    Ok(())
}

/// Ingest multiple offline `.proto` directories/files into a unified `CatalogSnapshot`.
/// Cross-file nested messages (like `inline_nested: true` referencing a message in another file)
/// are resolved in a unified two-pass index.
pub fn sync_catalog_from_proto_dirs(
    paths: &[&Path],
    vars: &BTreeMap<String, String>,
    options: &ProtoCatalogSyncOptions,
) -> Result<CatalogSnapshot, Vec<String>> {
    let mut files = Vec::new();
    for path in paths {
        if path.is_file() {
            files.push(path.to_path_buf());
        } else if path.is_dir() {
            let mut collected = Vec::new();
            collect_proto_files_sorted(path, &mut collected).map_err(|e| vec![e])?;
            collected.sort();
            files.extend(collected);
        } else {
            return Err(vec![format!(
                "Proto path `{}` does not exist",
                path.display()
            )]);
        }
    }

    let mut contents = Vec::with_capacity(files.len());
    let mut errors = Vec::new();
    for file in files {
        match fs::read_to_string(&file) {
            Ok(s) => contents.push(s),
            Err(e) => errors.push(format!("failed to read `{}`: {e}", file.display())),
        }
    }
    if !errors.is_empty() {
        return Err(errors);
    }

    let refs: Vec<&str> = contents.iter().map(String::as_str).collect();
    sync_catalog_from_proto_sources(&refs, vars, options)
}

/// Ingest an offline directory (or single `.proto` file) into a `CatalogSnapshot`.
pub fn sync_catalog_from_proto_dir(
    path: &Path,
    vars: &BTreeMap<String, String>,
    options: &ProtoCatalogSyncOptions,
) -> Result<CatalogSnapshot, Vec<String>> {
    sync_catalog_from_proto_dirs(&[path], vars, options)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn global_telemetry_honors_internal_only_sync_tier() {
        let proto = r#"
syntax = "proto3";
package azra.telemetry.v1;

message ModelEvalTelemetry {
  option (azra.common.v1.table_meta) = {
    table_name: "model_eval_telemetry"
    database_scope: LAKEHOUSE_DATABASE_SCOPE_GLOBAL_TELEMETRY
    sync_tier: LAKEHOUSE_SYNC_TIER_INTERNAL_ONLY
  };
  string eval_id = 1 [(azra.common.v1.column_meta) = {
    doris_type: "VARCHAR(64)"
    iceberg_type: "STRING"
    nullable: false
  }];
}
"#;
        let snap = sync_catalog_from_proto_sources(
            &[proto],
            &BTreeMap::new(),
            &ProtoCatalogSyncOptions::default(),
        )
        .expect("global telemetry internal-only proto syncs");

        let doris_key = CanonicalTableRef {
            metalake: None,
            catalog: Some("internal".to_string()),
            schema: Some("telemetry".to_string()),
            table: "model_eval_telemetry".to_string(),
        };
        let ice_key = CanonicalTableRef {
            metalake: None,
            catalog: Some("azra_lake".to_string()),
            schema: Some("telemetry".to_string()),
            table: "model_eval_telemetry".to_string(),
        };
        let tbl = snap
            .tables
            .get(&doris_key)
            .expect("internal.telemetry.model_eval_telemetry present");
        assert_eq!(tbl.storage, StorageKind::DorisInternal);
        assert!(!snap.tables.contains_key(&ice_key));
    }

    #[test]
    fn global_telemetry_defaults_to_iceberg_when_not_internal_only() {
        let proto = r#"
syntax = "proto3";
package azra.telemetry.v1;

message MonthlyTelemetry {
  option (azra.common.v1.table_meta) = {
    table_name: "monthly_telemetry"
    database_scope: LAKEHOUSE_DATABASE_SCOPE_GLOBAL_TELEMETRY
    sync_tier: LAKEHOUSE_SYNC_TIER_MONTHLY_PARTITIONED
  };
  string event_id = 1 [(azra.common.v1.column_meta) = {
    doris_type: "VARCHAR(64)"
    iceberg_type: "STRING"
    nullable: false
  }];
}

message UnspecifiedTierTelemetry {
  option (azra.common.v1.table_meta) = {
    table_name: "unspecified_tier_telemetry"
    database_scope: LAKEHOUSE_DATABASE_SCOPE_GLOBAL_TELEMETRY
  };
  string event_id = 1 [(azra.common.v1.column_meta) = {
    doris_type: "VARCHAR(64)"
    iceberg_type: "STRING"
    nullable: false
  }];
}
"#;
        let snap = sync_catalog_from_proto_sources(
            &[proto],
            &BTreeMap::new(),
            &ProtoCatalogSyncOptions::default(),
        )
        .expect("global telemetry iceberg proto syncs");

        for table_name in ["monthly_telemetry", "unspecified_tier_telemetry"] {
            let ice_key = CanonicalTableRef {
                metalake: None,
                catalog: Some("azra_lake".to_string()),
                schema: Some("telemetry".to_string()),
                table: table_name.to_string(),
            };
            let doris_key = CanonicalTableRef {
                metalake: None,
                catalog: Some("internal".to_string()),
                schema: Some("telemetry".to_string()),
                table: table_name.to_string(),
            };
            let tbl = snap
                .tables
                .get(&ice_key)
                .unwrap_or_else(|| panic!("azra_lake.telemetry.{table_name} present"));
            assert_eq!(tbl.storage, StorageKind::Iceberg);
            assert!(!snap.tables.contains_key(&doris_key));
        }
    }
}
