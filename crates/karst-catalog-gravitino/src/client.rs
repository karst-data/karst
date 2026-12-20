//! Gravitino REST + Iceberg REST Catalog client covering all 6 architecture endpoints
//! and producing frozen `CatalogSnapshot`s.

use std::collections::{BTreeMap, BTreeSet};

use karst_net::TlsConfig;
use karst_semantics::{
    CanonicalTableRef, CatalogSnapshot, ColumnMeta, SemanticRelation, StorageKind, TableMeta,
};

use crate::http::{HttpAuth, HttpClient};
use crate::json::{parse_json, JsonValue};
use crate::types::parse_gravitino_type;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogInfo {
    pub name: String,
    pub catalog_type: String,
    pub provider: String,
    pub comment: Option<String>,
    pub properties: BTreeMap<String, String>,
}

impl CatalogInfo {
    #[must_use]
    pub fn storage_kind(&self) -> StorageKind {
        let p = self.provider.to_ascii_lowercase();
        if p.contains("doris") {
            StorageKind::DorisInternal
        } else if p.contains("paimon") {
            StorageKind::Paimon
        } else if p.contains("hive") {
            StorageKind::Hive
        } else {
            StorageKind::Iceberg
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TableUpdate {
    UpdateComment(String),
    UpdateColumnComment {
        field_name: Vec<String>,
        new_comment: String,
    },
    SetProperty {
        property: String,
        value: String,
    },
    RemoveProperty(String),
}

impl TableUpdate {
    #[must_use]
    pub fn to_json(&self) -> JsonValue {
        let mut map = BTreeMap::new();
        match self {
            Self::UpdateComment(comment) => {
                map.insert(
                    "@type".to_string(),
                    JsonValue::String("updateComment".to_string()),
                );
                map.insert("newComment".to_string(), JsonValue::String(comment.clone()));
            }
            Self::UpdateColumnComment {
                field_name,
                new_comment,
            } => {
                map.insert(
                    "@type".to_string(),
                    JsonValue::String("updateColumnComment".to_string()),
                );
                map.insert(
                    "fieldName".to_string(),
                    JsonValue::Array(field_name.iter().cloned().map(JsonValue::String).collect()),
                );
                map.insert(
                    "newComment".to_string(),
                    JsonValue::String(new_comment.clone()),
                );
            }
            Self::SetProperty { property, value } => {
                map.insert(
                    "@type".to_string(),
                    JsonValue::String("setProperty".to_string()),
                );
                map.insert("property".to_string(), JsonValue::String(property.clone()));
                map.insert("value".to_string(), JsonValue::String(value.clone()));
            }
            Self::RemoveProperty(property) => {
                map.insert(
                    "@type".to_string(),
                    JsonValue::String("removeProperty".to_string()),
                );
                map.insert("property".to_string(), JsonValue::String(property.clone()));
            }
        }
        JsonValue::Object(map)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableMetadataPushPlan {
    pub metalake: String,
    pub catalog: String,
    pub schema: String,
    pub table: String,
    pub updates: Vec<TableUpdate>,
    pub table_tags: Vec<String>,
    pub column_tags: BTreeMap<String, Vec<String>>,
}

impl TableMetadataPushPlan {
    #[must_use]
    pub fn required_tags(&self) -> BTreeSet<String> {
        let mut out: BTreeSet<String> = self.table_tags.iter().cloned().collect();
        for ctags in self.column_tags.values() {
            out.extend(ctags.iter().cloned());
        }
        out
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.updates.is_empty() && self.table_tags.is_empty() && self.column_tags.is_empty()
    }

    #[must_use]
    pub fn to_json_value(&self) -> JsonValue {
        let mut m = BTreeMap::new();
        m.insert(
            "metalake".to_string(),
            JsonValue::String(self.metalake.clone()),
        );
        m.insert(
            "catalog".to_string(),
            JsonValue::String(self.catalog.clone()),
        );
        m.insert("schema".to_string(), JsonValue::String(self.schema.clone()));
        m.insert("table".to_string(), JsonValue::String(self.table.clone()));
        m.insert(
            "updates".to_string(),
            JsonValue::Array(self.updates.iter().map(TableUpdate::to_json).collect()),
        );
        m.insert(
            "table_tags".to_string(),
            JsonValue::Array(
                self.table_tags
                    .iter()
                    .cloned()
                    .map(JsonValue::String)
                    .collect(),
            ),
        );
        let mut ctags_obj = BTreeMap::new();
        for (col, tags) in &self.column_tags {
            ctags_obj.insert(
                col.clone(),
                JsonValue::Array(tags.iter().cloned().map(JsonValue::String).collect()),
            );
        }
        m.insert("column_tags".to_string(), JsonValue::Object(ctags_obj));
        JsonValue::Object(m)
    }
}

/// Build a deterministic `TableMetadataPushPlan` translating a `TableMeta` (table/column
/// comments, domain, semantic relations, enum values, and table/column tags) into
/// Gravitino REST updates and tag associations.
pub fn plan_table_metadata_push(
    metalake: &str,
    default_catalog: Option<&str>,
    default_schema: Option<&str>,
    meta: &TableMeta,
) -> Result<TableMetadataPushPlan, String> {
    let ml = metalake.trim();
    if ml.is_empty() {
        return Err("Gravitino metadata push requires a non-empty `metalake`".to_string());
    }
    let catalog = meta
        .table
        .catalog
        .as_deref()
        .or(default_catalog)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            format!(
                "table `{}` is missing `catalog` for Gravitino push",
                meta.table.display_fqn()
            )
        })?
        .to_string();
    let schema = meta
        .table
        .schema
        .as_deref()
        .or(default_schema)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            format!(
                "table `{}` is missing `schema` for Gravitino push",
                meta.table.display_fqn()
            )
        })?
        .to_string();

    let mut updates = Vec::new();
    if let Some(comm) = meta.comment() {
        updates.push(TableUpdate::UpdateComment(comm.to_string()));
    }
    if let Some(dom) = meta.domain() {
        updates.push(TableUpdate::SetProperty {
            property: "karst.domain".to_string(),
            value: dom.to_string(),
        });
    }
    let rels = meta.relations();
    if !rels.is_empty() {
        let encoded: Vec<String> = rels.iter().map(SemanticRelation::encode).collect();
        updates.push(TableUpdate::SetProperty {
            property: "karst.relations".to_string(),
            value: encoded.join("; "),
        });
    }

    let mut column_tags = BTreeMap::new();
    for col in &meta.columns {
        if let Some(ccomm) = col
            .comment
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            updates.push(TableUpdate::UpdateColumnComment {
                field_name: vec![col.name.clone()],
                new_comment: ccomm.to_string(),
            });
        }
        let evals = meta.column_enum_values(&col.name);
        if !evals.is_empty() {
            updates.push(TableUpdate::SetProperty {
                property: format!("karst.col.{}.enum_values", col.name.to_ascii_lowercase()),
                value: evals.join(", "),
            });
        }
        let ctags: Vec<String> = meta.column_tags(&col.name).into_iter().collect();
        if !ctags.is_empty() {
            column_tags.insert(col.name.clone(), ctags);
        }
    }

