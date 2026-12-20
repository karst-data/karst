//! Pure-Rust Atlas HCL (`schema.hcl`) importer for PostgreSQL / CNPG `CatalogSnapshot` loading.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use karst_semantics::{
    parse_data_type, CanonicalTableRef, CatalogSnapshot, ColumnMeta, DataType, SemanticRelation,
    StorageKind, TableMeta,
};
use karst_syntax::interpolate_template_vars;

/// Options controlling Atlas HCL schema ingestion (`catalog-sync --atlas-hcl-dir`).
#[derive(Debug, Clone)]
pub struct AtlasHclSyncOptions {
    pub default_metalake: Option<String>,
    pub default_catalog: Option<String>,
    pub default_schema: Option<String>,
    pub tenant_schema_prefix: Option<String>,
    pub storage: StorageKind,
}

impl Default for AtlasHclSyncOptions {
    fn default() -> Self {
        Self {
            default_metalake: None,
            default_catalog: Some("clinical_oltp".to_string()),
            default_schema: None,
            tenant_schema_prefix: None,
            storage: StorageKind::Jdbc,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum HclTok {
    Ident(String),
    Str(String),
    LBrace,
    RBrace,
    LParen,
    RParen,
    LBracket,
    RBracket,
    Eq,
    Comma,
    Dot,
}

fn lex_hcl(src: &str) -> Result<Vec<HclTok>, String> {
    let bytes = src.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut out = Vec::new();

    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Line comments: `# ...` or `// ...`
        if b == b'#' || (b == b'/' && i + 1 < len && bytes[i + 1] == b'/') {
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Block comments: `/* ... */`
        if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < len && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(len);
            continue;
        }
        // Quoted string `"..."`
        if b == b'"' {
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
                } else if c == b'"' {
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
                return Err("unterminated string literal in HCL".to_string());
            }
            out.push(HclTok::Str(s));
            continue;
        }
        match b {
            b'{' => {
                out.push(HclTok::LBrace);
                i += 1;
            }
            b'}' => {
                out.push(HclTok::RBrace);
                i += 1;
            }
            b'(' => {
                out.push(HclTok::LParen);
                i += 1;
            }
            b')' => {
                out.push(HclTok::RParen);
                i += 1;
            }
            b'[' => {
                out.push(HclTok::LBracket);
                i += 1;
            }
            b']' => {
                out.push(HclTok::RBracket);
                i += 1;
            }
            b'=' => {
                out.push(HclTok::Eq);
                i += 1;
            }
            b',' => {
                out.push(HclTok::Comma);
                i += 1;
            }
            b'.' => {
                out.push(HclTok::Dot);
                i += 1;
            }
            _ if b.is_ascii_alphanumeric() || b == b'_' => {
                let start = i;
                while i < len
                    && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'-')
                {
                    i += 1;
                }
                out.push(HclTok::Ident(src[start..i].to_string()));
            }
            _ => {
                // Skip other punctuation (e.g. unary operators inside expressions).
                let ch = src[i..].chars().next().unwrap_or('\0');
                i += ch.len_utf8();
            }
        }
    }

    Ok(out)
}

struct HclParser {
    toks: Vec<HclTok>,
    pos: usize,
}

impl HclParser {
    fn peek(&self) -> Option<&HclTok> {
        self.toks.get(self.pos)
    }

    fn peek_at(&self, offset: usize) -> Option<&HclTok> {
        self.toks.get(self.pos + offset)
    }

    fn next(&mut self) -> Option<HclTok> {
        let tok = self.toks.get(self.pos).cloned();
        if tok.is_some() {
            self.pos += 1;
        }
        tok
    }

    fn expect_lbrace(&mut self) -> Result<(), String> {
        match self.next() {
            Some(HclTok::LBrace) => Ok(()),
            other => Err(format!("expected `{{` in HCL, found {other:?}")),
        }
    }

    fn skip_braced_block(&mut self) -> Result<(), String> {
        self.expect_lbrace()?;
        let mut depth = 1usize;
        while depth > 0 {
            match self.next() {
                Some(HclTok::LBrace) => depth += 1,
                Some(HclTok::RBrace) => depth -= 1,
                Some(_) => {}
                None => return Err("unexpected EOF while skipping HCL block".to_string()),
            }
        }
        Ok(())
    }

