//! Unified Data Catalog Graph (`karst.dev/catalog-graph/v1`) and OpenLineage v2
//! `ColumnLineageDatasetFacet` exporters, including AST-inferred SQL `JOIN` edges.

use std::collections::{BTreeMap, BTreeSet};

use karst_semantics::{CanonicalTableRef, SemanticRelation, StorageKind, TableMeta, TransformKind};
use karst_syntax::ast::{
    BinaryOperator, Expr, JoinConstraint, JoinKind, ModelKind, Query, Select, SetExpr, TableFactor,
    TableWithJoins,
};

use crate::bundle::{
    column_origin_to_json, semantic_relation_to_json, transform_kind_str, ColumnLineageOrigin,
};
use crate::json::JsonValue;
use crate::lineage::ProjectLineage;
use crate::loader::LoadedProject;

pub const CATALOG_GRAPH_API_VERSION_V1: &str = "karst.dev/catalog-graph/v1";
pub const OPENLINEAGE_PRODUCER_URL: &str = "https://github.com/karst-data/karst";
pub const OPENLINEAGE_RUN_EVENT_SCHEMA_URL: &str =
    "https://openlineage.io/spec/2-0-2/OpenLineage.json#/$defs/RunEvent";
pub const OPENLINEAGE_SCHEMA_FACET_URL: &str =
    "https://openlineage.io/spec/facets/1-1-1/SchemaDatasetFacet.json#/$defs/SchemaDatasetFacet";
pub const OPENLINEAGE_DOC_FACET_URL: &str =
    "https://openlineage.io/spec/facets/1-0-1/DocumentationDatasetFacet.json#/$defs/DocumentationDatasetFacet";
pub const OPENLINEAGE_COL_LINEAGE_FACET_URL: &str =
    "https://openlineage.io/spec/facets/1-1-0/ColumnLineageDatasetFacet.json#/$defs/ColumnLineageDatasetFacet";

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct InferredJoinEdge {
    pub model: String,
    pub left_table: String,
    pub left_column: String,
    pub right_table: String,
    pub right_column: String,
    pub join_kind: String,
}

#[derive(Clone, Copy)]
struct JoinScope<'a> {
    model_fqn: &'a str,
    def_ml: Option<&'a str>,
    def_cat: Option<&'a str>,
    def_sch: Option<&'a str>,
}

/// Extract observed column-equality `JOIN` edges across all models in `project` / `lineage`.
#[must_use]
pub fn extract_inferred_joins(
    project: &LoadedProject,
    lineage: &ProjectLineage,
) -> Vec<InferredJoinEdge> {
    let mut edges = BTreeSet::new();
    let def_ml = project.config.default_metalake.as_deref();
    let def_cat = project.config.default_catalog.as_deref();
    let def_sch = project.config.default_schema.as_deref();

    for model in &project.models {
        let model_fqn = model.canonical_name.display_fqn();
        let query_opt = lineage
            .models
            .get(&model.canonical_name)
            .and_then(|l| l.expanded_query.as_ref())
            .or(model.def.query.as_ref());
        if let Some(q) = query_opt {
            let scope = JoinScope {
                model_fqn: &model_fqn,
                def_ml,
                def_cat,
                def_sch,
            };
            let mut cte_names = BTreeSet::new();
            collect_query_joins(q, scope, &mut cte_names, &mut edges);
        }
    }

    edges.into_iter().collect()
}

fn collect_query_joins(
    q: &Query,
    scope: JoinScope<'_>,
    outer_ctes: &mut BTreeSet<String>,
    edges: &mut BTreeSet<InferredJoinEdge>,
) {
    let mut scope_ctes = outer_ctes.clone();
    for cte in &q.with {
        collect_query_joins(&cte.query, scope, &mut scope_ctes, edges);
        scope_ctes.insert(cte.name.value.to_ascii_lowercase());
    }
    collect_set_expr_joins(&q.body, scope, &scope_ctes, edges);
}

fn collect_set_expr_joins(
    body: &SetExpr,
    scope: JoinScope<'_>,
    ctes: &BTreeSet<String>,
    edges: &mut BTreeSet<InferredJoinEdge>,
) {
    match body {
        SetExpr::Select(sel) => {
            collect_select_joins(sel, scope, ctes, edges);
        }
        SetExpr::SetOp { left, right, .. } => {
            collect_set_expr_joins(left, scope, ctes, edges);
            collect_set_expr_joins(right, scope, ctes, edges);
        }
        SetExpr::Values(_) => {}
    }
}

