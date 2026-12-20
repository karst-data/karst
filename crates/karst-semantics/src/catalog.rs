//! 4-part catalog resolution and frozen `CatalogSnapshot` / `CatalogProvider` contracts.

use std::collections::{BTreeMap, BTreeSet};

use karst_syntax::ast::TableRef;

use crate::types::DataType;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CanonicalTableRef {
    pub metalake: Option<String>,
    pub catalog: Option<String>,
    pub schema: Option<String>,
    pub table: String,
}

/// Lowercase SQL identifiers while preserving exact variable casing inside `${VAR}` placeholders.
#[must_use]
pub fn lowercase_preserving_template_vars(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'$' && bytes.get(i + 1) == Some(&b'{') {
            if let Some(first) = bytes.get(i + 2).copied() {
                if first.is_ascii_alphabetic() || first == b'_' {
                    let mut j = i + 3;
                    while j < bytes.len() && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_')
                    {
                        j += 1;
                    }
                    if bytes.get(j) == Some(&b'}') {
                        out.push_str(&s[i..=j]);
                        i = j + 1;
                        continue;
                    }
                }
            }
        }
        let ch = s[i..].chars().next().unwrap_or('\0');
        out.push(ch.to_ascii_lowercase());
        i += ch.len_utf8();
    }
    out
}

impl CanonicalTableRef {
    /// Resolve a 1..=4 part AST `TableRef` using optional environment defaults.
    #[must_use]
    pub fn resolve(
        tr: &TableRef,
        default_metalake: Option<&str>,
        default_catalog: Option<&str>,
        default_schema: Option<&str>,
    ) -> Option<Self> {
        let norm = |s: &str, quoted: bool| {
            if quoted {
                s.to_string()
            } else {
                lowercase_preserving_template_vars(s)
            }
        };

        let parts: Vec<String> = tr.parts.iter().map(|p| norm(&p.value, p.quoted)).collect();

        match parts.as_slice() {
            [t] => Some(Self {
                metalake: default_metalake.map(str::to_string),
                catalog: default_catalog.map(str::to_string),
                schema: default_schema.map(str::to_string),
                table: t.clone(),
            }),
            [s, t] => Some(Self {
                metalake: default_metalake.map(str::to_string),
                catalog: default_catalog.map(str::to_string),
                schema: Some(s.clone()),
                table: t.clone(),
            }),
            [c, s, t] => Some(Self {
                metalake: default_metalake.map(str::to_string),
                catalog: Some(c.clone()),
                schema: Some(s.clone()),
                table: t.clone(),
            }),
            [m, c, s, t] => Some(Self {
                metalake: Some(m.clone()),
                catalog: Some(c.clone()),
                schema: Some(s.clone()),
                table: t.clone(),
            }),
            _ => None,
        }
    }

