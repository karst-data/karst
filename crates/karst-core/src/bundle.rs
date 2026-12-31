//! Stateless multi-tenant bundle compiler (`manifest.json` v1 + `NNN_<name>.sql`)
//! and migration chain provenance tracking (`requires_chains`).

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use karst_semantics::{
    lowercase_preserving_template_vars, parse_data_type, BoundColumn, CanonicalTableRef,
    CatalogProvider, CatalogSnapshot, ColumnMeta, DataType, InMemoryCatalog, SemanticRelation,
    StorageKind, TableMeta, TransformKind,
};
use karst_syntax::ast::{
    DorisBuckets, DorisDistribution, DorisKeyType, DorisStorageSpec, Expr, FileItem, HotTierSpec,
    JoinConstraint, ModelKind, Query, Select, SelectItem, SetExpr, Statement, StorageSpec,
    TableFactor, TableWithJoins,
};
use karst_syntax::token::TriviaStore;
use karst_syntax::{format_file, normalize_file};

use crate::dag::{build_dag, validate_project};
use crate::fingerprint::{sha256_hex, strip_execution_only_hints};
use crate::json::{parse_json, JsonValue};
use crate::lineage::build_project_lineage;
use crate::loader::{LoadedModel, LoadedProject};
use crate::macros::{expand_query, MacroContext};

pub const BUNDLE_API_VERSION_V1: &str = "karst.dev/bundle/v1";

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TableMigrationProvenance {
    pub chain: String,
    pub table_version: String,
    pub column_versions: BTreeMap<String, String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MigrationProvenance {
    pub tables: BTreeMap<CanonicalTableRef, TableMigrationProvenance>,
    pub transitive_chains: BTreeMap<CanonicalTableRef, BTreeMap<String, String>>,
}

fn canonical_lookup_key(table: &CanonicalTableRef) -> (Option<String>, Option<String>, String) {
    (
        table
            .catalog
            .as_deref()
            .map(lowercase_preserving_template_vars),
        table
            .schema
            .as_deref()
            .map(lowercase_preserving_template_vars),
        lowercase_preserving_template_vars(&table.table),
    )
}

impl MigrationProvenance {
    #[must_use]
    pub fn lookup(&self, table: &CanonicalTableRef) -> Option<&TableMigrationProvenance> {
        if let Some(found) = self.tables.get(table) {
            return Some(found);
        }
        let target_key = canonical_lookup_key(table);
        self.tables
            .iter()
            .find_map(|(k, v)| (canonical_lookup_key(k) == target_key).then_some(v))
    }

    #[must_use]
    pub fn lookup_transitive_chains(
        &self,
        table: &CanonicalTableRef,
    ) -> Option<&BTreeMap<String, String>> {
        if let Some(found) = self.transitive_chains.get(table) {
            return Some(found);
        }
        let target_key = canonical_lookup_key(table);
        self.transitive_chains
            .iter()
            .find_map(|(k, v)| (canonical_lookup_key(k) == target_key).then_some(v))
    }
}

#[derive(Debug, Clone, Default)]
pub struct UpstreamManifestImport {
    pub bundle_name: String,
    pub catalog: CatalogSnapshot,
    pub provenance: MigrationProvenance,
    pub requires_chains: BTreeMap<String, String>,
}

fn parse_canonical_fqn_preserving_vars(
    fqn: Option<&str>,
    catalog: Option<&str>,
    schema: Option<&str>,
    name: &str,
) -> CanonicalTableRef {
    if let Some(raw_fqn) = fqn.map(str::trim).filter(|s| !s.is_empty()) {
        let parts: Vec<String> = raw_fqn
            .split('.')
            .map(|p| lowercase_preserving_template_vars(p.trim().trim_matches('`')))
            .filter(|s| !s.is_empty())
            .collect();
        match parts.as_slice() {
            [ml, cat, sch, tbl] => {
                return CanonicalTableRef {
                    metalake: Some(ml.clone()),
                    catalog: Some(cat.clone()),
                    schema: Some(sch.clone()),
                    table: tbl.clone(),
                };
            }
            [cat, sch, tbl] => {
                return CanonicalTableRef {
                    metalake: None,
                    catalog: Some(cat.clone()),
                    schema: Some(sch.clone()),
                    table: tbl.clone(),
                };
            }
            [sch, tbl] => {
                return CanonicalTableRef {
                    metalake: None,
                    catalog: catalog.map(lowercase_preserving_template_vars),
                    schema: Some(sch.clone()),
                    table: tbl.clone(),
                };
            }
            [tbl] => {
                return CanonicalTableRef {
                    metalake: None,
                    catalog: catalog.map(lowercase_preserving_template_vars),
                    schema: schema.map(lowercase_preserving_template_vars),
                    table: tbl.clone(),
                };
            }
            _ => {}
        }
    }
    CanonicalTableRef {
        metalake: None,
        catalog: catalog.map(lowercase_preserving_template_vars),
        schema: schema.map(lowercase_preserving_template_vars),
        table: lowercase_preserving_template_vars(name),
    }
}

/// Import an upstream Karst bundle `manifest.json` as catalog metadata and transitive
/// `requires_chains` provenance for downstream bundles.
pub fn load_upstream_manifest_json(source: &str) -> Result<UpstreamManifestImport, String> {
    let root = parse_json(source)?;
    let root_obj = root
        .as_object()
        .ok_or_else(|| "upstream manifest root must be a JSON object".to_string())?;

    let bundle_name = root_obj
        .get("bundle")
        .and_then(JsonValue::as_str)
        .unwrap_or("")
        .to_string();

    let mut requires_chains = BTreeMap::new();
    if let Some(req_obj) = root_obj
        .get("requires_chains")
        .and_then(JsonValue::as_object)
    {
        for (chain, val) in req_obj {
            if let Some(ver) = val.as_str() {
                if !ver.trim().is_empty() {
                    requires_chains.insert(chain.clone(), ver.trim().to_string());
                }
            }
        }
    }

    let objects = root_obj
        .get("objects")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| "upstream manifest is missing `objects` array".to_string())?;

    let mut catalog = CatalogSnapshot::default();
    let mut provenance = MigrationProvenance::default();

    for (idx, obj_val) in objects.iter().enumerate() {
        let obj = obj_val
            .as_object()
            .ok_or_else(|| format!("upstream manifest objects[{idx}] must be an object"))?;

        let lifecycle = obj
            .get("lifecycle")
            .and_then(JsonValue::as_str)
            .unwrap_or("active");
        if lifecycle.eq_ignore_ascii_case("retired") {
            continue;
        }

        let name = obj
            .get("name")
            .and_then(JsonValue::as_str)
            .filter(|s| !s.trim().is_empty())
            .ok_or_else(|| format!("upstream manifest objects[{idx}] is missing `name`"))?;
        let fqn = obj.get("fqn").and_then(JsonValue::as_str);
        let cat = obj.get("catalog").and_then(JsonValue::as_str);
        let sch = obj.get("schema").and_then(JsonValue::as_str);
        let table_ref = parse_canonical_fqn_preserving_vars(fqn, cat, sch, name);

        let mut columns = Vec::new();
        let mut col_tags_to_apply: Vec<(String, BTreeSet<String>)> = Vec::new();
        let mut col_enums_to_apply: Vec<(String, Vec<String>)> = Vec::new();

        if let Some(cols_arr) = obj.get("output_columns").and_then(JsonValue::as_array) {
            for (cidx, cval) in cols_arr.iter().enumerate() {
                let cobj = cval.as_object().ok_or_else(|| {
                    format!(
                        "upstream manifest objects[{idx}].output_columns[{cidx}] must be an object"
                    )
                })?;
                let cname = cobj
                    .get("name")
                    .and_then(JsonValue::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| {
                        format!(
                            "upstream manifest objects[{idx}].output_columns[{cidx}] is missing `name`"
                        )
                    })?
                    .to_string();
                let data_type = cobj
                    .get("type")
                    .and_then(JsonValue::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("UNKNOWN"))
                    .and_then(parse_data_type)
                    .unwrap_or(DataType::String);
                let nullable = cobj
                    .get("nullable")
                    .and_then(JsonValue::as_bool)
                    .unwrap_or(true);
                let comment = cobj
                    .get("comment")
                    .and_then(JsonValue::as_str)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string);

                if let Some(tags_arr) = cobj.get("tags").and_then(JsonValue::as_array) {
                    let tset: BTreeSet<String> = tags_arr
                        .iter()
                        .filter_map(JsonValue::as_str)
                        .map(str::to_string)
                        .collect();
                    if !tset.is_empty() {
                        col_tags_to_apply.push((cname.clone(), tset));
                    }
                }
                if let Some(enums_arr) = cobj.get("enum_values").and_then(JsonValue::as_array) {
                    let evals: Vec<String> = enums_arr
                        .iter()
                        .filter_map(JsonValue::as_str)
                        .map(str::to_string)
                        .collect();
                    if !evals.is_empty() {
                        col_enums_to_apply.push((cname.clone(), evals));
                    }
                }

                columns.push(ColumnMeta {
                    name: cname,
                    data_type,
                    nullable,
                    comment,
                    field_id: None,
                });
            }
        }

        let tags: BTreeSet<String> = obj
            .get("tags")
            .and_then(JsonValue::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(JsonValue::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();

        let mut meta = TableMeta {
            table: table_ref.clone(),
            storage: StorageKind::DorisInternal,
            columns,
            partition_keys: Vec::new(),
            properties: BTreeMap::new(),
            tags,
            upstream_version: None,
        };

        if let Some(desc) = obj
            .get("description")
            .and_then(JsonValue::as_str)
            .filter(|s| !s.is_empty())
        {
            meta.set_comment(desc);
        }
        if let Some(dom) = obj
            .get("domain")
            .and_then(JsonValue::as_str)
            .filter(|s| !s.is_empty())
        {
            meta.set_domain(dom);
        }
        if let Some(rels_arr) = obj.get("relationships").and_then(JsonValue::as_array) {
            let rels: Vec<SemanticRelation> = rels_arr
                .iter()
                .filter_map(parse_semantic_relation_json)
                .collect();
            if !rels.is_empty() {
                meta.set_relations(&rels);
            }
        }
        for (cname, tset) in col_tags_to_apply {
            meta.set_column_tags(&cname, &tset);
        }
        for (cname, evals) in col_enums_to_apply {
            meta.set_column_enum_values(&cname, &evals);
        }

        catalog.tables.insert(table_ref.clone(), meta);
        if !requires_chains.is_empty() {
            provenance
                .transitive_chains
                .insert(table_ref, requires_chains.clone());
        }
    }

    Ok(UpstreamManifestImport {
        bundle_name,
        catalog,
        provenance,
        requires_chains,
    })
}

/// Read and import an upstream Karst bundle `manifest.json` file from disk.
pub fn load_upstream_manifest_file(path: &Path) -> Result<UpstreamManifestImport, String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("failed to read upstream manifest `{}`: {e}", path.display()))?;
    load_upstream_manifest_json(&raw).map_err(|e| {
        format!(
            "failed to parse upstream manifest `{}`: {e}",
            path.display()
        )
    })
}