fn register_table_factor(
    tf: &TableFactor,
    scope: JoinScope<'_>,
    ctes: &BTreeSet<String>,
    alias_map: &mut BTreeMap<String, String>,
    edges: &mut BTreeSet<InferredJoinEdge>,
) -> Option<String> {
    match tf {
        TableFactor::Table { name, alias, .. } => {
            if name.parts.len() == 1 && ctes.contains(&name.parts[0].value.to_ascii_lowercase()) {
                return None;
            }
            let resolved =
                CanonicalTableRef::resolve(name, scope.def_ml, scope.def_cat, scope.def_sch)?;
            let fqn = resolved.display_fqn();
            alias_map.insert(resolved.table.to_ascii_lowercase(), fqn.clone());
            if let Some(al) = alias {
                alias_map.insert(al.value.to_ascii_lowercase(), fqn.clone());
            }
            Some(fqn)
        }
        TableFactor::Derived { subquery, .. } => {
            let mut inner_ctes = ctes.clone();
            collect_query_joins(subquery, scope, &mut inner_ctes, edges);
            None
        }
    }
}

fn collect_select_joins(
    sel: &Select,
    scope: JoinScope<'_>,
    ctes: &BTreeSet<String>,
    edges: &mut BTreeSet<InferredJoinEdge>,
) {
    for twj in &sel.from {
        collect_twj_joins(twj, scope, ctes, edges);
    }
}

fn collect_twj_joins(
    twj: &TableWithJoins,
    scope: JoinScope<'_>,
    ctes: &BTreeSet<String>,
    edges: &mut BTreeSet<InferredJoinEdge>,
) {
    let mut alias_map = BTreeMap::new();
    let base_fqn = register_table_factor(&twj.relation, scope, ctes, &mut alias_map, edges);

    for join in &twj.joins {
        let joined_fqn = register_table_factor(&join.relation, scope, ctes, &mut alias_map, edges);
        let jkind = join_kind_str(join.kind);
        match &join.constraint {
            Some(JoinConstraint::On(expr)) => {
                collect_eq_join_pairs(expr, scope.model_fqn, jkind, &alias_map, edges);
            }
            Some(JoinConstraint::Using(cols)) => {
                if let (Some(lhs), Some(rhs)) = (&base_fqn, &joined_fqn) {
                    if lhs != rhs {
                        for col in cols {
                            edges.insert(InferredJoinEdge {
                                model: scope.model_fqn.to_string(),
                                left_table: lhs.clone(),
                                left_column: col.value.to_ascii_lowercase(),
                                right_table: rhs.clone(),
                                right_column: col.value.to_ascii_lowercase(),
                                join_kind: jkind.to_string(),
                            });
                        }
                    }
                }
            }
            None => {}
        }
    }
}

fn collect_eq_join_pairs(
    expr: &Expr,
    model_fqn: &str,
    join_kind: &str,
    alias_map: &BTreeMap<String, String>,
    edges: &mut BTreeSet<InferredJoinEdge>,
) {
    if let Expr::BinaryOp { left, op, right } = expr {
        match op {
            BinaryOperator::And => {
                collect_eq_join_pairs(left, model_fqn, join_kind, alias_map, edges);
                collect_eq_join_pairs(right, model_fqn, join_kind, alias_map, edges);
            }
            BinaryOperator::Eq | BinaryOperator::NullSafeEq => {
                if let (Some((lt, lc)), Some((rt, rc))) = (
                    extract_qualified_col(left, alias_map),
                    extract_qualified_col(right, alias_map),
                ) {
                    if lt != rt {
                        edges.insert(InferredJoinEdge {
                            model: model_fqn.to_string(),
                            left_table: lt,
                            left_column: lc,
                            right_table: rt,
                            right_column: rc,
                            join_kind: join_kind.to_string(),
                        });
                    }
                }
            }
            _ => {}
        }
    }
}

fn extract_qualified_col(
    expr: &Expr,
    alias_map: &BTreeMap<String, String>,
) -> Option<(String, String)> {
    match expr {
        Expr::CompoundIdent(parts) if parts.len() >= 2 => {
            let col = parts.last()?.value.to_ascii_lowercase();
            let qual = parts[parts.len() - 2].value.to_ascii_lowercase();
            let tbl = alias_map.get(&qual)?.clone();
            Some((tbl, col))
        }
        Expr::Cast { expr: inner, .. } => extract_qualified_col(inner, alias_map),
        _ => None,
    }
}