    #[must_use]
    pub fn display_fqn(&self) -> String {
        [
            self.metalake.as_deref(),
            self.catalog.as_deref(),
            self.schema.as_deref(),
            Some(self.table.as_str()),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(".")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageKind {
    DorisInternal,
    Iceberg,
    Hive,
    Paimon,
    Jdbc,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SemanticRelation {
    pub column: String,
    pub target_table: String,
    pub target_column: String,
    pub cardinality: String,
    pub entity: Option<String>,
}

impl SemanticRelation {
    #[must_use]
    pub fn encode(&self) -> String {
        let card = if self.cardinality.trim().is_empty() {
            "N:1"
        } else {
            self.cardinality.trim()
        };
        match self
            .entity
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(ent) => format!(
                "{}->{}.{}({card})[entity={ent}]",
                self.column.trim(),
                self.target_table.trim(),
                self.target_column.trim()
            ),
            None => format!(
                "{}->{}.{}({card})",
                self.column.trim(),
                self.target_table.trim(),
                self.target_column.trim()
            ),
        }
    }

    /// Parse either canonical `col->target_tbl.target_col(N:1)[entity=foo]` or flexible
    /// `@karst.rel` syntax `col -> target_tbl.target_col [N:1] [entity=foo]`.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        let (lhs, rhs_raw) = trimmed.split_once("->")?;
        let column = lhs.trim().to_string();
        if column.is_empty() {
            return None;
        }

        let mut rest = rhs_raw.trim().to_string();
        let mut entity: Option<String> = None;
        let mut cardinality: Option<String> = None;

        // Extract trailing `[...]` or `(...)` or whitespace tokens.
        loop {
            let r = rest.trim_end();
            if let Some(open_bracket) = r.rfind('[') {
                if r.ends_with(']') && open_bracket > 0 {
                    let inner = r[open_bracket + 1..r.len() - 1].trim();
                    if let Some(ent) = inner.strip_prefix("entity=") {
                        let e = ent.trim();
                        if !e.is_empty() {
                            entity = Some(e.to_string());
                        }
                    } else if !inner.is_empty() && cardinality.is_none() {
                        cardinality = Some(inner.to_string());
                    }
                    rest = r[..open_bracket].to_string();
                    continue;
                }
            }
            if let Some(open_paren) = r.rfind('(') {
                if r.ends_with(')') && open_paren > 0 {
                    let inner = r[open_paren + 1..r.len() - 1].trim();
                    if let Some(ent) = inner.strip_prefix("entity=") {
                        let e = ent.trim();
                        if !e.is_empty() {
                            entity = Some(e.to_string());
                        }
                    } else if !inner.is_empty() && cardinality.is_none() {
                        cardinality = Some(inner.to_string());
                    }
                    rest = r[..open_paren].to_string();
                    continue;
                }
            }
            break;
        }

        let mut tokens = rest.split_whitespace();
        let target_spec = tokens.next()?;
        for tok in tokens {
            let clean = tok.trim_matches(|c| c == '(' || c == ')' || c == '[' || c == ']');
            if let Some(ent) = clean.strip_prefix("entity=") {
                if !ent.trim().is_empty() {
                    entity = Some(ent.trim().to_string());
                }
            } else if !clean.is_empty() && cardinality.is_none() {
                cardinality = Some(clean.to_string());
            }
        }

        let (target_table_raw, target_col_raw) = target_spec.rsplit_once('.')?;
        let target_table = target_table_raw.trim().to_string();
        let target_column = target_col_raw.trim().to_string();
        if target_table.is_empty() || target_column.is_empty() {
            return None;
        }

        Some(Self {
            column,
            target_table,
            target_column,
            cardinality: cardinality.unwrap_or_else(|| "N:1".to_string()),
            entity,
        })
    }
}

pub const PROP_TABLE_COMMENT: &str = "comment";
pub const PROP_TABLE_DOMAIN: &str = "karst.domain";
pub const PROP_TABLE_RELATIONS: &str = "karst.relations";

#[must_use]
pub fn col_tags_property_key(col: &str) -> String {
    format!("karst.col.{}.tags", col.trim().to_ascii_lowercase())
}

#[must_use]
pub fn col_enum_values_property_key(col: &str) -> String {
    format!("karst.col.{}.enum_values", col.trim().to_ascii_lowercase())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnMeta {
    pub name: String,
    pub data_type: DataType,
    pub nullable: bool,
    pub comment: Option<String>,
    pub field_id: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableMeta {
    pub table: CanonicalTableRef,
    pub storage: StorageKind,
    pub columns: Vec<ColumnMeta>,
    pub partition_keys: Vec<String>,
    pub properties: BTreeMap<String, String>,
    pub tags: BTreeSet<String>,
    pub upstream_version: Option<String>,
}

impl TableMeta {
    #[must_use]
    pub fn comment(&self) -> Option<&str> {
        self.properties
            .get(PROP_TABLE_COMMENT)
            .map(String::as_str)
            .filter(|s| !s.trim().is_empty())
    }

    pub fn set_comment(&mut self, comment: impl Into<String>) {
        let s = comment.into();
        let trimmed = s.trim();
        if trimmed.is_empty() {
            self.properties.remove(PROP_TABLE_COMMENT);
        } else {
            self.properties
                .insert(PROP_TABLE_COMMENT.to_string(), trimmed.to_string());
        }
    }

    #[must_use]
    pub fn domain(&self) -> Option<&str> {
        self.properties
            .get(PROP_TABLE_DOMAIN)
            .map(String::as_str)
            .filter(|s| !s.trim().is_empty())
    }

    pub fn set_domain(&mut self, domain: impl Into<String>) {
        let s = domain.into();
        let trimmed = s.trim();
        if trimmed.is_empty() {
            self.properties.remove(PROP_TABLE_DOMAIN);
        } else {
            self.properties
                .insert(PROP_TABLE_DOMAIN.to_string(), trimmed.to_string());
        }
    }

    #[must_use]
    pub fn column_comment(&self, col: &str) -> Option<&str> {
        self.columns
            .iter()
            .find(|c| c.name.eq_ignore_ascii_case(col))
            .and_then(|c| c.comment.as_deref())
            .filter(|s| !s.trim().is_empty())
    }

    #[must_use]
    pub fn relations(&self) -> Vec<SemanticRelation> {
        let Some(raw) = self.properties.get(PROP_TABLE_RELATIONS) else {
            return Vec::new();
        };
        let mut set = BTreeSet::new();
        for part in raw.split('\n') {
            for item in part.split(';') {
                if let Some(rel) = SemanticRelation::parse(item) {
                    set.insert(rel);
                }
            }
        }
        set.into_iter().collect()
    }

    pub fn set_relations(&mut self, relations: &[SemanticRelation]) {
        let set: BTreeSet<&SemanticRelation> = relations.iter().collect();
        if set.is_empty() {
            self.properties.remove(PROP_TABLE_RELATIONS);
        } else {
            let encoded: Vec<String> = set.into_iter().map(SemanticRelation::encode).collect();
            self.properties
                .insert(PROP_TABLE_RELATIONS.to_string(), encoded.join("; "));
        }
    }

    pub fn add_relation(&mut self, rel: SemanticRelation) {
        let mut rels = self.relations();
        rels.push(rel);
        self.set_relations(&rels);
    }

    #[must_use]
    pub fn column_semantic_ref(&self, col: &str) -> Option<SemanticRelation> {
        self.relations()
            .into_iter()
            .find(|r| r.column.eq_ignore_ascii_case(col))
    }

    #[must_use]
    pub fn column_tags(&self, col: &str) -> BTreeSet<String> {
        let key = col_tags_property_key(col);
        let Some(raw) = self.properties.get(&key) else {
            return BTreeSet::new();
        };
        raw.split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    }

    pub fn set_column_tags(&mut self, col: &str, tags: &BTreeSet<String>) {
        let key = col_tags_property_key(col);
        let clean: Vec<&str> = tags
            .iter()
            .map(String::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if clean.is_empty() {
            self.properties.remove(&key);
        } else {
            self.properties.insert(key, clean.join(", "));
        }
    }

    pub fn add_column_tag(&mut self, col: &str, tag: impl Into<String>) {
        let t = tag.into();
        let trimmed = t.trim();
        if trimmed.is_empty() {
            return;
        }
        let mut tags = self.column_tags(col);
        tags.insert(trimmed.to_string());
        self.set_column_tags(col, &tags);
    }

    #[must_use]
    pub fn column_enum_values(&self, col: &str) -> Vec<String> {
        let key = col_enum_values_property_key(col);
        let Some(raw) = self.properties.get(&key) else {
            return Vec::new();
        };
        raw.split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    }

    pub fn set_column_enum_values(&mut self, col: &str, vals: &[String]) {
        let key = col_enum_values_property_key(col);
        let mut seen = BTreeSet::new();
        let mut out = Vec::new();
        for v in vals {
            let t = v.trim();
            if !t.is_empty() && seen.insert(t.to_string()) {
                out.push(t.to_string());
            }
        }
        if out.is_empty() {
            self.properties.remove(&key);
        } else {
            self.properties.insert(key, out.join(", "));
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct CatalogSnapshot {
    pub tables: BTreeMap<CanonicalTableRef, TableMeta>,
}

pub trait CatalogProvider {
    fn get_table(&self, table: &CanonicalTableRef) -> Option<&TableMeta>;
    fn list_tables(&self, catalog: &str, schema: &str) -> Vec<&TableMeta>;
}

#[derive(Debug, Clone, Default)]
pub struct InMemoryCatalog {
    snapshot: CatalogSnapshot,
}

impl InMemoryCatalog {
    #[must_use]
    pub fn new(snapshot: CatalogSnapshot) -> Self {
        Self { snapshot }
    }

    pub fn insert(&mut self, meta: TableMeta) {
        self.snapshot.tables.insert(meta.table.clone(), meta);
    }
}

impl CatalogProvider for InMemoryCatalog {
    fn get_table(&self, table: &CanonicalTableRef) -> Option<&TableMeta> {
        self.snapshot.tables.get(table)
    }

    fn list_tables(&self, catalog: &str, schema: &str) -> Vec<&TableMeta> {
        self.snapshot
            .tables
            .values()
            .filter(|m| {
                m.table.catalog.as_deref() == Some(catalog)
                    && m.table.schema.as_deref() == Some(schema)
            })
            .collect()
    }
}