/// Compare migration version strings numerically when both parse as unsigned integers,
/// falling back to lexical order.
#[must_use]
pub fn compare_migration_versions(a: &str, b: &str) -> Ordering {
    match (a.parse::<u128>(), b.parse::<u128>()) {
        (Ok(na), Ok(nb)) => na.cmp(&nb),
        _ => a.cmp(b),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetiredObject {
    pub name: String,
    pub kind: String,
    pub catalog: Option<String>,
    pub schema: Option<String>,
    pub retired_after: Option<String>,
}

/// Parse a `retired.toml` file containing `[[retired]]` blocks.
pub fn parse_retired_toml(source: &str) -> Result<Vec<RetiredObject>, String> {
    #[derive(Default)]
    struct RawRetired {
        name: Option<String>,
        kind: Option<String>,
        catalog: Option<String>,
        schema: Option<String>,
        retired_after: Option<String>,
    }

    let mut blocks = Vec::new();
    let mut current: Option<RawRetired> = None;

    for (line_idx, raw_line) in source.lines().enumerate() {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line == "[[retired]]" {
            if let Some(blk) = current.take() {
                blocks.push(blk);
            }
            current = Some(RawRetired::default());
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            return Err(format!(
                "retired.toml line {}: unsupported section `{line}`; expected `[[retired]]`",
                line_idx + 1
            ));
        }
        let Some(blk) = current.as_mut() else {
            return Err(format!(
                "retired.toml line {}: key/value outside `[[retired]]`",
                line_idx + 1
            ));
        };
        let Some((raw_key, raw_val)) = line.split_once('=') else {
            return Err(format!(
                "retired.toml line {}: expected `key = value`",
                line_idx + 1
            ));
        };
        let key = raw_key.trim();
        let val = unquote_toml_str(raw_val.trim());
        match key {
            "name" => blk.name = Some(val),
            "kind" => blk.kind = Some(val.to_ascii_lowercase()),
            "catalog" => blk.catalog = Some(val),
            "schema" => blk.schema = Some(val),
            "retired_after" => blk.retired_after = Some(val),
            _ => {}
        }
    }
    if let Some(blk) = current.take() {
        blocks.push(blk);
    }

    let mut out = Vec::with_capacity(blocks.len());
    for blk in blocks {
        let name = blk
            .name
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "retired.toml: `[[retired]]` entry is missing `name`".to_string())?;
        out.push(RetiredObject {
            name,
            kind: blk.kind.unwrap_or_else(|| "view".to_string()),
            catalog: blk.catalog,
            schema: blk.schema,
            retired_after: blk.retired_after,
        });
    }
    Ok(out)
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ColumnLineageOrigin {
    pub table: String,
    pub column: String,
    pub transform: String,
}

#[must_use]
pub const fn transform_kind_str(t: TransformKind) -> &'static str {
    t.as_str()
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BundleColumn {
    pub name: String,
    pub data_type: Option<String>,
    pub nullable: bool,
    pub comment: Option<String>,
    pub tags: Vec<String>,
    pub enum_values: Vec<String>,
    pub origins: Vec<ColumnLineageOrigin>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MtmvProperties {
    pub refresh_mode: String,
    pub refresh_tier: Option<String>,
    pub colocate_with: Option<String>,
    pub allow_mtmv_rebuild: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleObject {
    pub name: String,
    pub fqn: String,
    pub kind: String,
    pub catalog: Option<String>,
    pub schema: Option<String>,
    pub owner: Option<String>,
    pub description: Option<String>,
    pub domain: Option<String>,
    pub tags: Vec<String>,
    pub relationships: Vec<SemanticRelation>,
    pub tier: String,
    pub lifecycle: String,
    pub contract: String,
    pub sql_file: String,
    pub sha256: String,
    pub query_sha256: Option<String>,
    pub properties_sha256: Option<String>,
    pub mtmv_properties: Option<MtmvProperties>,
    pub depends_on_tables: Vec<String>,
    pub depends_on_objects: Vec<String>,
    pub output_columns: Vec<BundleColumn>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BundleManifest {
    pub api_version: String,
    pub bundle: String,
    pub tier: String,
    pub plane: String,
    pub karst_version: String,
    pub digest: String,
    pub preserved_vars: Vec<String>,
    pub requires_chains: BTreeMap<String, String>,
    pub objects: Vec<BundleObject>,
    pub retired: Vec<RetiredObject>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledSqlFile {
    pub filename: String,
    pub content: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompiledBundle {
    pub manifest: BundleManifest,
    pub files: Vec<CompiledSqlFile>,
}

pub type QueryRewriterFn<'a> = &'a dyn Fn(&mut Query);

pub struct BundleCompileOptions<'a> {
    pub bundle_name: Option<String>,
    pub tier: Option<String>,
    pub plane: Option<String>,
    pub api_version: Option<String>,
    pub preserve_vars: BTreeSet<String>,
    pub selectors: Vec<String>,
    pub retired: Vec<RetiredObject>,
    pub karst_version: String,
    pub query_rewriter: Option<QueryRewriterFn<'a>>,
}

impl Default for BundleCompileOptions<'_> {
    fn default() -> Self {
        Self {
            bundle_name: None,
            tier: None,
            plane: None,
            api_version: None,
            preserve_vars: BTreeSet::new(),
            selectors: Vec::new(),
            retired: Vec::new(),
            karst_version: env!("CARGO_PKG_VERSION").to_string(),
            query_rewriter: None,
        }
    }
}

impl BundleManifest {
    #[must_use]
    pub fn to_json_value(&self) -> JsonValue {
        let mut root = BTreeMap::new();
        root.insert(
            "api_version".to_string(),
            JsonValue::String(self.api_version.clone()),
        );
        root.insert("bundle".to_string(), JsonValue::String(self.bundle.clone()));
        root.insert("tier".to_string(), JsonValue::String(self.tier.clone()));
        root.insert("plane".to_string(), JsonValue::String(self.plane.clone()));
        root.insert(
            "karst_version".to_string(),
            JsonValue::String(self.karst_version.clone()),
        );
        root.insert("digest".to_string(), JsonValue::String(self.digest.clone()));
        root.insert(
            "preserved_vars".to_string(),
            JsonValue::Array(
                self.preserved_vars
                    .iter()
                    .map(|v| JsonValue::String(v.clone()))
                    .collect(),
            ),
        );

        let mut req = BTreeMap::new();
        for (chain, ver) in &self.requires_chains {
            req.insert(chain.clone(), JsonValue::String(ver.clone()));
        }
        root.insert("requires_chains".to_string(), JsonValue::Object(req));

        let objs: Vec<JsonValue> = self.objects.iter().map(bundle_object_to_json).collect();
        root.insert("objects".to_string(), JsonValue::Array(objs));

        let ret: Vec<JsonValue> = self.retired.iter().map(retired_object_to_json).collect();
        root.insert("retired".to_string(), JsonValue::Array(ret));

        JsonValue::Object(root)
    }

    #[must_use]
    pub fn to_pretty_json(&self) -> String {
        self.to_json_value().to_pretty_json_string()
    }
}

fn bundle_object_to_json(obj: &BundleObject) -> JsonValue {
    let mut map = BTreeMap::new();
    map.insert("name".to_string(), JsonValue::String(obj.name.clone()));
    map.insert("fqn".to_string(), JsonValue::String(obj.fqn.clone()));
    map.insert("kind".to_string(), JsonValue::String(obj.kind.clone()));
    map.insert(
        "catalog".to_string(),
        obj.catalog
            .as_deref()
            .map_or(JsonValue::Null, |s| JsonValue::String(s.to_string())),
    );
    map.insert(
        "schema".to_string(),
        obj.schema
            .as_deref()
            .map_or(JsonValue::Null, |s| JsonValue::String(s.to_string())),
    );
    map.insert(
        "owner".to_string(),
        obj.owner
            .as_deref()
            .map_or(JsonValue::Null, |s| JsonValue::String(s.to_string())),
    );
    if let Some(desc) = &obj.description {
        map.insert("description".to_string(), JsonValue::String(desc.clone()));
    }
    if let Some(dom) = &obj.domain {
        map.insert("domain".to_string(), JsonValue::String(dom.clone()));
    }
    if !obj.tags.is_empty() {
        map.insert(
            "tags".to_string(),
            JsonValue::Array(obj.tags.iter().cloned().map(JsonValue::String).collect()),
        );
    }
    if !obj.relationships.is_empty() {
        map.insert(
            "relationships".to_string(),
            JsonValue::Array(
                obj.relationships
                    .iter()
                    .map(semantic_relation_to_json)
                    .collect(),
            ),
        );
    }
    map.insert("tier".to_string(), JsonValue::String(obj.tier.clone()));
    map.insert(
        "lifecycle".to_string(),
        JsonValue::String(obj.lifecycle.clone()),
    );
    map.insert(
        "contract".to_string(),
        JsonValue::String(obj.contract.clone()),
    );
    map.insert(
        "sql_file".to_string(),
        JsonValue::String(obj.sql_file.clone()),
    );
    map.insert("sha256".to_string(), JsonValue::String(obj.sha256.clone()));
    if let Some(qsha) = &obj.query_sha256 {
        map.insert("query_sha256".to_string(), JsonValue::String(qsha.clone()));
    }
    if let Some(psha) = &obj.properties_sha256 {
        map.insert(
            "properties_sha256".to_string(),
            JsonValue::String(psha.clone()),
        );
    }
    if let Some(mp) = &obj.mtmv_properties {
        let mut m = BTreeMap::new();
        m.insert(
            "refresh_mode".to_string(),
            JsonValue::String(mp.refresh_mode.clone()),
        );
        m.insert(
            "refresh_tier".to_string(),
            mp.refresh_tier
                .as_deref()
                .map_or(JsonValue::Null, |s| JsonValue::String(s.to_string())),
        );
        m.insert(
            "colocate_with".to_string(),
            mp.colocate_with
                .as_deref()
                .map_or(JsonValue::Null, |s| JsonValue::String(s.to_string())),
        );
        m.insert(
            "allow_mtmv_rebuild".to_string(),
            JsonValue::Bool(mp.allow_mtmv_rebuild),
        );
        map.insert("mtmv_properties".to_string(), JsonValue::Object(m));
    }
    map.insert(
        "depends_on_tables".to_string(),
        JsonValue::Array(
            obj.depends_on_tables
                .iter()
                .map(|s| JsonValue::String(s.clone()))
                .collect(),
        ),
    );
    map.insert(
        "depends_on_objects".to_string(),
        JsonValue::Array(
            obj.depends_on_objects
                .iter()
                .map(|s| JsonValue::String(s.clone()))
                .collect(),
        ),
    );
    let cols: Vec<JsonValue> = obj
        .output_columns
        .iter()
        .map(|c| {
            let mut cm = BTreeMap::new();
            cm.insert("name".to_string(), JsonValue::String(c.name.clone()));
            cm.insert(
                "type".to_string(),
                c.data_type
                    .as_deref()
                    .map_or(JsonValue::Null, |s| JsonValue::String(s.to_string())),
            );
            cm.insert("nullable".to_string(), JsonValue::Bool(c.nullable));
            if let Some(comm) = &c.comment {
                cm.insert("comment".to_string(), JsonValue::String(comm.clone()));
            }
            if !c.tags.is_empty() {
                cm.insert(
                    "tags".to_string(),
                    JsonValue::Array(c.tags.iter().cloned().map(JsonValue::String).collect()),
                );
            }
            if !c.enum_values.is_empty() {
                cm.insert(
                    "enum_values".to_string(),
                    JsonValue::Array(
                        c.enum_values
                            .iter()
                            .cloned()
                            .map(JsonValue::String)
                            .collect(),
                    ),
                );
            }
            if !c.origins.is_empty() {
                cm.insert(
                    "origins".to_string(),
                    JsonValue::Array(c.origins.iter().map(column_origin_to_json).collect()),
                );
            }
            JsonValue::Object(cm)
        })
        .collect();
    map.insert("output_columns".to_string(), JsonValue::Array(cols));
    JsonValue::Object(map)
}

pub(crate) fn semantic_relation_to_json(rel: &SemanticRelation) -> JsonValue {
    let mut m = BTreeMap::new();
    m.insert("column".to_string(), JsonValue::String(rel.column.clone()));
    m.insert(
        "target_table".to_string(),
        JsonValue::String(rel.target_table.clone()),
    );
    m.insert(
        "target_column".to_string(),
        JsonValue::String(rel.target_column.clone()),
    );
    m.insert(
        "cardinality".to_string(),
        JsonValue::String(rel.cardinality.clone()),
    );
    if let Some(ent) = &rel.entity {
        m.insert("entity".to_string(), JsonValue::String(ent.clone()));
    }
    JsonValue::Object(m)
}

pub(crate) fn parse_semantic_relation_json(val: &JsonValue) -> Option<SemanticRelation> {
    let column = val.get("column").and_then(JsonValue::as_str)?.to_string();
    let target_table = val
        .get("target_table")
        .and_then(JsonValue::as_str)?
        .to_string();
    let target_column = val
        .get("target_column")
        .and_then(JsonValue::as_str)?
        .to_string();
    let cardinality = val
        .get("cardinality")
        .and_then(JsonValue::as_str)
        .unwrap_or("N:1")
        .to_string();
    let entity = val
        .get("entity")
        .and_then(JsonValue::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    Some(SemanticRelation {
        column,
        target_table,
        target_column,
        cardinality,
        entity,
    })
}

pub(crate) fn column_origin_to_json(o: &ColumnLineageOrigin) -> JsonValue {
    let mut m = BTreeMap::new();
    m.insert("table".to_string(), JsonValue::String(o.table.clone()));
    m.insert("column".to_string(), JsonValue::String(o.column.clone()));
    m.insert(
        "transform".to_string(),
        JsonValue::String(o.transform.clone()),
    );
    JsonValue::Object(m)
}

pub(crate) fn parse_column_origin_json(val: &JsonValue) -> Option<ColumnLineageOrigin> {
    let table = val.get("table").and_then(JsonValue::as_str)?.to_string();
    let column = val.get("column").and_then(JsonValue::as_str)?.to_string();
    let transform = val
        .get("transform")
        .and_then(JsonValue::as_str)
        .unwrap_or("direct")
        .to_string();
    Some(ColumnLineageOrigin {
        table,
        column,
        transform,
    })
}

fn retired_object_to_json(ret: &RetiredObject) -> JsonValue {
    let mut map = BTreeMap::new();
    map.insert("name".to_string(), JsonValue::String(ret.name.clone()));
    map.insert("kind".to_string(), JsonValue::String(ret.kind.clone()));
    map.insert(
        "catalog".to_string(),
        ret.catalog
            .as_deref()
            .map_or(JsonValue::Null, |s| JsonValue::String(s.to_string())),
    );
    map.insert(
        "schema".to_string(),
        ret.schema
            .as_deref()
            .map_or(JsonValue::Null, |s| JsonValue::String(s.to_string())),
    );
    map.insert(
        "retired_after".to_string(),
        ret.retired_after
            .as_deref()
            .map_or(JsonValue::Null, |s| JsonValue::String(s.to_string())),
    );
    JsonValue::Object(map)
}

/// Compile a `LoadedProject` into a stateless multi-tenant bundle (`manifest.json` + `NNN_<name>.sql`)
/// without requiring a `StateStore`.
pub fn compile_bundle(
    project: &LoadedProject,
    extra_catalog: Option<&CatalogSnapshot>,
    provenance: Option<&MigrationProvenance>,
    options: &BundleCompileOptions<'_>,
) -> Result<CompiledBundle, Vec<String>> {
    let mut working_project = project.clone();
    if let Some(extra) = extra_catalog {
        for (k, v) in &extra.tables {
            working_project.catalog.tables.insert(k.clone(), v.clone());
        }
    }

    let val_errors = validate_project(&working_project);
    if !val_errors.is_empty() {
        return Err(val_errors);
    }

    let full_dag = build_dag(&working_project)?;
    let dag = if options.selectors.is_empty() {
        full_dag
    } else {
        let selected = full_dag.select_models(&options.selectors)?;
        full_dag.filter_subset(&selected)
    };

    let model_by_name: BTreeMap<&CanonicalTableRef, &LoadedModel> = working_project
        .models
        .iter()
        .map(|m| (&m.canonical_name, m))
        .collect();

    let mut expanded_queries: BTreeMap<CanonicalTableRef, Query> = BTreeMap::new();
    let mut macro_errors = Vec::new();
    for name in &dag.topo_order {
        let model = model_by_name[name];
        if let Some(q) = &model.def.query {
            let ctx = MacroContext::default_for_env(
                &working_project.config.default_env,
                &name.display_fqn(),
            );
            match expand_query(q, &working_project.macros, &ctx) {
                Ok((mut expanded, _)) => {
                    if let Some(rewriter) = options.query_rewriter {
                        rewriter(&mut expanded);
                    }
                    expanded_queries.insert(name.clone(), expanded);
                }
                Err(errs) => macro_errors.extend(errs),
            }
        }
    }
    if !macro_errors.is_empty() {
        return Err(macro_errors);
    }

    let lineage = build_project_lineage(&working_project, &dag, &expanded_queries);

    let default_tier = options
        .tier
        .clone()
        .or_else(|| working_project.config.bundle.tier.clone())
        .unwrap_or_else(|| "app".to_string());
    let default_plane = options
        .plane
        .clone()
        .or_else(|| working_project.config.bundle.plane.clone())
        .unwrap_or_else(|| "product".to_string());
    let bundle_name = options
        .bundle_name
        .clone()
        .or_else(|| working_project.config.bundle.name.clone())
        .unwrap_or_else(|| working_project.config.project_name.clone());
    let api_version = options
        .api_version
        .clone()
        .or_else(|| working_project.config.bundle.api_version.clone())
        .unwrap_or_else(|| BUNDLE_API_VERSION_V1.to_string());

    let mut name_counts: BTreeMap<String, usize> = BTreeMap::new();
    for name in &dag.topo_order {
        *name_counts.entry(name.table.clone()).or_insert(0) += 1;
    }

    let mut objects = Vec::with_capacity(dag.topo_order.len());
    let mut files = Vec::with_capacity(dag.topo_order.len());
    let mut requires_chains: BTreeMap<String, String> = BTreeMap::new();

    for (idx, name) in dag.topo_order.iter().enumerate() {
        let model = model_by_name[name];
        let node = &dag.nodes[name];
        let meta = extract_model_annotations(model);
        let expanded_q = expanded_queries.get(name);
        let lin = lineage.models.get(name);

        let obj_tier = meta.tier.unwrap_or_else(|| default_tier.clone());
        let obj_lifecycle = meta.lifecycle.unwrap_or_else(|| "active".to_string());
        let obj_contract = meta.contract.unwrap_or_else(|| {
            if obj_tier.eq_ignore_ascii_case("app") {
                "strict".to_string()
            } else {
                "relaxed".to_string()
            }
        });

        let output_columns: Vec<BundleColumn> = lin
            .map(|l| {
                l.columns
                    .iter()
                    .map(|c| {
                        let t_str = transform_kind_str(c.transform).to_string();
                        let mut origins: Vec<ColumnLineageOrigin> = c
                            .origins
                            .iter()
                            .map(|o| ColumnLineageOrigin {
                                table: o.table.display_fqn(),
                                column: o.column.clone(),
                                transform: t_str.clone(),
                            })
                            .collect();
                        origins.sort();
                        origins.dedup();
                        BundleColumn {
                            name: c.name.clone(),
                            data_type: c.data_type.as_ref().map(|d| d.display_sql()),
                            nullable: c.nullable,
                            comment: l.column_comments.get(&c.name).cloned(),
                            tags: l
                                .column_tags
                                .get(&c.name)
                                .map(|s| s.iter().cloned().collect())
                                .unwrap_or_default(),
                            enum_values: l.column_enums.get(&c.name).cloned().unwrap_or_default(),
                            origins,
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();

        let sql_stem = if name_counts.get(&name.table).copied().unwrap_or(0) > 1 {
            match &name.schema {
                Some(sch) => format!(
                    "{}_{}",
                    sanitize_filename(sch),
                    sanitize_filename(&name.table)
                ),
                None => sanitize_filename(&name.table),
            }
        } else {
            sanitize_filename(&name.table)
        };
        let sql_file = format!("{:03}_{sql_stem}.sql", idx + 1);
        let sql_content = render_bundle_object_sql(
            model,
            expanded_q,
            &output_columns,
            meta.build_mode.as_deref(),
        );
        let sha256 = format!("sha256:{}", sha256_hex(sql_content.as_bytes()));

        let (kind_str, query_sha256, properties_sha256, mtmv_properties) = classify_and_hash_object(
            model,
            expanded_q,
            meta.refresh_tier,
            meta.allow_mtmv_rebuild,
        );

        if let Some(prov) = provenance {
            collect_model_chain_requirements(
                model,
                expanded_q,
                lin.map(|l| l.columns.as_slice()).unwrap_or(&[]),
                node,
                &working_project,
                &lineage.catalog,
                prov,
                &mut requires_chains,
            );
        }

        let depends_on_tables: Vec<String> = node
            .external_sources
            .iter()
            .map(CanonicalTableRef::display_fqn)
            .collect();
        let depends_on_objects: Vec<String> = node
            .upstream_models
            .iter()
            .map(CanonicalTableRef::display_fqn)
            .collect();

        let (obj_desc, obj_domain, obj_tags, obj_rels) = if let Some(l) = lin {
            (
                l.description.clone(),
                l.domain.clone(),
                l.tags.iter().cloned().collect(),
                l.relations.clone(),
            )
        } else {
            (
                meta.description,
                meta.domain,
                meta.tags.into_iter().collect(),
                meta.relations,
            )
        };

        objects.push(BundleObject {
            name: name.table.clone(),
            fqn: name.display_fqn(),
            kind: kind_str,
            catalog: name.catalog.clone(),
            schema: name.schema.clone(),
            owner: meta.owner,
            description: obj_desc,
            domain: obj_domain,
            tags: obj_tags,
            relationships: obj_rels,
            tier: obj_tier,
            lifecycle: obj_lifecycle,
            contract: obj_contract,
            sql_file: sql_file.clone(),
            sha256,
            query_sha256,
            properties_sha256,
            mtmv_properties,
            depends_on_tables,
            depends_on_objects,
            output_columns,
        });
        files.push(CompiledSqlFile {
            filename: sql_file,
            content: sql_content,
        });
    }

    let digest = compute_bundle_digest(
        &api_version,
        &bundle_name,
        &default_tier,
        &default_plane,
        &requires_chains,
        &objects,
        &options.retired,
    );

    let preserved_vars: Vec<String> = options.preserve_vars.iter().cloned().collect();

    Ok(CompiledBundle {
        manifest: BundleManifest {
            api_version,
            bundle: bundle_name,
            tier: default_tier,
            plane: default_plane,
            karst_version: options.karst_version.clone(),
            digest,
            preserved_vars,
            requires_chains,
            objects,
            retired: options.retired.clone(),
        },
        files,
    })
}

/// Write `manifest.json` and every `NNN_<name>.sql` file in `bundle` to `out_dir`.
pub fn write_bundle_to_dir(bundle: &CompiledBundle, out_dir: &Path) -> Result<(), String> {
    fs::create_dir_all(out_dir).map_err(|e| {
        format!(
            "failed to create bundle directory `{}`: {e}",
            out_dir.display()
        )
    })?;
    let manifest_path = out_dir.join("manifest.json");
    let mut manifest_json = bundle.manifest.to_pretty_json();
    manifest_json.push('\n');
    fs::write(&manifest_path, manifest_json)
        .map_err(|e| format!("failed to write `{}`: {e}", manifest_path.display()))?;

    for file in &bundle.files {
        let p = out_dir.join(&file.filename);
        fs::write(&p, &file.content)
            .map_err(|e| format!("failed to write `{}`: {e}", p.display()))?;
    }
    Ok(())
}

#[derive(Debug, Clone, Default)]
pub struct ModelCatalogAnnotations {
    pub owner: Option<String>,
    pub description: Option<String>,
    pub domain: Option<String>,
    pub tags: BTreeSet<String>,
    pub relations: Vec<SemanticRelation>,
    pub col_comments: BTreeMap<String, String>,
    pub col_tags: BTreeMap<String, BTreeSet<String>>,
    pub tier: Option<String>,
    pub lifecycle: Option<String>,
    pub contract: Option<String>,
    pub build_mode: Option<String>,
    pub refresh_tier: Option<String>,
    pub allow_mtmv_rebuild: bool,
}

#[must_use]
pub fn extract_model_annotations(model: &LoadedModel) -> ModelCatalogAnnotations {
    let mut meta = ModelCatalogAnnotations::default();

    for line in model.source.lines() {
        let trimmed = line.trim();
        let Some(rest) = trimmed.strip_prefix("--") else {
            continue;
        };
        let rest = rest.trim();
        if let Some(kv) = rest.strip_prefix("@karst.") {
            if let Some((raw_k, raw_v)) = kv.split_once(':') {
                let k = raw_k.trim().to_ascii_lowercase();
                let is_prose =
                    matches!(k.as_str(), "description" | "comment") || k.starts_with("col.");
                let cleaned_v = if is_prose {
                    raw_v.trim()
                } else {
                    raw_v.split("--").next().unwrap_or("").trim()
                };
                let v = cleaned_v
                    .trim_matches('\'')
                    .trim_matches('"')
                    .trim()
                    .to_string();
                if !v.is_empty() {
                    apply_meta_kv(&mut meta, &k, &v);
                }
            }
        }
    }

    for (k, expr) in &model.def.header.raw_props {
        let key = k.value.to_ascii_lowercase();
        let val = match expr {
            Expr::String(s) => s.clone(),
            Expr::Ident(id) => id.value.clone(),
            Expr::Bool(b) => b.to_string(),
            Expr::Number(n) => n.clone(),
            _ => continue,
        };
        apply_meta_kv(&mut meta, &key, &val);
    }

    meta
}

fn apply_meta_kv(meta: &mut ModelCatalogAnnotations, key: &str, val: &str) {
    match key {
        "owner" => meta.owner = Some(val.to_string()),
        "description" | "comment" => meta.description = Some(val.to_string()),
        "domain" => meta.domain = Some(val.to_string()),
        "tags" | "tag" => {
            for t in val.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                meta.tags.insert(t.to_string());
            }
        }
        "rel" | "relation" | "link" => {
            if let Some(rel) = SemanticRelation::parse(val) {
                if !meta.relations.contains(&rel) {
                    meta.relations.push(rel);
                }
            }
        }
        "tier" => meta.tier = Some(val.to_ascii_lowercase()),
        "lifecycle" => meta.lifecycle = Some(val.to_ascii_lowercase()),
        "contract" => meta.contract = Some(val.to_ascii_lowercase()),
        "build_mode" => meta.build_mode = Some(val.to_ascii_uppercase()),
        "refresh_tier" | "refresh_schedule" => meta.refresh_tier = Some(val.to_string()),
        "allow_mtmv_rebuild" => {
            meta.allow_mtmv_rebuild = val.eq_ignore_ascii_case("true");
        }
        _ if key.starts_with("col.") => {
            let col = key["col.".len()..].trim().to_ascii_lowercase();
            if !col.is_empty() {
                meta.col_comments.insert(col, val.to_string());
            }
        }
        _ if key.starts_with("col_tags.") => {
            let col = key["col_tags.".len()..].trim().to_ascii_lowercase();
            if !col.is_empty() {
                let entry = meta.col_tags.entry(col).or_default();
                for t in val.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                    entry.insert(t.to_string());
                }
            }
        }
        _ => {}
    }
}

fn classify_and_hash_object(
    model: &LoadedModel,
    expanded_query: Option<&Query>,
    refresh_tier: Option<String>,
    allow_mtmv_rebuild: bool,
) -> (
    String,
    Option<String>,
    Option<String>,
    Option<MtmvProperties>,
) {
    match &model.def.header.kind {
        ModelKind::View => ("view".to_string(), None, None, None),
        ModelKind::MaterializedView {
            refresh,
            partition_by,
        } => {
            let mut q_buf = String::new();
            let _ = writeln!(q_buf, "model:{}", model.canonical_name.display_fqn());
            if let Some(q) = expanded_query {
                let stripped = strip_execution_only_hints(q);
                let norm =
                    normalize_file(&[FileItem::Statement(Statement::Query(Box::new(stripped)))]);
                let _ = writeln!(q_buf, "query:{norm}");
            }
            for p in partition_by {
                let _ = writeln!(q_buf, "part:{}", format_expr_inline(p));
            }

            let mut p_buf = String::new();
            let _ = writeln!(p_buf, "refresh:{}", normalize_refresh_clause(refresh));

            let mut colocate_with = None;
            if let Some(StorageSpec::Doris(d)) = &model.def.header.storage {
                colocate_with.clone_from(&d.colocate_with);
                if let Some(dist) = &d.distributed_by {
                    let _ = writeln!(p_buf_dist(&mut q_buf), "{dist:?}");
                }
                if let Some(cw) = &d.colocate_with {
                    let _ = writeln!(q_buf, "colocate_with:{cw}");
                }
                let mut sorted_props: BTreeMap<String, String> = BTreeMap::new();
                for (k, v) in &d.properties {
                    if k.eq_ignore_ascii_case("colocate_with") {
                        if colocate_with.is_none() {
                            colocate_with = Some(v.clone());
                        }
                        let _ = writeln!(q_buf, "prop:colocate_with={v}");
                    } else if k.eq_ignore_ascii_case("storage_vault_name") {
                        let _ = writeln!(q_buf, "prop:storage_vault_name={v}");
                    } else {
                        sorted_props.insert(k.to_ascii_lowercase(), v.clone());
                    }
                }
                for (k, v) in sorted_props {
                    let _ = writeln!(p_buf, "prop:{k}={v}");
                }
            }

            let query_sha = format!("sha256:{}", sha256_hex(q_buf.as_bytes()));
            let props_sha = format!("sha256:{}", sha256_hex(p_buf.as_bytes()));
            let mtmv_props = MtmvProperties {
                refresh_mode: normalize_refresh_mode(refresh),
                refresh_tier,
                colocate_with,
                allow_mtmv_rebuild,
            };
            (
                "mtmv".to_string(),
                Some(query_sha),
                Some(props_sha),
                Some(mtmv_props),
            )
        }
        ModelKind::External => ("external".to_string(), None, None, None),
        ModelKind::Full
        | ModelKind::IncrementalByTimeRange { .. }
        | ModelKind::IncrementalByUniqueKey { .. }
        | ModelKind::ScdType2 { .. }
        | ModelKind::Seed => ("table".to_string(), None, None, None),
    }
}

fn p_buf_dist(buf: &mut String) -> &mut String {
    buf.push_str("dist:");
    buf
}

fn format_quoted_fqn(name: &CanonicalTableRef) -> String {
    [
        name.metalake.as_deref(),
        name.catalog.as_deref(),
        name.schema.as_deref(),
        Some(name.table.as_str()),
    ]
    .into_iter()
    .flatten()
    .map(|p| format!("`{p}`"))
    .collect::<Vec<_>>()
    .join(".")
}

fn render_bundle_object_sql(
    model: &LoadedModel,
    expanded_query: Option<&Query>,
    output_columns: &[BundleColumn],
    build_mode: Option<&str>,
) -> String {
    let fqn = format_quoted_fqn(&model.canonical_name);
    let body = expanded_query
        .or(model.def.query.as_ref())
        .map(format_query_sql);

    match &model.def.header.kind {
        ModelKind::View => {
            let q = body.unwrap_or_else(|| "SELECT 1".to_string());
            format!("CREATE OR REPLACE VIEW {fqn} AS\n{q};\n")
        }
        ModelKind::MaterializedView {
            refresh,
            partition_by,
        } => {
            let build = build_mode.unwrap_or("DEFERRED");
            let refresh_clause = normalize_refresh_clause(refresh);
            let mut out = format!(
                "CREATE MATERIALIZED VIEW IF NOT EXISTS {fqn}\nBUILD {build}\nREFRESH AUTO {refresh_clause}"
            );
            if !partition_by.is_empty() {
                out.push_str("\nPARTITION BY (");
                for (i, expr) in partition_by.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    out.push_str(&format_expr_inline(expr));
                }
                out.push(')');
            }
            if let Some(StorageSpec::Doris(d)) = &model.def.header.storage {
                append_doris_bundle_clauses(&mut out, d, false, true);
            }
            let q = body.unwrap_or_else(|| "SELECT 1".to_string());
            let _ = writeln!(out, "\nAS\n{q};");
            out
        }
        ModelKind::External => {
            format!("-- external model {fqn}\n")
        }
        ModelKind::Seed => {
            format!("-- seed model {fqn}\n")
        }
        ModelKind::Full
        | ModelKind::IncrementalByTimeRange { .. }
        | ModelKind::IncrementalByUniqueKey { .. }
        | ModelKind::ScdType2 { .. } => {
            let mut out = format!("CREATE TABLE IF NOT EXISTS {fqn}");
            if body.is_none() && !output_columns.is_empty() {
                out.push_str(" (\n");
                for (i, c) in output_columns.iter().enumerate() {
                    if i > 0 {
                        out.push_str(",\n");
                    }
                    let ty = c.data_type.as_deref().unwrap_or("STRING");
                    let null_kw = if c.nullable { "NULL" } else { "NOT NULL" };
                    let _ = write!(out, "  `{}` {ty} {null_kw}", c.name);
                }
                out.push_str("\n)");
            }
            match &model.def.header.storage {
                Some(StorageSpec::Doris(d)) => {
                    append_doris_bundle_clauses(&mut out, d, true, false);
                }
                Some(StorageSpec::Iceberg(ice)) => {
                    if !ice.partition_by.is_empty() {
                        out.push_str("\nPARTITION BY (");
                        for (i, e) in ice.partition_by.iter().enumerate() {
                            if i > 0 {
                                out.push_str(", ");
                            }
                            out.push_str(&format_expr_inline(e));
                        }
                        out.push(')');
                    }
                    append_sorted_properties(&mut out, &ice.properties, None);
                }
                Some(StorageSpec::HybridTiered(hyb)) => {
                    if let HotTierSpec::Managed(d) = &hyb.hot {
                        append_doris_bundle_clauses(&mut out, d, true, false);
                    }
                }
                None => {}
            }
            if let Some(q) = body {
                let _ = writeln!(out, "\nAS\n{q};");
            } else {
                out.push_str(";\n");
            }
            out
        }
    }
}

fn append_doris_bundle_clauses(
    out: &mut String,
    d: &DorisStorageSpec,
    include_key_and_part: bool,
    colocate_in_props: bool,
) {
    if include_key_and_part {
        if let Some(km) = &d.key_model {
            let kw = match km.key_type {
                DorisKeyType::Duplicate => "DUPLICATE KEY",
                DorisKeyType::Unique => "UNIQUE KEY",
                DorisKeyType::Aggregate => "AGGREGATE KEY",
            };
            let cols: Vec<&str> = km.columns.iter().map(|c| c.value.as_str()).collect();
            let _ = write!(out, "\n{kw} ({})", cols.join(", "));
        }
        if let Some(pb) = &d.partition_by {
            let _ = write!(out, "\nPARTITION BY {pb}");
        }
    }
    if let Some(dist) = &d.distributed_by {
        match dist {
            DorisDistribution::Hash { columns, buckets } => {
                let cols: Vec<&str> = columns.iter().map(|c| c.value.as_str()).collect();
                let b = format_buckets(buckets);
                let _ = write!(
                    out,
                    "\nDISTRIBUTED BY HASH({}) BUCKETS {b}",
                    cols.join(", ")
                );
            }
            DorisDistribution::Random { buckets } => {
                let b = format_buckets(buckets);
                let _ = write!(out, "\nDISTRIBUTED BY RANDOM BUCKETS {b}");
            }
        }
    }
    for idx in &d.indexes {
        let cols: Vec<&str> = idx.columns.iter().map(|c| c.value.as_str()).collect();
        let _ = write!(out, "\nINDEX {} ({})", idx.name.value, cols.join(", "));
        if let Some(u) = &idx.using {
            let _ = write!(out, " USING {u}");
        }
        if !idx.properties.is_empty() {
            append_inline_properties(out, &idx.properties);
        }
    }
    let extra_colocate = if colocate_in_props {
        d.colocate_with.as_deref()
    } else {
        None
    };
    append_sorted_properties(out, &d.properties, extra_colocate);
}

fn append_inline_properties(out: &mut String, props: &[(String, String)]) {
    let sorted: BTreeMap<&str, &str> = props
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    out.push_str(" PROPERTIES (");
    for (i, (k, v)) in sorted.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        let _ = write!(out, "\"{k}\" = \"{v}\"");
    }
    out.push(')');
}

fn append_sorted_properties(
    out: &mut String,
    props: &[(String, String)],
    extra_colocate: Option<&str>,
) {
    let mut sorted: BTreeMap<String, String> = BTreeMap::new();
    for (k, v) in props {
        sorted.insert(k.clone(), v.clone());
    }
    if let Some(cw) = extra_colocate {
        if !sorted
            .keys()
            .any(|k| k.eq_ignore_ascii_case("colocate_with"))
        {
            sorted.insert("colocate_with".to_string(), cw.to_string());
        }
    }
    if sorted.is_empty() {
        return;
    }
    out.push_str("\nPROPERTIES (\n");
    for (i, (k, v)) in sorted.iter().enumerate() {
        if i > 0 {
            out.push_str(",\n");
        }
        let _ = write!(out, "  \"{k}\" = \"{v}\"");
    }
    out.push_str("\n)");
}

fn format_buckets(b: &DorisBuckets) -> String {
    match b {
        DorisBuckets::Count(n) => n.to_string(),
        DorisBuckets::Auto => "AUTO".to_string(),
        DorisBuckets::Template(t) => t.clone(),
    }
}

fn normalize_refresh_mode(raw: &str) -> String {
    let upper = raw.trim().to_ascii_uppercase();
    if upper == "MANUAL" || upper == "ON MANUAL" {
        "MANUAL".to_string()
    } else if upper == "COMMIT" || upper == "ON COMMIT" {
        "COMMIT".to_string()
    } else {
        upper
    }
}

fn normalize_refresh_clause(raw: &str) -> String {
    let trimmed = raw.trim();
    let upper = trimmed.to_ascii_uppercase();
    if upper == "MANUAL" {
        "ON MANUAL".to_string()
    } else if upper == "COMMIT" {
        "ON COMMIT".to_string()
    } else if upper.starts_with("ON ") {
        trimmed.to_string()
    } else {
        format!("ON {trimmed}")
    }
}

fn format_query_sql(query: &Query) -> String {
    let rendered = format_file(
        &[FileItem::Statement(Statement::Query(Box::new(
            query.clone(),
        )))],
        &TriviaStore::default(),
    );
    rendered.trim().trim_end_matches(';').trim().to_string()
}

fn format_expr_inline(expr: &Expr) -> String {
    let dummy_select = Select {
        hints: Vec::new(),
        distinct: false,
        projection: vec![SelectItem::Expr {
            expr: expr.clone(),
            alias: None,
        }],
        from: Vec::new(),
        where_clause: None,
        group_by: Vec::new(),
        having: None,
        qualify: None,
    };
    let dummy_q = Query {
        with: Vec::new(),
        body: SetExpr::Select(Box::new(dummy_select)),
        order_by: Vec::new(),
        limit: None,
        offset: None,
        span: karst_syntax::Span::default(),
    };
    let rendered = format_file(
        &[FileItem::Statement(Statement::Query(Box::new(dummy_q)))],
        &TriviaStore::default(),
    );
    rendered
        .strip_prefix("SELECT\n  ")
        .unwrap_or(&rendered)
        .trim()
        .trim_end_matches(';')
        .to_string()
}

fn sanitize_filename(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "object".to_string()
    } else {
        trimmed.to_string()
    }
}

fn compute_bundle_digest(
    api_version: &str,
    bundle: &str,
    tier: &str,
    plane: &str,
    requires_chains: &BTreeMap<String, String>,
    objects: &[BundleObject],
    retired: &[RetiredObject],
) -> String {
    let mut buf = String::new();
    let _ = writeln!(buf, "api_version:{api_version}");
    let _ = writeln!(buf, "bundle:{bundle}");
    let _ = writeln!(buf, "tier:{tier}");
    let _ = writeln!(buf, "plane:{plane}");
    for (c, v) in requires_chains {
        let _ = writeln!(buf, "requires:{c}={v}");
    }
    for obj in objects {
        let _ = writeln!(
            buf,
            "obj:{}:{}:{}:{}",
            obj.fqn, obj.kind, obj.sql_file, obj.sha256
        );
        if let Some(q) = &obj.query_sha256 {
            let _ = writeln!(buf, "qsha:{q}");
        }
        if let Some(p) = &obj.properties_sha256 {
            let _ = writeln!(buf, "psha:{p}");
        }
    }
    for r in retired {
        let _ = writeln!(
            buf,
            "ret:{}:{}:{:?}:{:?}:{:?}",
            r.name, r.kind, r.catalog, r.schema, r.retired_after
        );
    }
    format!("sha256:{}", sha256_hex(buf.as_bytes()))
}

#[allow(clippy::too_many_arguments)]
fn collect_model_chain_requirements(
    model: &LoadedModel,
    expanded_query: Option<&Query>,
    bound_columns: &[BoundColumn],
    node: &crate::dag::ModelNode,
    project: &LoadedProject,
    catalog: &InMemoryCatalog,
    provenance: &MigrationProvenance,
    requires_chains: &mut BTreeMap<String, String>,
) {
    let mut collector = ColumnUsageCollector {
        default_metalake: project.config.default_metalake.as_deref(),
        default_catalog: project.config.default_catalog.as_deref(),
        default_schema: project.config.default_schema.as_deref(),
        catalog,
        used_columns: BTreeMap::new(),
        wildcard_tables: BTreeSet::new(),
        referenced_tables: BTreeSet::new(),
    };

    if let Some(q) = expanded_query.or(model.def.query.as_ref()) {
        collector.visit_query(q, &BTreeSet::new(), &[]);
    }

    for col in bound_columns {
        for origin in &col.origins {
            collector.referenced_tables.insert(origin.table.clone());
            collector
                .used_columns
                .entry(origin.table.clone())
                .or_default()
                .insert(origin.column.to_ascii_lowercase());
        }
    }

    for ext in &node.external_sources {
        collector.referenced_tables.insert(ext.clone());
    }

    for tbl in &collector.referenced_tables {
        if let Some(prov) = provenance.lookup(tbl) {
            let mut req_ver = prov.table_version.as_str();
            if collector.wildcard_tables.contains(tbl) {
                for col_ver in prov.column_versions.values() {
                    if compare_migration_versions(col_ver, req_ver) == Ordering::Greater {
                        req_ver = col_ver.as_str();
                    }
                }
            } else if let Some(cols) = collector.used_columns.get(tbl) {
                for col_name in cols {
                    if let Some(col_ver) = prov.column_versions.get(col_name) {
                        if compare_migration_versions(col_ver, req_ver) == Ordering::Greater {
                            req_ver = col_ver.as_str();
                        }
                    }
                }
            }
            merge_required_chain(requires_chains, &prov.chain, req_ver);
        }
        if let Some(trans) = provenance.lookup_transitive_chains(tbl) {
            for (chain, ver) in trans {
                merge_required_chain(requires_chains, chain, ver);
            }
        }
    }
}

fn merge_required_chain(requires_chains: &mut BTreeMap<String, String>, chain: &str, ver: &str) {
    if ver.is_empty() {
        return;
    }
    requires_chains
        .entry(chain.to_string())
        .and_modify(|existing| {
            if compare_migration_versions(ver, existing) == Ordering::Greater {
                *existing = ver.to_string();
            }
        })
        .or_insert_with(|| ver.to_string());
}

#[derive(Clone)]
struct ScopeEntry {
    qualifier: Option<String>,
    table: Option<CanonicalTableRef>,
}

struct ColumnUsageCollector<'a> {
    default_metalake: Option<&'a str>,
    default_catalog: Option<&'a str>,
    default_schema: Option<&'a str>,
    catalog: &'a InMemoryCatalog,
    used_columns: BTreeMap<CanonicalTableRef, BTreeSet<String>>,
    wildcard_tables: BTreeSet<CanonicalTableRef>,
    referenced_tables: BTreeSet<CanonicalTableRef>,
}

impl ColumnUsageCollector<'_> {
    fn visit_query(
        &mut self,
        query: &Query,
        outer_ctes: &BTreeSet<String>,
        outer_scopes: &[ScopeEntry],
    ) {
        let mut ctes = outer_ctes.clone();
        for cte in &query.with {
            let cte_lc = cte.name.value.to_ascii_lowercase();
            let mut inner_ctes = ctes.clone();
            inner_ctes.insert(cte_lc.clone());
            self.visit_query(&cte.query, &inner_ctes, outer_scopes);
            ctes.insert(cte_lc);
        }

        let body_scopes = self.visit_set_expr(&query.body, &ctes, outer_scopes);
        let mut combined = body_scopes;
        combined.extend_from_slice(outer_scopes);

        for ord in &query.order_by {
            self.visit_expr(&ord.expr, &ctes, &combined);
        }
        if let Some(lim) = &query.limit {
            self.visit_expr(lim, &ctes, &combined);
        }
        if let Some(off) = &query.offset {
            self.visit_expr(off, &ctes, &combined);
        }
    }

    fn visit_set_expr(
        &mut self,
        body: &SetExpr,
        ctes: &BTreeSet<String>,
        outer_scopes: &[ScopeEntry],
    ) -> Vec<ScopeEntry> {
        match body {
            SetExpr::Select(sel) => self.visit_select(sel, ctes, outer_scopes),
            SetExpr::SetOp { left, right, .. } => {
                let l = self.visit_set_expr(left, ctes, outer_scopes);
                let _ = self.visit_set_expr(right, ctes, outer_scopes);
                l
            }
            SetExpr::Values(rows) => {
                for row in rows {
                    for e in row {
                        self.visit_expr(e, ctes, outer_scopes);
                    }
                }
                Vec::new()
            }
        }
    }

    fn visit_select(
        &mut self,
        sel: &Select,
        ctes: &BTreeSet<String>,
        outer_scopes: &[ScopeEntry],
    ) -> Vec<ScopeEntry> {
        let mut local_scopes = Vec::new();
        for twj in &sel.from {
            self.collect_twj_scopes(twj, ctes, outer_scopes, &mut local_scopes);
        }

        let mut all_scopes = local_scopes.clone();
        all_scopes.extend_from_slice(outer_scopes);

        for twj in &sel.from {
            for lv in &twj.lateral_views {
                self.visit_expr(&lv.function, ctes, &all_scopes);
            }
            for j in &twj.joins {
                if let Some(JoinConstraint::On(e)) = &j.constraint {
                    self.visit_expr(e, ctes, &all_scopes);
                }
            }
        }

        for item in &sel.projection {
            match item {
                SelectItem::Wildcard => {
                    for s in &local_scopes {
                        if let Some(tbl) = &s.table {
                            self.wildcard_tables.insert(tbl.clone());
                        }
                    }
                }
                SelectItem::QualifiedWildcard(tr) => {
                    if let Some(qual) = tr.parts.last().map(|p| p.value.to_ascii_lowercase()) {
                        for s in &local_scopes {
                            if s.qualifier.as_deref() == Some(qual.as_str()) {
                                if let Some(tbl) = &s.table {
                                    self.wildcard_tables.insert(tbl.clone());
                                }
                            }
                        }
                    }
                }
                SelectItem::Expr { expr, .. } => {
                    self.visit_expr(expr, ctes, &all_scopes);
                }
            }
        }

        if let Some(w) = &sel.where_clause {
            self.visit_expr(w, ctes, &all_scopes);
        }
        for g in &sel.group_by {
            self.visit_expr(g, ctes, &all_scopes);
        }
        if let Some(h) = &sel.having {
            self.visit_expr(h, ctes, &all_scopes);
        }
        if let Some(q) = &sel.qualify {
            self.visit_expr(q, ctes, &all_scopes);
        }

        local_scopes
    }

    fn collect_twj_scopes(
        &mut self,
        twj: &TableWithJoins,
        ctes: &BTreeSet<String>,
        outer_scopes: &[ScopeEntry],
        out: &mut Vec<ScopeEntry>,
    ) {
        self.collect_table_factor_scope(&twj.relation, ctes, outer_scopes, out);
        for j in &twj.joins {
            self.collect_table_factor_scope(&j.relation, ctes, outer_scopes, out);
        }
    }

    fn collect_table_factor_scope(
        &mut self,
        tf: &TableFactor,
        ctes: &BTreeSet<String>,
        outer_scopes: &[ScopeEntry],
        out: &mut Vec<ScopeEntry>,
    ) {
        match tf {
            TableFactor::Table { name, alias, .. } => {
                let qual = alias
                    .as_ref()
                    .map(|a| a.value.to_ascii_lowercase())
                    .or_else(|| name.parts.last().map(|p| p.value.to_ascii_lowercase()));
                if name.parts.len() == 1 && ctes.contains(&name.parts[0].value.to_ascii_lowercase())
                {
                    out.push(ScopeEntry {
                        qualifier: qual,
                        table: None,
                    });
                    return;
                }
                let resolved = CanonicalTableRef::resolve(
                    name,
                    self.default_metalake,
                    self.default_catalog,
                    self.default_schema,
                );
                if let Some(t) = &resolved {
                    self.referenced_tables.insert(t.clone());
                }
                out.push(ScopeEntry {
                    qualifier: qual,
                    table: resolved,
                });
            }
            TableFactor::Derived { subquery, alias } => {
                self.visit_query(subquery, ctes, outer_scopes);
                out.push(ScopeEntry {
                    qualifier: alias.as_ref().map(|a| a.value.to_ascii_lowercase()),
                    table: None,
                });
            }
        }
    }

    fn visit_expr(&mut self, expr: &Expr, ctes: &BTreeSet<String>, scopes: &[ScopeEntry]) {
        match expr {
            Expr::Ident(id) => {
                if id.value != "*" {
                    self.record_column(None, &id.value, scopes);
                }
            }
            Expr::CompoundIdent(parts) => {
                if let Some(col) = parts.last() {
                    if col.value != "*" {
                        let qual = if parts.len() >= 2 {
                            Some(parts[parts.len() - 2].value.as_str())
                        } else {
                            None
                        };
                        self.record_column(qual, &col.value, scopes);
                    }
                }
            }
            Expr::UnaryOp { expr: inner, .. }
            | Expr::IsNull { expr: inner, .. }
            | Expr::Cast { expr: inner, .. }
            | Expr::Interval { value: inner, .. }
            | Expr::Lambda { body: inner, .. }
            | Expr::Extract { expr: inner, .. } => {
                self.visit_expr(inner, ctes, scopes);
            }
            Expr::BinaryOp { left, right, .. }
            | Expr::Subscript {
                expr: left,
                index: right,
            } => {
                self.visit_expr(left, ctes, scopes);
                self.visit_expr(right, ctes, scopes);
            }
            Expr::InList { expr, list, .. } => {
                self.visit_expr(expr, ctes, scopes);
                for item in list {
                    self.visit_expr(item, ctes, scopes);
                }
            }
            Expr::InSubquery { expr, subquery, .. } => {
                self.visit_expr(expr, ctes, scopes);
                self.visit_query(subquery, ctes, scopes);
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                self.visit_expr(expr, ctes, scopes);
                self.visit_expr(low, ctes, scopes);
                self.visit_expr(high, ctes, scopes);
            }
            Expr::Case {
                operand,
                when_then,
                else_expr,
            } => {
                if let Some(op) = operand {
                    self.visit_expr(op, ctes, scopes);
                }
                for (w, t) in when_then {
                    self.visit_expr(w, ctes, scopes);
                    self.visit_expr(t, ctes, scopes);
                }
                if let Some(el) = else_expr {
                    self.visit_expr(el, ctes, scopes);
                }
            }
            Expr::Function {
                args, filter, over, ..
            } => {
                for a in args {
                    self.visit_expr(a, ctes, scopes);
                }
                if let Some(pred) = filter {
                    self.visit_expr(pred, ctes, scopes);
                }
                if let Some(w) = over {
                    for p in &w.partition_by {
                        self.visit_expr(p, ctes, scopes);
                    }
                    for o in &w.order_by {
                        self.visit_expr(&o.expr, ctes, scopes);
                    }
                }
            }
            Expr::MacroCall { args, .. }
            | Expr::ArrayLit(args)
            | Expr::Rollup(args)
            | Expr::Cube(args) => {
                for a in args {
                    self.visit_expr(a, ctes, scopes);
                }
            }
            Expr::GroupingSets(sets) => {
                for set in sets {
                    for e in set {
                        self.visit_expr(e, ctes, scopes);
                    }
                }
            }
            Expr::Subquery(q) | Expr::Exists { subquery: q, .. } => {
                self.visit_query(q, ctes, scopes);
            }
            Expr::Number(_)
            | Expr::String(_)
            | Expr::Bool(_)
            | Expr::Null
            | Expr::MacroVar(_)
            | Expr::Error(_) => {}
        }
    }

    fn record_column(&mut self, qual: Option<&str>, col: &str, scopes: &[ScopeEntry]) {
        let col_lc = col.to_ascii_lowercase();
        if let Some(q) = qual {
            let q_lc = q.to_ascii_lowercase();
            for s in scopes {
                if s.qualifier.as_deref() == Some(q_lc.as_str()) {
                    if let Some(tbl) = &s.table {
                        self.used_columns
                            .entry(tbl.clone())
                            .or_default()
                            .insert(col_lc.clone());
                    }
                }
            }
            return;
        }

        let mut matched_known = false;
        let mut table_scopes: Vec<&CanonicalTableRef> = Vec::new();
        for s in scopes {
            if let Some(tbl) = &s.table {
                table_scopes.push(tbl);
                if let Some(meta) = self.catalog.get_table(tbl) {
                    if meta
                        .columns
                        .iter()
                        .any(|c| c.name.eq_ignore_ascii_case(&col_lc))
                    {
                        self.used_columns
                            .entry(tbl.clone())
                            .or_default()
                            .insert(col_lc.clone());
                        matched_known = true;
                    }
                }
            }
        }
        if !matched_known && table_scopes.len() == 1 {
            self.used_columns
                .entry(table_scopes[0].clone())
                .or_default()
                .insert(col_lc);
        }
    }
}

fn strip_toml_comment(line: &str) -> &str {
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

fn unquote_toml_str(s: &str) -> String {
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        s[1..s.len() - 1].to_string()
    } else {
        s.to_string()
    }
}