const fn join_kind_str(k: JoinKind) -> &'static str {
    match k {
        JoinKind::Inner => "inner",
        JoinKind::Left => "left",
        JoinKind::Right => "right",
        JoinKind::Full => "full",
        JoinKind::Cross => "cross",
        JoinKind::LeftSemi => "left_semi",
        JoinKind::LeftAnti => "left_anti",
        JoinKind::RightSemi => "right_semi",
        JoinKind::RightAnti => "right_anti",
        JoinKind::AsofInner => "asof_inner",
        JoinKind::AsofLeft => "asof_left",
    }
}

const fn storage_kind_str(s: StorageKind) -> &'static str {
    match s {
        StorageKind::Iceberg => "iceberg",
        StorageKind::DorisInternal => "doris_internal",
        StorageKind::Hive => "hive",
        StorageKind::Paimon => "paimon",
        StorageKind::Jdbc => "jdbc",
    }
}

const fn model_kind_str(k: &ModelKind) -> &'static str {
    match k {
        ModelKind::View => "view",
        ModelKind::MaterializedView { .. } => "mtmv",
        ModelKind::Full => "full",
        ModelKind::IncrementalByTimeRange { .. } => "incremental_by_time_range",
        ModelKind::IncrementalByUniqueKey { .. } => "incremental_by_unique_key",
        ModelKind::ScdType2 { .. } => "scd_type_2",
        ModelKind::Seed => "seed",
        ModelKind::External => "external",
    }
}