    fn skip_paren_group(&mut self) -> Result<Vec<HclTok>, String> {
        match self.next() {
            Some(HclTok::LParen) => {}
            other => return Err(format!("expected `(` in HCL, found {other:?}")),
        }
        let mut inner = Vec::new();
        let mut depth = 1usize;
        while depth > 0 {
            match self.next() {
                Some(HclTok::LParen) => {
                    depth += 1;
                    inner.push(HclTok::LParen);
                }
                Some(HclTok::RParen) => {
                    depth -= 1;
                    if depth > 0 {
                        inner.push(HclTok::RParen);
                    }
                }
                Some(tok) => inner.push(tok),
                None => return Err("unexpected EOF while reading `(...)` in HCL".to_string()),
            }
        }
        Ok(inner)
    }

    fn skip_bracket_group(&mut self) -> Result<(), String> {
        match self.next() {
            Some(HclTok::LBracket) => {}
            other => return Err(format!("expected `[` in HCL, found {other:?}")),
        }
        let mut depth = 1usize;
        while depth > 0 {
            match self.next() {
                Some(HclTok::LBracket) => depth += 1,
                Some(HclTok::RBracket) => depth -= 1,
                Some(_) => {}
                None => return Err("unexpected EOF while skipping `[...]` in HCL".to_string()),
            }
        }
        Ok(())
    }

