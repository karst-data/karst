//! Project-wide schema propagation, column-level lineage tracing, and output type checks.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use karst_semantics::{
    bind_query, parse_data_type, validate_type_for_storage, BindContext, BoundColumn,
    CanonicalTableRef, CatalogProvider, ColumnMeta, DataType, InMemoryCatalog, SemanticRelation,
    StorageKind, StorageTarget, TableMeta, TransformKind,
};
use karst_syntax::ast::{ModelKind, Query, StorageSpec};

use crate::bundle::{extract_model_annotations, ModelCatalogAnnotations};
use crate::dag::ProjectDag;
use crate::loader::LoadedProject;
use crate::seed::{parse_csv_seed, resolve_seed_path};

#[derive(Debug, Clone)]
pub struct ModelLineage {
    pub model: CanonicalTableRef,
    pub columns: Vec<BoundColumn>,
    pub expanded_query: Option<Query>,
    pub warnings: Vec<String>,
    pub description: Option<String>,
    pub domain: Option<String>,
    pub owner: Option<String>,
    pub tags: BTreeSet<String>,
    pub relations: Vec<SemanticRelation>,
    pub column_comments: BTreeMap<String, String>,
    pub column_tags: BTreeMap<String, BTreeSet<String>>,
    pub column_enums: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineageHop {
    pub from_table: CanonicalTableRef,
    pub from_column: String,
    pub to_table: CanonicalTableRef,
    pub to_column: String,
    pub transform: TransformKind,
    pub data_type: Option<DataType>,
}

#[derive(Debug, Clone)]
pub struct ProjectLineage {
    pub models: BTreeMap<CanonicalTableRef, ModelLineage>,
    pub catalog: InMemoryCatalog,
}

/// Bind every model in topological order, expanding `SELECT *` and propagating
/// inferred schemas into `InMemoryCatalog` for downstream models.
#[must_use]
pub fn build_project_lineage(
    project: &LoadedProject,
    dag: &ProjectDag,
    expanded_queries: &BTreeMap<CanonicalTableRef, Query>,
) -> ProjectLineage {
    let mut catalog = InMemoryCatalog::new(project.catalog.clone());
    let mut models = BTreeMap::new();
    let model_by_name: BTreeMap<&CanonicalTableRef, _> = project
        .models
        .iter()
        .map(|m| (&m.canonical_name, m))
        .collect();

    let bind_ctx = BindContext {
        default_metalake: project.config.default_metalake.clone(),
        default_catalog: project.config.default_catalog.clone(),
        default_schema: project.config.default_schema.clone(),
    };

    for name in &dag.topo_order {
        let model = model_by_name[name];
        let query_to_bind = expanded_queries.get(name).or(model.def.query.as_ref());

        let (columns, expanded_query, warnings) = match query_to_bind {
            Some(q) => {
                let bound = bind_query(q, &catalog, &bind_ctx);
                (bound.columns, Some(bound.expanded_query), bound.warnings)
            }
            None if matches!(model.def.header.kind, ModelKind::Seed) => {
                let seed_cols = resolve_seed_path(&project.root, model)
                    .and_then(|p| parse_csv_seed(&p).ok())
                    .map(|seed| {
                        seed.columns
                            .into_iter()
                            .map(|c| BoundColumn {
                                name: c.name,
                                data_type: c.data_type.as_deref().and_then(parse_data_type),
                                nullable: c.nullable,
                                origins: Vec::new(),
                                transform: TransformKind::Direct,
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                (seed_cols, None, Vec::new())
            }
            None => (Vec::new(), None, Vec::new()),
        };

        let ann = extract_model_annotations(model);
        let mut resolved_col_comments: BTreeMap<String, String> = BTreeMap::new();
        let mut resolved_col_tags: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut resolved_col_enums: BTreeMap<String, Vec<String>> = BTreeMap::new();
        let mut resolved_relations: Vec<SemanticRelation> = ann.relations.clone();

        for col in &columns {
            let (comm, ctags, cenums, inh_rel) = resolve_bound_column_metadata(col, &ann, &catalog);
            if let Some(c) = comm {
                resolved_col_comments.insert(col.name.clone(), c);
            }
            if !ctags.is_empty() {
                resolved_col_tags.insert(col.name.clone(), ctags);
            }
            if !cenums.is_empty() {
                resolved_col_enums.insert(col.name.clone(), cenums);
            }
            if let Some(rel) = inh_rel {
                if !resolved_relations
                    .iter()
                    .any(|r| r.column.eq_ignore_ascii_case(&col.name))
                {
                    resolved_relations.push(rel);
                }
            }
        }

        if !columns.is_empty() {
            let storage = match &model.def.header.storage {
                Some(StorageSpec::Iceberg(_)) => StorageKind::Iceberg,
                _ => StorageKind::DorisInternal,
            };
            let meta_cols: Vec<ColumnMeta> = columns
                .iter()
                .filter_map(|c| {
                    c.data_type.as_ref().map(|dt| ColumnMeta {
                        name: c.name.clone(),
                        data_type: dt.clone(),
                        nullable: c.nullable,
                        comment: resolved_col_comments.get(&c.name).cloned(),
                        field_id: None,
                    })
                })
                .collect();

            if !meta_cols.is_empty() {
                let mut tmeta = TableMeta {
                    table: name.clone(),
                    storage,
                    columns: meta_cols,
                    partition_keys: Vec::new(),
                    properties: BTreeMap::new(),
                    tags: ann.tags.clone(),
                    upstream_version: None,
                };
                if let Some(desc) = &ann.description {
                    tmeta.set_comment(desc.clone());
                }
                if let Some(dom) = &ann.domain {
                    tmeta.set_domain(dom.clone());
                }
                if !resolved_relations.is_empty() {
                    tmeta.set_relations(&resolved_relations);
                }
                for (col_name, ctags) in &resolved_col_tags {
                    tmeta.set_column_tags(col_name, ctags);
                }
                for (col_name, cenums) in &resolved_col_enums {
                    tmeta.set_column_enum_values(col_name, cenums);
                }
                catalog.insert(tmeta);
            }
        }

        models.insert(
            name.clone(),
            ModelLineage {
                model: name.clone(),
                columns,
                expanded_query,
                warnings,
                description: ann.description,
                domain: ann.domain,
                owner: ann.owner,
                tags: ann.tags,
                relations: resolved_relations,
                column_comments: resolved_col_comments,
                column_tags: resolved_col_tags,
                column_enums: resolved_col_enums,
            },
        );
    }

    ProjectLineage { models, catalog }
}

fn is_sensitivity_taint_tag(tag: &str) -> bool {
    matches!(
        tag,
        "classification:phi" | "classification:part2" | "classification:pii"
    )
}

#[allow(clippy::type_complexity)]
fn resolve_bound_column_metadata(
    col: &BoundColumn,
    ann: &ModelCatalogAnnotations,
    catalog: &InMemoryCatalog,
) -> (
    Option<String>,
    BTreeSet<String>,
    Vec<String>,
    Option<SemanticRelation>,
) {
    let col_lc = col.name.to_ascii_lowercase();
    let mut comment = ann.col_comments.get(&col_lc).cloned();
    let mut tags = ann.col_tags.get(&col_lc).cloned().unwrap_or_default();
    let mut enums = Vec::new();
    let mut inherited_rel = None;

    if col.transform == TransformKind::Direct && col.origins.len() == 1 {
        let origin = &col.origins[0];
        if let Some(up_tbl) = catalog.get_table(&origin.table) {
            if comment.is_none() {
                comment = up_tbl.column_comment(&origin.column).map(str::to_string);
            }
            tags.extend(up_tbl.column_tags(&origin.column));
            enums = up_tbl.column_enum_values(&origin.column);
            if let Some(mut up_rel) = up_tbl.column_semantic_ref(&origin.column) {
                up_rel.column = col.name.clone();
                inherited_rel = Some(up_rel);
            }
        }
    } else if matches!(
        col.transform,
        TransformKind::Direct | TransformKind::Expression | TransformKind::Window
    ) && !col.origins.is_empty()
    {
        // Multi-origin Direct/Computed (e.g. COALESCE(a, b) or scalar functions):
        // 1. Propagate sensitivity taint tags (PHI, Part-2, PII) from ANY upstream input.
        // 2. Propagate `rls:*` tags and `SemanticRelation` when ALL resolved origins agree.
        let mut common_rls: Option<BTreeSet<String>> = None;
        let mut common_rel_target: Option<(String, String, String, Option<String>)> = None;
        let mut resolved_origin_count = 0usize;

        for origin in &col.origins {
            let Some(up_tbl) = catalog.get_table(&origin.table) else {
                continue;
            };
            resolved_origin_count += 1;
            let up_tags = up_tbl.column_tags(&origin.column);
            for t in &up_tags {
                if is_sensitivity_taint_tag(t) {
                    tags.insert(t.clone());
                }
            }
            let up_rls: BTreeSet<String> = up_tags
                .into_iter()
                .filter(|t| t.starts_with("rls:"))
                .collect();
            common_rls = Some(match common_rls {
                None => up_rls,
                Some(prev) => prev.intersection(&up_rls).cloned().collect(),
            });

            if let Some(r) = up_tbl.column_semantic_ref(&origin.column) {
                let sig = (r.target_table, r.target_column, r.cardinality, r.entity);
                if resolved_origin_count == 1 {
                    common_rel_target = Some(sig);
                } else if common_rel_target.as_ref() != Some(&sig) {
                    common_rel_target = None;
                }
            } else {
                common_rel_target = None;
            }
        }

        if resolved_origin_count == col.origins.len() {
            if let Some(rls_tags) = common_rls {
                tags.extend(rls_tags);
            }
            if let Some((target_table, target_column, cardinality, entity)) = common_rel_target {
                inherited_rel = Some(SemanticRelation {
                    column: col.name.clone(),
                    target_table,
                    target_column,
                    cardinality,
                    entity,
                });
            }
        }
    }

    (comment, tags, enums, inherited_rel)
}

/// Trace column-level lineage backward from `(model, column)` through all upstream
/// in-project models to external catalog sources.
#[must_use]
pub fn trace_column_lineage(
    lineage: &ProjectLineage,
    model: &CanonicalTableRef,
    column: &str,
) -> Vec<LineageHop> {
    let mut hops = Vec::new();
    let mut visited: BTreeSet<(CanonicalTableRef, String)> = BTreeSet::new();
    let mut queue: VecDeque<(CanonicalTableRef, String)> = VecDeque::new();
    queue.push_back((model.clone(), column.to_ascii_lowercase()));

    while let Some((cur_table, cur_col)) = queue.pop_front() {
        if !visited.insert((cur_table.clone(), cur_col.clone())) {
            continue;
        }
        let Some(model_lin) = lineage.models.get(&cur_table) else {
            continue;
        };
        let Some(col_info) = model_lin
            .columns
            .iter()
            .find(|c| c.name.to_ascii_lowercase() == cur_col)
        else {
            continue;
        };

        for origin in &col_info.origins {
            let hop = LineageHop {
                from_table: origin.table.clone(),
                from_column: origin.column.clone(),
                to_table: cur_table.clone(),
                to_column: col_info.name.clone(),
                transform: col_info.transform,
                data_type: col_info.data_type.clone(),
            };
            hops.push(hop);
            if lineage.models.contains_key(&origin.table) {
                queue.push_back((origin.table.clone(), origin.column.to_ascii_lowercase()));
            }
        }
    }

    hops
}

/// Trace column-level impact forward from `(table, column)` through all downstream models.
#[must_use]
pub fn trace_downstream_column_lineage(
    lineage: &ProjectLineage,
    table: &CanonicalTableRef,
    column: &str,
) -> Vec<LineageHop> {
    let mut hops = Vec::new();
    let mut visited: BTreeSet<(CanonicalTableRef, String)> = BTreeSet::new();
    let mut queue: VecDeque<(CanonicalTableRef, String)> = VecDeque::new();
    queue.push_back((table.clone(), column.to_ascii_lowercase()));

    while let Some((cur_table, cur_col)) = queue.pop_front() {
        if !visited.insert((cur_table.clone(), cur_col.clone())) {
            continue;
        }
        for (target_table, model_lin) in &lineage.models {
            for col_info in &model_lin.columns {
                for origin in &col_info.origins {
                    if origin.table == cur_table && origin.column.eq_ignore_ascii_case(&cur_col) {
                        hops.push(LineageHop {
                            from_table: cur_table.clone(),
                            from_column: origin.column.clone(),
                            to_table: target_table.clone(),
                            to_column: col_info.name.clone(),
                            transform: col_info.transform,
                            data_type: col_info.data_type.clone(),
                        });
                        queue.push_back((target_table.clone(), col_info.name.to_ascii_lowercase()));
                    }
                }
            }
        }
    }

    hops
}

/// Validate every bound output column's inferred `DataType` against its target `StorageTarget`.
#[must_use]
pub fn validate_bound_output_types(
    project: &LoadedProject,
    lineage: &ProjectLineage,
) -> Vec<String> {
    let mut errors = Vec::new();
    for model in &project.models {
        let Some(storage) = &model.def.header.storage else {
            continue;
        };
        let target = storage_target_for_spec(storage);
        let Some(lin) = lineage.models.get(&model.canonical_name) else {
            continue;
        };
        for col in &lin.columns {
            if let Some(dt) = &col.data_type {
                for msg in validate_type_for_storage(dt, target) {
                    errors.push(format!(
                        "model `{}` column `{}` ({}): {msg}",
                        model.canonical_name.display_fqn(),
                        col.name,
                        dt.display_sql()
                    ));
                }
            }
        }
    }
    errors
}

fn storage_target_for_spec(spec: &StorageSpec) -> StorageTarget {
    let format_version = |props: &[(String, String)]| -> u8 {
        props
            .iter()
            .find(|(k, _)| k == "format-version")
            .and_then(|(_, v)| v.parse::<u8>().ok())
            .unwrap_or(2)
    };
    match spec {
        StorageSpec::Doris(_) => StorageTarget::DorisInternal,
        StorageSpec::Iceberg(ice) => StorageTarget::Iceberg {
            format_version: format_version(&ice.properties),
        },
        StorageSpec::HybridTiered(hyb) => StorageTarget::HybridTiered {
            iceberg_format_version: format_version(&hyb.cold.properties),
        },
    }
}

/// Convenience helper returning `CatalogProvider` view for tests/callers.
#[must_use]
pub fn lookup_bound_table<'a>(
    lineage: &'a ProjectLineage,
    table: &CanonicalTableRef,
) -> Option<&'a karst_semantics::TableMeta> {
    lineage.catalog.get_table(table)
}