/// Build the unified `karst.dev/catalog-graph/v1` JSON document combining source catalog tables,
/// derived models, column metadata/tags/enums, column lineage hops, declared semantic relations,
/// and SQL-inferred join edges.
#[must_use]
pub fn build_catalog_graph(project: &LoadedProject, lineage: &ProjectLineage) -> JsonValue {
    let mut tables_arr = Vec::new();
    let mut declared_rels: Vec<(String, SemanticRelation)> = Vec::new();

    for (tref, tmeta) in &project.catalog.tables {
        let fqn = tref.display_fqn();
        for r in tmeta.relations() {
            declared_rels.push((fqn.clone(), r));
        }
        tables_arr.push(source_table_to_json(tmeta));
    }

    let mut models_sorted: Vec<_> = project.models.iter().collect();
    models_sorted.sort_by(|a, b| {
        a.canonical_name
            .display_fqn()
            .cmp(&b.canonical_name.display_fqn())
    });

    let mut models_arr = Vec::new();
    for m in models_sorted {
        let fqn = m.canonical_name.display_fqn();
        let lin = lineage.models.get(&m.canonical_name);
        let mut m_map = BTreeMap::new();
        m_map.insert("fqn".to_string(), JsonValue::String(fqn.clone()));
        m_map.insert(
            "name".to_string(),
            JsonValue::String(m.canonical_name.table.clone()),
        );
        m_map.insert(
            "kind".to_string(),
            JsonValue::String(model_kind_str(&m.def.header.kind).to_string()),
        );

        if let Some(l) = lin {
            if let Some(owner) = &l.owner {
                m_map.insert("owner".to_string(), JsonValue::String(owner.clone()));
            }
            if let Some(desc) = &l.description {
                m_map.insert("description".to_string(), JsonValue::String(desc.clone()));
            }
            if let Some(dom) = &l.domain {
                m_map.insert("domain".to_string(), JsonValue::String(dom.clone()));
            }
            if !l.tags.is_empty() {
                m_map.insert(
                    "tags".to_string(),
                    JsonValue::Array(l.tags.iter().cloned().map(JsonValue::String).collect()),
                );
            }
            if !l.relations.is_empty() {
                for r in &l.relations {
                    declared_rels.push((fqn.clone(), r.clone()));
                }
                m_map.insert(
                    "relationships".to_string(),
                    JsonValue::Array(l.relations.iter().map(semantic_relation_to_json).collect()),
                );
            }

            let cols: Vec<JsonValue> = l
                .columns
                .iter()
                .map(|c| {
                    let mut cm = BTreeMap::new();
                    cm.insert("name".to_string(), JsonValue::String(c.name.clone()));
                    cm.insert(
                        "type".to_string(),
                        c.data_type
                            .as_ref()
                            .map_or(JsonValue::Null, |d| JsonValue::String(d.display_sql())),
                    );
                    cm.insert("nullable".to_string(), JsonValue::Bool(c.nullable));
                    if let Some(comm) = l.column_comments.get(&c.name) {
                        cm.insert("comment".to_string(), JsonValue::String(comm.clone()));
                    }
                    if let Some(ctags) = l.column_tags.get(&c.name) {
                        if !ctags.is_empty() {
                            cm.insert(
                                "tags".to_string(),
                                JsonValue::Array(
                                    ctags.iter().cloned().map(JsonValue::String).collect(),
                                ),
                            );
                        }
                    }
                    if let Some(cenums) = l.column_enums.get(&c.name) {
                        if !cenums.is_empty() {
                            cm.insert(
                                "enum_values".to_string(),
                                JsonValue::Array(
                                    cenums.iter().cloned().map(JsonValue::String).collect(),
                                ),
                            );
                        }
                    }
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
                    if !origins.is_empty() {
                        cm.insert(
                            "origins".to_string(),
                            JsonValue::Array(origins.iter().map(column_origin_to_json).collect()),
                        );
                    }
                    JsonValue::Object(cm)
                })
                .collect();
            m_map.insert("columns".to_string(), JsonValue::Array(cols));
        } else {
            m_map.insert("columns".to_string(), JsonValue::Array(Vec::new()));
        }

        models_arr.push(JsonValue::Object(m_map));
    }

    declared_rels.sort();
    declared_rels.dedup();
    let declared_json: Vec<JsonValue> = declared_rels
        .iter()
        .map(|(src, rel)| {
            let mut m = BTreeMap::new();
            m.insert("source_table".to_string(), JsonValue::String(src.clone()));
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
        })
        .collect();

    let inferred = extract_inferred_joins(project, lineage);
    let inferred_json: Vec<JsonValue> = inferred
        .iter()
        .map(|e| {
            let mut m = BTreeMap::new();
            m.insert("model".to_string(), JsonValue::String(e.model.clone()));
            m.insert(
                "left_table".to_string(),
                JsonValue::String(e.left_table.clone()),
            );
            m.insert(
                "left_column".to_string(),
                JsonValue::String(e.left_column.clone()),
            );
            m.insert(
                "right_table".to_string(),
                JsonValue::String(e.right_table.clone()),
            );
            m.insert(
                "right_column".to_string(),
                JsonValue::String(e.right_column.clone()),
            );
            m.insert(
                "join_kind".to_string(),
                JsonValue::String(e.join_kind.clone()),
            );
            JsonValue::Object(m)
        })
        .collect();

    let mut root = BTreeMap::new();
    root.insert(
        "api_version".to_string(),
        JsonValue::String(CATALOG_GRAPH_API_VERSION_V1.to_string()),
    );
    root.insert("tables".to_string(), JsonValue::Array(tables_arr));
    root.insert("models".to_string(), JsonValue::Array(models_arr));
    root.insert(
        "declared_relations".to_string(),
        JsonValue::Array(declared_json),
    );
    root.insert(
        "inferred_joins".to_string(),
        JsonValue::Array(inferred_json),
    );
    JsonValue::Object(root)
}

