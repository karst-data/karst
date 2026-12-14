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