    let table_tags: Vec<String> = meta.tags.iter().cloned().collect();

    Ok(TableMetadataPushPlan {
        metalake: ml.to_string(),
        catalog,
        schema,
        table: meta.table.table.clone(),
        updates,
        table_tags,
        column_tags,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromotionMetadata<'a> {
    pub metalake: &'a str,
    pub catalog: &'a str,
    pub schema: &'a str,
    pub table: &'a str,
    pub plan_id: &'a str,
    pub env_name: &'a str,
    pub env_epoch: i64,
    pub snapshot_id: &'a str,
    pub data_hash: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IcebergRef {
    pub snapshot_id: i64,
    pub ref_type: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IcebergTableSnapshot {
    pub current_snapshot_id: Option<i64>,
    pub metadata_location: Option<String>,
    pub format_version: Option<i64>,
    pub refs: BTreeMap<String, IcebergRef>,
    pub field_ids: BTreeMap<String, i32>,
}

#[derive(Debug, Clone)]
pub struct GravitinoClient {
    base_url: String,
    http: HttpClient,
}

impl GravitinoClient {
    #[must_use]
    pub fn new(base_url: impl Into<String>, auth: HttpAuth) -> Self {
        let raw = base_url.into();
        let trimmed = raw.trim_end_matches('/').to_string();
        Self {
            base_url: trimmed,
            http: HttpClient::new(auth),
        }
    }

    #[must_use]
    pub fn with_timeout(mut self, timeout_secs: u64) -> Self {
        self.http.timeout_secs = timeout_secs;
        self
    }

    #[must_use]
    pub fn with_tls(mut self, tls: TlsConfig) -> Self {
        self.http.tls = tls;
        self
    }

    /// Endpoint 1: `GET /api/metalakes/{ml}/catalogs/{cat}`
    pub fn get_catalog(&self, metalake: &str, catalog: &str) -> Result<CatalogInfo, String> {
        let url = format!(
            "{}/api/metalakes/{metalake}/catalogs/{catalog}",
            self.base_url
        );
        let json = self.get_json(&url)?;
        let cat = json
            .get("catalog")
            .ok_or_else(|| "CatalogResponse missing `catalog`".to_string())?;
        let name = cat
            .get("name")
            .and_then(JsonValue::as_str)
            .unwrap_or(catalog)
            .to_string();
        let catalog_type = cat
            .get("type")
            .and_then(JsonValue::as_str)
            .unwrap_or("RELATIONAL")
            .to_string();
        let provider = cat
            .get("provider")
            .and_then(JsonValue::as_str)
            .unwrap_or("lakehouse-iceberg")
            .to_string();
        let comment = cat
            .get("comment")
            .and_then(JsonValue::as_str)
            .map(str::to_string);
        let properties = extract_string_map(cat.get("properties"));
        Ok(CatalogInfo {
            name,
            catalog_type,
            provider,
            comment,
            properties,
        })
    }

    /// Endpoint 2: `GET /api/metalakes/{ml}/catalogs/{cat}/schemas/{sch}/tables`
    pub fn list_tables(
        &self,
        metalake: &str,
        catalog: &str,
        schema: &str,
    ) -> Result<Vec<String>, String> {
        let url = format!(
            "{}/api/metalakes/{metalake}/catalogs/{catalog}/schemas/{schema}/tables",
            self.base_url
        );
        let json = self.get_json(&url)?;
        let idents = json
            .get("identifiers")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| "EntityListResponse missing `identifiers` array".to_string())?;
        let mut names = Vec::with_capacity(idents.len());
        for ident in idents {
            if let Some(name) = ident.get("name").and_then(JsonValue::as_str) {
                names.push(name.to_string());
            } else if let Some(name) = ident.as_str() {
                names.push(name.to_string());
            }
        }
        Ok(names)
    }

    /// Endpoint 3: `GET /api/metalakes/{ml}/catalogs/{cat}/schemas/{sch}/tables/{tbl}`
    pub fn get_table(
        &self,
        metalake: &str,
        catalog: &str,
        schema: &str,
        table: &str,
        storage: StorageKind,
    ) -> Result<TableMeta, String> {
        let url = format!(
            "{}/api/metalakes/{metalake}/catalogs/{catalog}/schemas/{schema}/tables/{table}",
            self.base_url
        );
        let json = self.get_json(&url)?;
        let tbl = json
            .get("table")
            .ok_or_else(|| "TableResponse missing `table`".to_string())?;
        let cols_arr = tbl
            .get("columns")
            .and_then(JsonValue::as_array)
            .ok_or_else(|| "TableDTO missing `columns` array".to_string())?;

        let mut columns = Vec::with_capacity(cols_arr.len());
        for col in cols_arr {
            let col_name = col
                .get("name")
                .and_then(JsonValue::as_str)
                .ok_or_else(|| "ColumnDTO missing `name`".to_string())?
                .to_string();
            let raw_ty = col
                .get("type")
                .ok_or_else(|| format!("ColumnDTO `{col_name}` missing `type`"))?;
            let data_type = parse_gravitino_type(raw_ty)?;
            let nullable = col
                .get("nullable")
                .and_then(JsonValue::as_bool)
                .unwrap_or(true);
            let comment = col
                .get("comment")
                .and_then(JsonValue::as_str)
                .map(str::to_string);
            columns.push(ColumnMeta {
                name: col_name,
                data_type,
                nullable,
                comment,
                field_id: None,
            });
        }

        let partition_keys = extract_partition_keys(tbl.get("partitioning"));
        let properties = extract_string_map(tbl.get("properties"));
        let table_comment = tbl
            .get("comment")
            .and_then(JsonValue::as_str)
            .map(str::to_string);

        let mut meta = TableMeta {
            table: CanonicalTableRef {
                metalake: Some(metalake.to_ascii_lowercase()),
                catalog: Some(catalog.to_ascii_lowercase()),
                schema: Some(schema.to_ascii_lowercase()),
                table: table.to_ascii_lowercase(),
            },
            storage,
            columns,
            partition_keys,
            properties,
            tags: BTreeSet::new(),
            upstream_version: None,
        };
        if let Some(comm) = table_comment {
            meta.set_comment(comm);
        }
        Ok(meta)
    }

    /// Endpoint 4: `GET /api/metalakes/{ml}/objects/table/{fullName}/tags?details=true`
    pub fn list_table_tags(
        &self,
        metalake: &str,
        catalog: &str,
        schema: &str,
        table: &str,
    ) -> Result<BTreeSet<String>, String> {
        let full_name = format!("{catalog}.{schema}.{table}");
        let url = format!(
            "{}/api/metalakes/{metalake}/objects/table/{full_name}/tags?details=true",
            self.base_url
        );
        let json = self.get_json(&url)?;
        let mut tags = BTreeSet::new();
        if let Some(arr) = json.get("tags").and_then(JsonValue::as_array) {
            for item in arr {
                if let Some(name) = item.get("name").and_then(JsonValue::as_str) {
                    tags.insert(name.to_string());
                }
            }
        } else if let Some(arr) = json.get("names").and_then(JsonValue::as_array) {
            for item in arr {
                if let Some(name) = item.as_str() {
                    tags.insert(name.to_string());
                }
            }
        }
        Ok(tags)
    }

    /// List tags attached to a specific column:
    /// `GET /api/metalakes/{ml}/objects/column/{cat}.{sch}.{tbl}.{col}/tags?details=true`
    pub fn list_column_tags(
        &self,
        metalake: &str,
        catalog: &str,
        schema: &str,
        table: &str,
        column: &str,
    ) -> Result<BTreeSet<String>, String> {
        let full_name = format!("{catalog}.{schema}.{table}.{column}");
        let url = format!(
            "{}/api/metalakes/{metalake}/objects/column/{full_name}/tags?details=true",
            self.base_url
        );
        let json = self.get_json(&url)?;
        Ok(parse_tags_response(&json))
    }

    /// List all defined tags in a metalake (`GET /api/metalakes/{ml}/tags`).
    pub fn list_metalake_tags(&self, metalake: &str) -> Result<BTreeSet<String>, String> {
        let url = format!("{}/api/metalakes/{metalake}/tags", self.base_url);
        let json = self.get_json(&url)?;
        Ok(parse_tags_response(&json))
    }

    /// Idempotently create a tag in `metalake` (`POST /api/metalakes/{ml}/tags`).
    /// HTTP 409 (`TagAlreadyExistsException`) is treated as success.
    pub fn ensure_tag(
        &self,
        metalake: &str,
        name: &str,
        comment: Option<&str>,
    ) -> Result<(), String> {
        let url = format!("{}/api/metalakes/{metalake}/tags", self.base_url);
        let mut body = BTreeMap::new();
        body.insert("name".to_string(), JsonValue::String(name.to_string()));
        if let Some(c) = comment {
            body.insert("comment".to_string(), JsonValue::String(c.to_string()));
        }
        let payload = JsonValue::Object(body).to_json_string();
        let resp = self
            .http
            .request("POST", &url, &[], Some(payload.as_bytes()))?;
        if resp.status == 409 {
            return Ok(());
        }
        if resp.status >= 400 {
            return Err(format!(
                "Gravitino POST `{url}` returned HTTP {}: {}",
                resp.status,
                String::from_utf8_lossy(&resp.body)
            ));
        }
        Ok(())
    }

    /// Associate and/or disassociate tags on a Gravitino metadata object
    /// (`object_type`: `"table"` or `"column"`, `full_name`: `cat.sch.tbl` or `cat.sch.tbl.col`).
    pub fn associate_object_tags(
        &self,
        metalake: &str,
        object_type: &str,
        full_name: &str,
        tags_to_add: &[String],
        tags_to_remove: &[String],
    ) -> Result<(), String> {
        if tags_to_add.is_empty() && tags_to_remove.is_empty() {
            return Ok(());
        }
        let url = format!(
            "{}/api/metalakes/{metalake}/objects/{object_type}/{full_name}/tags",
            self.base_url
        );
        let mut body = BTreeMap::new();
        body.insert(
            "tagsToAdd".to_string(),
            JsonValue::Array(tags_to_add.iter().cloned().map(JsonValue::String).collect()),
        );
        body.insert(
            "tagsToRemove".to_string(),
            JsonValue::Array(
                tags_to_remove
                    .iter()
                    .cloned()
                    .map(JsonValue::String)
                    .collect(),
            ),
        );
        let payload = JsonValue::Object(body).to_json_string();
        let resp = self
            .http
            .request("POST", &url, &[], Some(payload.as_bytes()))?;
        if resp.status >= 400 {
            return Err(format!(
                "Gravitino POST `{url}` returned HTTP {}: {}",
                resp.status,
                String::from_utf8_lossy(&resp.body)
            ));
        }
        Ok(())
    }

    /// Execute a single `TableMetadataPushPlan` against Gravitino `:8090`.
    pub fn push_table_metadata(&self, plan: &TableMetadataPushPlan) -> Result<(), String> {
        self.push_metadata_plans(std::slice::from_ref(plan))
    }

    /// Execute a batch of `TableMetadataPushPlan`s against Gravitino `:8090`, ensuring each
    /// distinct metalake tag once before updating table/column comments, properties, and tag links.
    pub fn push_metadata_plans(&self, plans: &[TableMetadataPushPlan]) -> Result<(), String> {
        let mut tags_by_metalake: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
        for p in plans {
            tags_by_metalake
                .entry(p.metalake.as_str())
                .or_default()
                .extend(p.required_tags());
        }
        for (ml, tags) in tags_by_metalake {
            for tag in tags {
                self.ensure_tag(ml, &tag, None)?;
            }
        }
        for p in plans {
            if !p.updates.is_empty() {
                self.update_table(&p.metalake, &p.catalog, &p.schema, &p.table, &p.updates)?;
            }
            let tbl_fqn = format!("{}.{}.{}", p.catalog, p.schema, p.table);
            if !p.table_tags.is_empty() {
                self.associate_object_tags(&p.metalake, "table", &tbl_fqn, &p.table_tags, &[])?;
            }
            for (col, ctags) in &p.column_tags {
                let col_fqn = format!("{tbl_fqn}.{col}");
                self.associate_object_tags(&p.metalake, "column", &col_fqn, ctags, &[])?;
            }
        }
        Ok(())
    }

    /// Endpoint 5: `PUT /api/metalakes/{ml}/catalogs/{cat}/schemas/{sch}/tables/{tbl}`
    pub fn update_table(
        &self,
        metalake: &str,
        catalog: &str,
        schema: &str,
        table: &str,
        updates: &[TableUpdate],
    ) -> Result<(), String> {
        let url = format!(
            "{}/api/metalakes/{metalake}/catalogs/{catalog}/schemas/{schema}/tables/{table}",
            self.base_url
        );
        let mut root = BTreeMap::new();
        root.insert(
            "updates".to_string(),
            JsonValue::Array(updates.iter().map(TableUpdate::to_json).collect()),
        );
        let payload = JsonValue::Object(root).to_json_string();
        let resp = self
            .http
            .request("PUT", &url, &[], Some(payload.as_bytes()))?;
        if resp.status >= 400 {
            return Err(format!(
                "Gravitino PUT `{url}` returned HTTP {}: {}",
                resp.status,
                String::from_utf8_lossy(&resp.body)
            ));
        }
        Ok(())
    }

    /// Push Karst promotion metadata properties back to Gravitino after environment promotion.
    pub fn push_promotion_metadata(&self, meta: &PromotionMetadata<'_>) -> Result<(), String> {
        let updates = [
            TableUpdate::SetProperty {
                property: "karst.env".to_string(),
                value: meta.env_name.to_string(),
            },
            TableUpdate::SetProperty {
                property: "karst.env_epoch".to_string(),
                value: meta.env_epoch.to_string(),
            },
            TableUpdate::SetProperty {
                property: "karst.plan_id".to_string(),
                value: meta.plan_id.to_string(),
            },
            TableUpdate::SetProperty {
                property: "karst.snapshot_id".to_string(),
                value: meta.snapshot_id.to_string(),
            },
            TableUpdate::SetProperty {
                property: "karst.data_hash".to_string(),
                value: meta.data_hash.to_string(),
            },
        ];
        self.update_table(
            meta.metalake,
            meta.catalog,
            meta.schema,
            meta.table,
            &updates,
        )
    }

    /// Endpoint 6: `GET {iceberg_base}/v1/{prefix}/namespaces/{ns}/tables/{tbl}`
    pub fn get_iceberg_table(
        &self,
        iceberg_base_url: &str,
        prefix: &str,
        namespace: &str,
        table: &str,
    ) -> Result<IcebergTableSnapshot, String> {
        let url = iceberg_table_url(iceberg_base_url, prefix, namespace, table);
        let json = self.get_json(&url)?;
        Ok(parse_iceberg_table_snapshot(&json))
    }

    /// Atomically fast-forward an Iceberg branch (e.g. `main`) to `source_branch`
    /// via Iceberg REST catalog table commit (`assert-ref-snapshot-id` + `set-snapshot-ref`),
    /// optionally recording a rollback tag on the promoted snapshot.
    #[allow(clippy::too_many_arguments)]
    pub fn fast_forward_iceberg_branch(
        &self,
        iceberg_base_url: &str,
        prefix: &str,
        namespace: &str,
        table: &str,
        target_branch: &str,
        source_branch: &str,
        rollback_tag: Option<&str>,
    ) -> Result<IcebergTableSnapshot, String> {
        let current = self.get_iceberg_table(iceberg_base_url, prefix, namespace, table)?;
        let source_snap_id = current
            .refs
            .get(source_branch)
            .map(|r| r.snapshot_id)
            .ok_or_else(|| {
                format!(
                    "Iceberg source branch `{source_branch}` not found on `{namespace}.{table}`"
                )
            })?;

        let mut requirements = Vec::new();
        if let Some(target_ref) = current.refs.get(target_branch) {
            let mut req = BTreeMap::new();
            req.insert(
                "type".to_string(),
                JsonValue::String("assert-ref-snapshot-id".to_string()),
            );
            req.insert(
                "ref".to_string(),
                JsonValue::String(target_branch.to_string()),
            );
            req.insert(
                "snapshot-id".to_string(),
                JsonValue::Int(target_ref.snapshot_id),
            );
            requirements.push(JsonValue::Object(req));
        }

        let mut updates = Vec::new();
        updates.push(set_snapshot_ref_update(
            target_branch,
            "branch",
            source_snap_id,
        ));
        if let Some(tag) = rollback_tag {
            updates.push(set_snapshot_ref_update(tag, "tag", source_snap_id));
        }

        let mut root = BTreeMap::new();
        root.insert("requirements".to_string(), JsonValue::Array(requirements));
        root.insert("updates".to_string(), JsonValue::Array(updates));
        let payload = JsonValue::Object(root).to_json_string();

        let url = iceberg_table_url(iceberg_base_url, prefix, namespace, table);
        let json = self.post_json(&url, &payload)?;
        Ok(parse_iceberg_table_snapshot(&json))
    }

    /// Snapshot all tables in `metalake.catalog.schema` into a frozen `CatalogSnapshot`.
    pub fn snapshot_schema(
        &self,
        metalake: &str,
        catalog: &str,
        schema: &str,
        iceberg_base_url: Option<&str>,
        iceberg_prefix: Option<&str>,
    ) -> Result<CatalogSnapshot, String> {
        let cat_info = self.get_catalog(metalake, catalog)?;
        let storage = cat_info.storage_kind();
        let table_names = self.list_tables(metalake, catalog, schema)?;

        let mut tables = BTreeMap::new();
        for tbl_name in table_names {
            let meta = self.fetch_enriched_table(
                metalake,
                catalog,
                schema,
                &tbl_name,
                storage,
                iceberg_base_url,
                iceberg_prefix,
            )?;
            tables.insert(meta.table.clone(), meta);
        }
        Ok(CatalogSnapshot { tables })
    }

    /// Snapshot an explicit list of 4-part table references into a frozen `CatalogSnapshot`.
    pub fn snapshot_tables(
        &self,
        refs: &[CanonicalTableRef],
        iceberg_base_url: Option<&str>,
        iceberg_prefix: Option<&str>,
    ) -> Result<CatalogSnapshot, String> {
        let mut catalog_storage_cache: BTreeMap<(String, String), StorageKind> = BTreeMap::new();
        let mut tables = BTreeMap::new();

        for tref in refs {
            let ml = tref.metalake.as_deref().ok_or_else(|| {
                format!(
                    "table reference `{}` is missing metalake for Gravitino resolution",
                    tref.display_fqn()
                )
            })?;
            let cat = tref.catalog.as_deref().ok_or_else(|| {
                format!(
                    "table reference `{}` is missing catalog for Gravitino resolution",
                    tref.display_fqn()
                )
            })?;
            let sch = tref.schema.as_deref().ok_or_else(|| {
                format!(
                    "table reference `{}` is missing schema for Gravitino resolution",
                    tref.display_fqn()
                )
            })?;

            let cache_key = (ml.to_string(), cat.to_string());
            let storage = if let Some(&cached) = catalog_storage_cache.get(&cache_key) {
                cached
            } else {
                let kind = self.get_catalog(ml, cat)?.storage_kind();
                catalog_storage_cache.insert(cache_key, kind);
                kind
            };

            let meta = self.fetch_enriched_table(
                ml,
                cat,
                sch,
                &tref.table,
                storage,
                iceberg_base_url,
                iceberg_prefix,
            )?;
            tables.insert(meta.table.clone(), meta);
        }

        Ok(CatalogSnapshot { tables })
    }

    #[allow(clippy::too_many_arguments)]
    fn fetch_enriched_table(
        &self,
        metalake: &str,
        catalog: &str,
        schema: &str,
        table: &str,
        storage: StorageKind,
        iceberg_base_url: Option<&str>,
        iceberg_prefix: Option<&str>,
    ) -> Result<TableMeta, String> {
        let mut meta = self.get_table(metalake, catalog, schema, table, storage)?;
        meta.tags = self.list_table_tags(metalake, catalog, schema, table)?;

        if storage == StorageKind::Iceberg {
            if let Some(ice_url) = iceberg_base_url {
                let pfx = iceberg_prefix.unwrap_or("");
                let ice = self.get_iceberg_table(ice_url, pfx, schema, table)?;
                if let Some(snap_id) = ice.current_snapshot_id {
                    meta.upstream_version = Some(snap_id.to_string());
                }
                for col in &mut meta.columns {
                    if let Some(&fid) = ice.field_ids.get(&col.name) {
                        col.field_id = Some(fid);
                    }
                }
            }
        }
        Ok(meta)
    }

    fn get_json(&self, url: &str) -> Result<JsonValue, String> {
        let resp = self.http.request("GET", url, &[], None)?;
        if resp.status >= 400 {
            return Err(format!(
                "GET `{url}` returned HTTP {}: {}",
                resp.status,
                String::from_utf8_lossy(&resp.body)
            ));
        }
        let body_str = std::str::from_utf8(&resp.body)
            .map_err(|_| format!("GET `{url}` returned non-UTF-8 JSON response"))?;
        parse_json(body_str)
    }

    fn post_json(&self, url: &str, payload: &str) -> Result<JsonValue, String> {
        let resp = self
            .http
            .request("POST", url, &[], Some(payload.as_bytes()))?;
        if resp.status >= 400 {
            return Err(format!(
                "POST `{url}` returned HTTP {}: {}",
                resp.status,
                String::from_utf8_lossy(&resp.body)
            ));
        }
        let body_str = std::str::from_utf8(&resp.body)
            .map_err(|_| format!("POST `{url}` returned non-UTF-8 JSON response"))?;
        parse_json(body_str)
    }
}

fn iceberg_table_url(iceberg_base_url: &str, prefix: &str, namespace: &str, table: &str) -> String {
    let base = iceberg_base_url.trim_end_matches('/');
    let pfx = prefix.trim_matches('/');
    if pfx.is_empty() {
        format!("{base}/v1/namespaces/{namespace}/tables/{table}")
    } else {
        format!("{base}/v1/{pfx}/namespaces/{namespace}/tables/{table}")
    }
}

fn set_snapshot_ref_update(ref_name: &str, ref_type: &str, snapshot_id: i64) -> JsonValue {
    let mut upd = BTreeMap::new();
    upd.insert(
        "action".to_string(),
        JsonValue::String("set-snapshot-ref".to_string()),
    );
    upd.insert(
        "ref-name".to_string(),
        JsonValue::String(ref_name.to_string()),
    );
    upd.insert("type".to_string(), JsonValue::String(ref_type.to_string()));
    upd.insert("snapshot-id".to_string(), JsonValue::Int(snapshot_id));
    JsonValue::Object(upd)
}

fn parse_iceberg_table_snapshot(json: &JsonValue) -> IcebergTableSnapshot {
    let metadata_location = json
        .get("metadata-location")
        .and_then(JsonValue::as_str)
        .map(str::to_string);
    let meta = json.get("metadata").unwrap_or(json);
    let current_snapshot_id = meta.get("current-snapshot-id").and_then(JsonValue::as_i64);
    let format_version = meta.get("format-version").and_then(JsonValue::as_i64);

    let mut refs = BTreeMap::new();
    if let Some(refs_obj) = meta.get("refs").and_then(JsonValue::as_object) {
        for (ref_name, ref_val) in refs_obj {
            if let Some(snap_id) = ref_val.get("snapshot-id").and_then(JsonValue::as_i64) {
                let ref_type = ref_val
                    .get("type")
                    .and_then(JsonValue::as_str)
                    .unwrap_or("branch")
                    .to_string();
                refs.insert(
                    ref_name.clone(),
                    IcebergRef {
                        snapshot_id: snap_id,
                        ref_type,
                    },
                );
            }
        }
    }

    let mut field_ids = BTreeMap::new();
    let current_schema_id = meta.get("current-schema-id").and_then(JsonValue::as_i64);
    if let Some(schemas) = meta.get("schemas").and_then(JsonValue::as_array) {
        let active_schema = schemas
            .iter()
            .find(|s| {
                current_schema_id.is_none()
                    || s.get("schema-id").and_then(JsonValue::as_i64) == current_schema_id
            })
            .or_else(|| schemas.first());
        if let Some(fields) = active_schema
            .and_then(|s| s.get("fields"))
            .and_then(JsonValue::as_array)
        {
            for f in fields {
                if let (Some(name), Some(id)) = (
                    f.get("name").and_then(JsonValue::as_str),
                    f.get("id").and_then(JsonValue::as_i64),
                ) {
                    if let Ok(id_i32) = i32::try_from(id) {
                        field_ids.insert(name.to_string(), id_i32);
                    }
                }
            }
        }
    }

    IcebergTableSnapshot {
        current_snapshot_id,
        metadata_location,
        format_version,
        refs,
        field_ids,
    }
}

fn parse_tags_response(json: &JsonValue) -> BTreeSet<String> {
    let mut tags = BTreeSet::new();
    if let Some(arr) = json.get("tags").and_then(JsonValue::as_array) {
        for item in arr {
            if let Some(name) = item.get("name").and_then(JsonValue::as_str) {
                tags.insert(name.to_string());
            }
        }
    } else if let Some(arr) = json.get("names").and_then(JsonValue::as_array) {
        for item in arr {
            if let Some(name) = item.as_str() {
                tags.insert(name.to_string());
            }
        }
    }
    tags
}

fn extract_string_map(val: Option<&JsonValue>) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(obj) = val.and_then(JsonValue::as_object) {
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                out.insert(k.clone(), s.to_string());
            }
        }
    }
    out
}

fn extract_partition_keys(val: Option<&JsonValue>) -> Vec<String> {
    let mut keys = Vec::new();
    let Some(arr) = val.and_then(JsonValue::as_array) else {
        return keys;
    };
    for part in arr {
        if let Some(field_arr) = part.get("fieldName").and_then(JsonValue::as_array) {
            let joined: Vec<&str> = field_arr.iter().filter_map(JsonValue::as_str).collect();
            if !joined.is_empty() {
                keys.push(joined.join("."));
            }
        } else if let Some(field) = part.get("fieldName").and_then(JsonValue::as_str) {
            keys.push(field.to_string());
        }
    }
    keys
}