fn source_table_to_json(tmeta: &TableMeta) -> JsonValue {
    let mut m = BTreeMap::new();
    m.insert(
        "fqn".to_string(),
        JsonValue::String(tmeta.table.display_fqn()),
    );
    m.insert(
        "name".to_string(),
        JsonValue::String(tmeta.table.table.clone()),
    );
    m.insert(
        "storage".to_string(),
        JsonValue::String(storage_kind_str(tmeta.storage).to_string()),
    );
    if let Some(comm) = tmeta.comment() {
        m.insert("comment".to_string(), JsonValue::String(comm.to_string()));
    }
    if let Some(dom) = tmeta.domain() {
        m.insert("domain".to_string(), JsonValue::String(dom.to_string()));
    }
    if !tmeta.tags.is_empty() {
        m.insert(
            "tags".to_string(),
            JsonValue::Array(tmeta.tags.iter().cloned().map(JsonValue::String).collect()),
        );
    }
    if !tmeta.partition_keys.is_empty() {
        m.insert(
            "partition_keys".to_string(),
            JsonValue::Array(
                tmeta
                    .partition_keys
                    .iter()
                    .cloned()
                    .map(JsonValue::String)
                    .collect(),
            ),
        );
    }
    let rels = tmeta.relations();
    if !rels.is_empty() {
        m.insert(
            "relationships".to_string(),
            JsonValue::Array(rels.iter().map(semantic_relation_to_json).collect()),
        );
    }
    let cols: Vec<JsonValue> = tmeta
        .columns
        .iter()
        .map(|c| {
            let mut cm = BTreeMap::new();
            cm.insert("name".to_string(), JsonValue::String(c.name.clone()));
            cm.insert(
                "type".to_string(),
                JsonValue::String(c.data_type.display_sql()),
            );
            cm.insert("nullable".to_string(), JsonValue::Bool(c.nullable));
            if let Some(comm) = &c.comment {
                cm.insert("comment".to_string(), JsonValue::String(comm.clone()));
            }
            let ctags = tmeta.column_tags(&c.name);
            if !ctags.is_empty() {
                cm.insert(
                    "tags".to_string(),
                    JsonValue::Array(ctags.into_iter().map(JsonValue::String).collect()),
                );
            }
            let cenums = tmeta.column_enum_values(&c.name);
            if !cenums.is_empty() {
                cm.insert(
                    "enum_values".to_string(),
                    JsonValue::Array(cenums.into_iter().map(JsonValue::String).collect()),
                );
            }
            JsonValue::Object(cm)
        })
        .collect();
    m.insert("columns".to_string(), JsonValue::Array(cols));
    JsonValue::Object(m)
}

const fn openlineage_transform_pair(t: TransformKind) -> (&'static str, &'static str) {
    match t {
        TransformKind::Direct => ("DIRECT", "IDENTITY"),
        TransformKind::Expression | TransformKind::Literal => ("DIRECT", "TRANSFORMATION"),
        TransformKind::Aggregate => ("INDIRECT", "AGGREGATION"),
        TransformKind::Window => ("INDIRECT", "WINDOW"),
    }
}

