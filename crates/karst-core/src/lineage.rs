//! Project-wide schema propagation, column-level lineage tracing, and output type checks.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use karst_semantics::{
    bind_query, parse_data_type, validate_type_for_storage, BindContext, BoundColumn,
    CanonicalTableRef, CatalogProvider, ColumnMeta, DataType, InMemoryCatalog, StorageKind,
    StorageTarget, TableMeta, TransformKind,
};
use karst_syntax::ast::{ModelKind, Query, StorageSpec};

use crate::dag::ProjectDag;
use crate::loader::LoadedProject;
use crate::seed::{parse_csv_seed, resolve_seed_path};

#[derive(Debug, Clone)]
pub struct ModelLineage {
    pub model: CanonicalTableRef,
    pub columns: Vec<BoundColumn>,
    pub expanded_query: Option<Query>,
    pub warnings: Vec<String>,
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
                        comment: None,
                        field_id: None,
                    })
                })
                .collect();

            if !meta_cols.is_empty() {
                catalog.insert(TableMeta {
                    table: name.clone(),
                    storage,
                    columns: meta_cols,
                    partition_keys: Vec::new(),
                    properties: BTreeMap::new(),
                    tags: BTreeSet::new(),
                    upstream_version: None,
                });
            }
        }

        models.insert(
            name.clone(),
            ModelLineage {
                model: name.clone(),
                columns,
                expanded_query,
                warnings,
            },
        );
    }

    ProjectLineage { models, catalog }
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