    fn skip_attr_value(&mut self) -> Result<(), String> {
        match self.peek() {
            Some(HclTok::LBrace) => self.skip_braced_block(),
            Some(HclTok::LBracket) => self.skip_bracket_group(),
            Some(HclTok::LParen) => {
                let _ = self.skip_paren_group()?;
                Ok(())
            }
            Some(HclTok::Str(_)) => {
                self.next();
                Ok(())
            }
            Some(HclTok::Ident(_)) => {
                self.next();
                loop {
                    match self.peek() {
                        Some(HclTok::Dot) => {
                            self.next();
                            if matches!(self.peek(), Some(HclTok::Ident(_))) {
                                self.next();
                            }
                        }
                        Some(HclTok::LParen) => {
                            let _ = self.skip_paren_group()?;
                        }
                        Some(HclTok::LBracket) => {
                            self.skip_bracket_group()?;
                        }
                        _ => break,
                    }
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn parse_schema_ref(&mut self) -> Result<Option<String>, String> {
        match self.peek().cloned() {
            Some(HclTok::Str(s)) => {
                self.next();
                Ok(Some(s))
            }
            Some(HclTok::Ident(first)) => {
                self.next();
                if matches!(self.peek(), Some(HclTok::Dot)) {
                    self.next();
                    if let Some(HclTok::Ident(second)) = self.next() {
                        if first.eq_ignore_ascii_case("schema") {
                            return Ok(Some(second));
                        }
                        return Ok(Some(second));
                    }
                }
                Ok(Some(first))
            }
            _ => {
                self.skip_attr_value()?;
                Ok(None)
            }
        }
    }

    fn parse_column_type(&mut self) -> Result<DataType, String> {
        let type_str = match self.peek().cloned() {
            Some(HclTok::Ident(id)) if id.eq_ignore_ascii_case("sql") => {
                self.next();
                if matches!(self.peek(), Some(HclTok::LParen)) {
                    let inner = self.skip_paren_group()?;
                    match inner.as_slice() {
                        [HclTok::Str(s)] => s.clone(),
                        _ => inner
                            .iter()
                            .filter_map(|t| match t {
                                HclTok::Ident(v) | HclTok::Str(v) => Some(v.as_str()),
                                _ => None,
                            })
                            .collect::<Vec<_>>()
                            .join(" "),
                    }
                } else {
                    id
                }
            }
            Some(HclTok::Ident(id)) => {
                self.next();
                let mut raw = id;
                if matches!(self.peek(), Some(HclTok::LParen)) {
                    let inner = self.skip_paren_group()?;
                    let args: Vec<String> = inner
                        .into_iter()
                        .filter_map(|t| match t {
                            HclTok::Ident(s) | HclTok::Str(s) => Some(s),
                            HclTok::Comma => Some(",".to_string()),
                            _ => None,
                        })
                        .collect();
                    raw.push('(');
                    raw.push_str(&args.join(" "));
                    raw.push(')');
                }
                raw
            }
            Some(HclTok::Str(s)) => {
                self.next();
                s
            }
            _ => {
                self.skip_attr_value()?;
                "STRING".to_string()
            }
        };
        Ok(parse_data_type(&type_str).unwrap_or(DataType::String))
    }

    fn parse_column_block(&mut self, col_name: String) -> Result<ColumnMeta, String> {
        self.expect_lbrace()?;
        let mut data_type = DataType::String;
        let mut nullable = true;
        let mut comment = None;

        while let Some(tok) = self.peek().cloned() {
            match tok {
                HclTok::RBrace => {
                    self.next();
                    break;
                }
                HclTok::Ident(key) if matches!(self.peek_at(1), Some(HclTok::Eq)) => {
                    self.next();
                    self.next(); // `=`
                    match key.as_str() {
                        "type" => {
                            data_type = self.parse_column_type()?;
                        }
                        "null" => match self.next() {
                            Some(HclTok::Ident(v)) => {
                                nullable = !v.eq_ignore_ascii_case("false");
                            }
                            _ => self.skip_attr_value()?,
                        },
                        "comment" => match self.next() {
                            Some(HclTok::Str(s)) => comment = Some(s),
                            _ => self.skip_attr_value()?,
                        },
                        _ => self.skip_attr_value()?,
                    }
                }
                HclTok::Ident(_) => {
                    self.next();
                    while !matches!(self.peek(), Some(HclTok::LBrace | HclTok::RBrace) | None) {
                        self.next();
                    }
                    if matches!(self.peek(), Some(HclTok::LBrace)) {
                        self.skip_braced_block()?;
                    }
                }
                _ => {
                    self.next();
                }
            }
        }

        Ok(ColumnMeta {
            name: col_name,
            data_type,
            nullable,
            comment,
            field_id: None,
        })
    }

    fn parse_hcl_ref_list(&mut self) -> Result<Vec<Vec<String>>, String> {
        if !matches!(self.peek(), Some(HclTok::LBracket)) {
            self.skip_attr_value()?;
            return Ok(Vec::new());
        }
        self.next(); // `[`
        let mut items = Vec::new();
        let mut current = Vec::new();
        while let Some(tok) = self.peek().cloned() {
            match tok {
                HclTok::RBracket => {
                    self.next();
                    if !current.is_empty() {
                        items.push(std::mem::take(&mut current));
                    }
                    break;
                }
                HclTok::Comma => {
                    self.next();
                    if !current.is_empty() {
                        items.push(std::mem::take(&mut current));
                    }
                }
                HclTok::Dot => {
                    self.next();
                }
                HclTok::Ident(s) | HclTok::Str(s) => {
                    self.next();
                    current.push(s);
                }
                HclTok::LBracket => {
                    self.skip_bracket_group()?;
                }
                HclTok::LBrace => {
                    self.skip_braced_block()?;
                }
                _ => {
                    self.next();
                }
            }
        }
        Ok(items)
    }

    fn parse_foreign_key_block(&mut self) -> Result<Vec<SemanticRelation>, String> {
        while !matches!(self.peek(), Some(HclTok::LBrace | HclTok::RBrace) | None) {
            self.next();
        }
        if !matches!(self.peek(), Some(HclTok::LBrace)) {
            return Ok(Vec::new());
        }
        self.expect_lbrace()?;
        let mut local_cols: Vec<String> = Vec::new();
        let mut ref_targets: Vec<(String, String)> = Vec::new();

        while let Some(tok) = self.peek().cloned() {
            match tok {
                HclTok::RBrace => {
                    self.next();
                    break;
                }
                HclTok::Ident(key) if matches!(self.peek_at(1), Some(HclTok::Eq)) => {
                    self.next();
                    self.next(); // `=`
                    match key.as_str() {
                        "columns" => {
                            for path in self.parse_hcl_ref_list()? {
                                if let Some(last) = path.last() {
                                    local_cols.push(last.clone());
                                }
                            }
                        }
                        "ref_columns" => {
                            for path in self.parse_hcl_ref_list()? {
                                // e.g. ["table", "patients", "column", "id"]
                                // or ["table", "public", "patients", "column", "id"]
                                if let Some(col_pos) = path.iter().rposition(|p| p == "column") {
                                    if let Some(target_col) = path.get(col_pos + 1) {
                                        let tbl_slice =
                                            if path.first().is_some_and(|p| p == "table") {
                                                &path[1..col_pos]
                                            } else {
                                                &path[..col_pos]
                                            };
                                        if !tbl_slice.is_empty() {
                                            ref_targets
                                                .push((tbl_slice.join("."), target_col.clone()));
                                        }
                                    }
                                } else if path.len() >= 2 {
                                    let target_col = path[path.len() - 1].clone();
                                    let target_tbl = path[..path.len() - 1].join(".");
                                    ref_targets.push((target_tbl, target_col));
                                }
                            }
                        }
                        _ => self.skip_attr_value()?,
                    }
                }
                HclTok::Ident(_) => {
                    self.next();
                    while !matches!(self.peek(), Some(HclTok::LBrace | HclTok::RBrace) | None) {
                        self.next();
                    }
                    if matches!(self.peek(), Some(HclTok::LBrace)) {
                        self.skip_braced_block()?;
                    }
                }
                _ => {
                    self.next();
                }
            }
        }

        let mut out = Vec::new();
        for (col, (target_table, target_column)) in local_cols.into_iter().zip(ref_targets) {
            out.push(SemanticRelation {
                column: col,
                target_table,
                target_column,
                cardinality: "N:1".to_string(),
                entity: None,
            });
        }
        Ok(out)
    }

    #[allow(clippy::type_complexity)]
    fn parse_table_block(
        &mut self,
    ) -> Result<
        (
            Option<String>,
            Option<String>,
            Vec<ColumnMeta>,
            Vec<SemanticRelation>,
        ),
        String,
    > {
        self.expect_lbrace()?;
        let mut schema_name = None;
        let mut table_comment = None;
        let mut columns = Vec::new();
        let mut relations = Vec::new();

        while let Some(tok) = self.peek().cloned() {
            match tok {
                HclTok::RBrace => {
                    self.next();
                    break;
                }
                HclTok::Ident(key) if matches!(self.peek_at(1), Some(HclTok::Eq)) => {
                    self.next();
                    self.next(); // `=`
                    if key == "schema" {
                        schema_name = self.parse_schema_ref()?;
                    } else if key == "comment" {
                        match self.next() {
                            Some(HclTok::Str(s)) => table_comment = Some(s),
                            _ => self.skip_attr_value()?,
                        }
                    } else {
                        self.skip_attr_value()?;
                    }
                }
                HclTok::Ident(block_kw) => {
                    self.next();
                    if block_kw == "column" {
                        if let Some(HclTok::Str(col_name)) = self.next() {
                            columns.push(self.parse_column_block(col_name)?);
                            continue;
                        }
                    } else if block_kw == "foreign_key" {
                        relations.extend(self.parse_foreign_key_block()?);
                        continue;
                    }
                    while !matches!(self.peek(), Some(HclTok::LBrace | HclTok::RBrace) | None) {
                        self.next();
                    }
                    if matches!(self.peek(), Some(HclTok::LBrace)) {
                        self.skip_braced_block()?;
                    }
                }
                _ => {
                    self.next();
                }
            }
        }

        Ok((schema_name, table_comment, columns, relations))
    }
}

fn resolve_hcl_schema(
    raw_schema: Option<String>,
    vars: &BTreeMap<String, String>,
    options: &AtlasHclSyncOptions,
) -> Option<String> {
    let schema = raw_schema.map(|s| s.to_ascii_lowercase()).or_else(|| {
        options
            .default_schema
            .as_deref()
            .map(str::to_ascii_lowercase)
    });
    match schema.as_deref() {
        Some("tenant") => {
            if let Some(slug) = vars.get("TENANT_SLUG").filter(|s| !s.trim().is_empty()) {
                let prefix = options.tenant_schema_prefix.as_deref().unwrap_or("tenant_");
                Some(format!("{prefix}{}", slug.trim()).to_ascii_lowercase())
            } else {
                Some("tenant".to_string())
            }
        }
        _ => schema,
    }
}

/// Ingest an Atlas HCL (`schema.hcl`) source string into a `CatalogSnapshot`.
pub fn sync_catalog_from_atlas_hcl_str(
    hcl_source: &str,
    vars: &BTreeMap<String, String>,
    options: &AtlasHclSyncOptions,
) -> Result<CatalogSnapshot, Vec<String>> {
    let rendered = interpolate_template_vars(hcl_source, vars);
    let toks = lex_hcl(&rendered).map_err(|e| vec![e])?;
    let mut parser = HclParser { toks, pos: 0 };

    let mut tables = BTreeMap::new();
    let metalake = options
        .default_metalake
        .as_deref()
        .map(str::to_ascii_lowercase);
    let catalog = options
        .default_catalog
        .as_deref()
        .map(str::to_ascii_lowercase);

    while let Some(tok) = parser.peek().cloned() {
        match tok {
            HclTok::Ident(kw) if matches!(parser.peek_at(1), Some(HclTok::Eq)) => {
                let _ = kw;
                parser.next();
                parser.next();
                parser.skip_attr_value().map_err(|e| vec![e])?;
            }
            HclTok::Ident(block_kw) => {
                parser.next();
                if block_kw == "table" {
                    let Some(HclTok::Str(tbl_name)) = parser.next() else {
                        return Err(vec![
                            "atlas hcl: expected string table name after `table`".to_string()
                        ]);
                    };
                    let (raw_schema, table_comment, columns, relations) =
                        parser.parse_table_block().map_err(|e| vec![e])?;
                    let schema = resolve_hcl_schema(raw_schema, vars, options);
                    let canonical = CanonicalTableRef {
                        metalake: metalake.clone(),
                        catalog: catalog.clone(),
                        schema,
                        table: tbl_name.to_ascii_lowercase(),
                    };
                    let mut tags = BTreeSet::new();
                    tags.insert("source:atlas_hcl".to_string());
                    let mut tmeta = TableMeta {
                        table: canonical.clone(),
                        storage: options.storage,
                        columns,
                        partition_keys: Vec::new(),
                        properties: BTreeMap::new(),
                        tags,
                        upstream_version: None,
                    };
                    if let Some(comm) = table_comment {
                        tmeta.set_comment(comm);
                    }
                    if !relations.is_empty() {
                        tmeta.set_relations(&relations);
                    }
                    tables.insert(canonical, tmeta);
                } else {
                    while !matches!(parser.peek(), Some(HclTok::LBrace) | None) {
                        parser.next();
                    }
                    if matches!(parser.peek(), Some(HclTok::LBrace)) {
                        parser.skip_braced_block().map_err(|e| vec![e])?;
                    }
                }
            }
            _ => {
                parser.next();
            }
        }
    }

    Ok(CatalogSnapshot { tables })
}

fn collect_hcl_files_sorted(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), String> {
    let entries = fs::read_dir(dir)
        .map_err(|e| format!("failed to read directory `{}`: {e}", dir.display()))?;
    for entry in entries {
        let entry = entry.map_err(|e| format!("failed to inspect `{}`: {e}", dir.display()))?;
        let path = entry.path();
        if path.is_dir() {
            collect_hcl_files_sorted(&path, out)?;
        } else if path.extension().is_some_and(|e| e == "hcl")
            && path.file_name().is_some_and(|n| n != "atlas.hcl")
        {
            out.push(path);
        }
    }
    Ok(())
}

/// Ingest an offline directory (or single `.hcl` file) of Atlas HCL schemas.
pub fn sync_catalog_from_atlas_hcl_dir(
    path: &Path,
    vars: &BTreeMap<String, String>,
    options: &AtlasHclSyncOptions,
) -> Result<CatalogSnapshot, Vec<String>> {
    let files = if path.is_file() {
        vec![path.to_path_buf()]
    } else if path.is_dir() {
        let mut collected = Vec::new();
        collect_hcl_files_sorted(path, &mut collected).map_err(|e| vec![e])?;
        collected.sort();
        collected
    } else {
        return Err(vec![format!(
            "Atlas HCL path `{}` does not exist",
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
        match sync_catalog_from_atlas_hcl_str(&src, vars, options) {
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

/// Ingest multiple offline Atlas HCL directories/files in argument order.
pub fn sync_catalog_from_atlas_hcl_dirs(
    paths: &[&Path],
    vars: &BTreeMap<String, String>,
    options: &AtlasHclSyncOptions,
) -> Result<CatalogSnapshot, Vec<String>> {
    let mut merged = BTreeMap::new();
    let mut errors = Vec::new();
    for path in paths {
        match sync_catalog_from_atlas_hcl_dir(path, vars, options) {
            Ok(snap) => {
                for (k, v) in snap.tables {
                    merged.insert(k, v);
                }
            }
            Err(errs) => errors.extend(errs),
        }
    }
    if !errors.is_empty() {
        return Err(errors);
    }
    Ok(CatalogSnapshot { tables: merged })
}