/// Export standard OpenLineage v2 `RunEvent` records carrying `schema`, `documentation`,
/// and `columnLineage` (`ColumnLineageDatasetFacet`) for every model in `project`.
#[must_use]
pub fn export_openlineage_json(
    project: &LoadedProject,
    lineage: &ProjectLineage,
    namespace: &str,
) -> JsonValue {
    let ns = if namespace.trim().is_empty() {
        "karst"
    } else {
        namespace.trim()
    };

    let mut models_sorted: Vec<_> = project.models.iter().collect();
    models_sorted.sort_by(|a, b| {
        a.canonical_name
            .display_fqn()
            .cmp(&b.canonical_name.display_fqn())
    });

    let mut events = Vec::with_capacity(models_sorted.len());

    for m in models_sorted {
        let model_fqn = m.canonical_name.display_fqn();
        let lin = lineage.models.get(&m.canonical_name);

        let mut input_tables = BTreeSet::new();
        let mut schema_fields = Vec::new();
        let mut col_lineage_fields = BTreeMap::new();

        if let Some(l) = lin {
            for col in &l.columns {
                let mut sf = BTreeMap::new();
                sf.insert("name".to_string(), JsonValue::String(col.name.clone()));
                sf.insert(
                    "type".to_string(),
                    JsonValue::String(
                        col.data_type
                            .as_ref()
                            .map_or_else(|| "UNKNOWN".to_string(), |d| d.display_sql()),
                    ),
                );
                if let Some(comm) = l.column_comments.get(&col.name) {
                    sf.insert("description".to_string(), JsonValue::String(comm.clone()));
                }
                schema_fields.push(JsonValue::Object(sf));

                if !col.origins.is_empty() {
                    let (ol_type, ol_subtype) = openlineage_transform_pair(col.transform);
                    let mut input_fields = Vec::new();
                    let mut seen_origins = BTreeSet::new();
                    for o in &col.origins {
                        let up_fqn = o.table.display_fqn();
                        input_tables.insert(up_fqn.clone());
                        if !seen_origins.insert((up_fqn.clone(), o.column.clone())) {
                            continue;
                        }
                        let mut tr = BTreeMap::new();
                        tr.insert("type".to_string(), JsonValue::String(ol_type.to_string()));
                        tr.insert(
                            "subtype".to_string(),
                            JsonValue::String(ol_subtype.to_string()),
                        );
                        let mut inf = BTreeMap::new();
                        inf.insert("namespace".to_string(), JsonValue::String(ns.to_string()));
                        inf.insert("name".to_string(), JsonValue::String(up_fqn));
                        inf.insert("field".to_string(), JsonValue::String(o.column.clone()));
                        inf.insert(
                            "transformations".to_string(),
                            JsonValue::Array(vec![JsonValue::Object(tr)]),
                        );
                        input_fields.push(JsonValue::Object(inf));
                    }
                    let mut field_entry = BTreeMap::new();
                    field_entry.insert("inputFields".to_string(), JsonValue::Array(input_fields));
                    col_lineage_fields.insert(col.name.clone(), JsonValue::Object(field_entry));
                }
            }
        }

        let inputs_json: Vec<JsonValue> = input_tables
            .into_iter()
            .map(|in_name| {
                let mut d = BTreeMap::new();
                d.insert("namespace".to_string(), JsonValue::String(ns.to_string()));
                d.insert("name".to_string(), JsonValue::String(in_name));
                JsonValue::Object(d)
            })
            .collect();

        let mut facets = BTreeMap::new();

        let mut schema_facet = BTreeMap::new();
        schema_facet.insert(
            "_producer".to_string(),
            JsonValue::String(OPENLINEAGE_PRODUCER_URL.to_string()),
        );
        schema_facet.insert(
            "_schemaURL".to_string(),
            JsonValue::String(OPENLINEAGE_SCHEMA_FACET_URL.to_string()),
        );
        schema_facet.insert("fields".to_string(), JsonValue::Array(schema_fields));
        facets.insert("schema".to_string(), JsonValue::Object(schema_facet));

        if let Some(desc) = lin.and_then(|l| l.description.as_ref()) {
            let mut doc_facet = BTreeMap::new();
            doc_facet.insert(
                "_producer".to_string(),
                JsonValue::String(OPENLINEAGE_PRODUCER_URL.to_string()),
            );
            doc_facet.insert(
                "_schemaURL".to_string(),
                JsonValue::String(OPENLINEAGE_DOC_FACET_URL.to_string()),
            );
            doc_facet.insert("description".to_string(), JsonValue::String(desc.clone()));
            facets.insert("documentation".to_string(), JsonValue::Object(doc_facet));
        }

        if !col_lineage_fields.is_empty() {
            let mut cl_facet = BTreeMap::new();
            cl_facet.insert(
                "_producer".to_string(),
                JsonValue::String(OPENLINEAGE_PRODUCER_URL.to_string()),
            );
            cl_facet.insert(
                "_schemaURL".to_string(),
                JsonValue::String(OPENLINEAGE_COL_LINEAGE_FACET_URL.to_string()),
            );
            cl_facet.insert("fields".to_string(), JsonValue::Object(col_lineage_fields));
            facets.insert("columnLineage".to_string(), JsonValue::Object(cl_facet));
        }

        let mut out_ds = BTreeMap::new();
        out_ds.insert("namespace".to_string(), JsonValue::String(ns.to_string()));
        out_ds.insert("name".to_string(), JsonValue::String(model_fqn.clone()));
        out_ds.insert("facets".to_string(), JsonValue::Object(facets));

        let mut job = BTreeMap::new();
        job.insert("namespace".to_string(), JsonValue::String(ns.to_string()));
        job.insert("name".to_string(), JsonValue::String(model_fqn));

        let mut ev = BTreeMap::new();
        ev.insert(
            "eventType".to_string(),
            JsonValue::String("COMPLETE".to_string()),
        );
        ev.insert(
            "producer".to_string(),
            JsonValue::String(OPENLINEAGE_PRODUCER_URL.to_string()),
        );
        ev.insert(
            "schemaURL".to_string(),
            JsonValue::String(OPENLINEAGE_RUN_EVENT_SCHEMA_URL.to_string()),
        );
        ev.insert("job".to_string(), JsonValue::Object(job));
        ev.insert("inputs".to_string(), JsonValue::Array(inputs_json));
        ev.insert(
            "outputs".to_string(),
            JsonValue::Array(vec![JsonValue::Object(out_ds)]),
        );
        events.push(JsonValue::Object(ev));
    }

    JsonValue::Array(events)
}
