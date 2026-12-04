//! Topological DAG builder and compile-time safety guards.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use karst_semantics::{extract_query_dependencies, CanonicalTableRef};
use karst_syntax::ast::{
    DorisBuckets, DorisDistribution, DorisStorageSpec, Expr, HotTierSpec, HybridWriteMode,
    ModelKind, StorageSpec,
};

use crate::loader::{LoadedModel, LoadedProject};

#[derive(Debug, Clone)]
pub struct ModelNode {
    pub name: CanonicalTableRef,
    pub upstream_models: Vec<CanonicalTableRef>,
    pub external_sources: Vec<CanonicalTableRef>,
}

#[derive(Debug, Clone)]
pub struct ProjectDag {
    pub topo_order: Vec<CanonicalTableRef>,
    pub nodes: BTreeMap<CanonicalTableRef, ModelNode>,
}

impl ProjectDag {
    /// Export the DAG in Graphviz DOT format (`digraph karst_dag`).
    #[must_use]
    pub fn to_dot(&self, project: &LoadedProject) -> String {
        use std::fmt::Write as _;

        let mut model_info: BTreeMap<String, (&str, &str)> = BTreeMap::new();
        for m in &project.models {
            let kind = match &m.def.header.kind {
                ModelKind::View => "VIEW",
                ModelKind::Full => "FULL",
                ModelKind::IncrementalByTimeRange { .. } => "INCREMENTAL_BY_TIME_RANGE",
                ModelKind::IncrementalByUniqueKey { .. } => "INCREMENTAL_BY_UNIQUE_KEY",
                ModelKind::MaterializedView { .. } => "MATERIALIZED_VIEW",
                ModelKind::ScdType2 { .. } => "SCD_TYPE_2",
                ModelKind::Seed => "SEED",
                ModelKind::External => "EXTERNAL",
            };
            let storage = match &m.def.header.storage {
                Some(StorageSpec::Doris(_)) => "DORIS",
                Some(StorageSpec::Iceberg(_)) => "ICEBERG",
                Some(StorageSpec::HybridTiered(_)) => "HYBRID_TIERED",
                None => "VIRTUAL",
            };
            model_info.insert(m.canonical_name.display_fqn(), (kind, storage));
        }

        let mut out = String::new();
        out.push_str("digraph karst_dag {\n");
        out.push_str("  rankdir=LR;\n");
        out.push_str("  node [fontname=\"Helvetica\", fontsize=11];\n");

        let mut ext_sources = BTreeSet::new();
        for node in self.nodes.values() {
            for ext in &node.external_sources {
                ext_sources.insert(ext.display_fqn());
            }
        }
        for ext in &ext_sources {
            let _ = writeln!(
                out,
                "  \"{ext}\" [label=\"{ext}\\n[EXTERNAL]\", shape=cylinder, style=filled, fillcolor=\"#f4f1ea\"];"
            );
        }

        for name in &self.topo_order {
            let fqn = name.display_fqn();
            let (kind, storage) = model_info
                .get(&fqn)
                .copied()
                .unwrap_or(("MODEL", "VIRTUAL"));
            let shape = match kind {
                "VIEW" | "MATERIALIZED_VIEW" => "note",
                _ => "box",
            };
            let _ = writeln!(
                out,
                "  \"{fqn}\" [label=\"{fqn}\\n[{kind} / {storage}]\", shape={shape}];"
            );
        }

        for name in &self.topo_order {
            let fqn = name.display_fqn();
            let node = &self.nodes[name];
            for ext in &node.external_sources {
                let _ = writeln!(out, "  \"{}\" -> \"{fqn}\";", ext.display_fqn());
            }
            for up in &node.upstream_models {
                let _ = writeln!(out, "  \"{}\" -> \"{fqn}\";", up.display_fqn());
            }
        }

        out.push_str("}\n");
        out
    }

    /// Export the DAG and topological order as JSON.
    #[must_use]
    pub fn to_json(&self) -> String {
        use std::fmt::Write as _;

        let mut out = String::new();
        out.push_str("{\n  \"topo_order\": [");
        for (i, n) in self.topo_order.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            let _ = write!(out, "\"{}\"", crate::plan::json_escape(&n.display_fqn()));
        }
        out.push_str("],\n  \"nodes\": [\n");
        for (i, name) in self.topo_order.iter().enumerate() {
            if i > 0 {
                out.push_str(",\n");
            }
            let node = &self.nodes[name];
            let ups: Vec<String> = node
                .upstream_models
                .iter()
                .map(|u| format!("\"{}\"", crate::plan::json_escape(&u.display_fqn())))
                .collect();
            let exts: Vec<String> = node
                .external_sources
                .iter()
                .map(|e| format!("\"{}\"", crate::plan::json_escape(&e.display_fqn())))
                .collect();
            let _ = write!(
                out,
                "    {{\"name\": \"{}\", \"upstream_models\": [{}], \"external_sources\": [{}]}}",
                crate::plan::json_escape(&name.display_fqn()),
                ups.join(", "),
                exts.join(", ")
            );
        }
        out.push_str("\n  ]\n}");
        out
    }

    /// Resolve dbt/SQLMesh-style subgraph selectors (`model`, `+model`, `model+`, `+model+`, comma-separated).
    pub fn select_models(
        &self,
        selectors: &[String],
    ) -> Result<BTreeSet<CanonicalTableRef>, Vec<String>> {
        let tokens: Vec<&str> = selectors
            .iter()
            .flat_map(|s| s.split(','))
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .collect();
        if tokens.is_empty() {
            return Ok(self.topo_order.iter().cloned().collect());
        }

        let mut downstream: BTreeMap<CanonicalTableRef, Vec<CanonicalTableRef>> = BTreeMap::new();
        for (name, node) in &self.nodes {
            for up in &node.upstream_models {
                downstream.entry(up.clone()).or_default().push(name.clone());
            }
        }

        let mut selected = BTreeSet::new();
        let mut errors = Vec::new();

        for tok in tokens {
            let include_upstream = tok.starts_with('+');
            let after_prefix = tok.strip_prefix('+').unwrap_or(tok);
            let include_downstream = after_prefix.ends_with('+');
            let raw_name = after_prefix
                .strip_suffix('+')
                .unwrap_or(after_prefix)
                .trim();
            if raw_name.is_empty() {
                errors.push(format!("invalid empty model selector `{tok}`"));
                continue;
            }
            let needle = raw_name.to_ascii_lowercase();
            let matches: Vec<&CanonicalTableRef> = self
                .topo_order
                .iter()
                .filter(|m| {
                    let fqn = m.display_fqn();
                    fqn == needle || fqn.ends_with(&format!(".{needle}"))
                })
                .collect();

            let seed = match matches.as_slice() {
                [single] => (*single).clone(),
                [] => {
                    errors.push(format!("selector `{tok}` matched no models"));
                    continue;
                }
                many => {
                    let names: Vec<String> = many.iter().map(|m| m.display_fqn()).collect();
                    errors.push(format!(
                        "selector `{tok}` is ambiguous: {}",
                        names.join(", ")
                    ));
                    continue;
                }
            };

            selected.insert(seed.clone());

            if include_upstream {
                let mut queue = VecDeque::from([seed.clone()]);
                while let Some(cur) = queue.pop_front() {
                    if let Some(node) = self.nodes.get(&cur) {
                        for up in &node.upstream_models {
                            if selected.insert(up.clone()) {
                                queue.push_back(up.clone());
                            }
                        }
                    }
                }
            }

            if include_downstream {
                let mut queue = VecDeque::from([seed]);
                while let Some(cur) = queue.pop_front() {
                    if let Some(children) = downstream.get(&cur) {
                        for child in children {
                            if selected.insert(child.clone()) {
                                queue.push_back(child.clone());
                            }
                        }
                    }
                }
            }
        }

        if errors.is_empty() {
            Ok(selected)
        } else {
            Err(errors)
        }
    }

    /// Return a subgraph preserving topological order over only the models in `selected`.
    #[must_use]
    pub fn filter_subset(&self, selected: &BTreeSet<CanonicalTableRef>) -> Self {
        let topo_order = self
            .topo_order
            .iter()
            .filter(|m| selected.contains(*m))
            .cloned()
            .collect();
        let mut nodes = BTreeMap::new();
        for (name, node) in &self.nodes {
            if !selected.contains(name) {
                continue;
            }
            nodes.insert(
                name.clone(),
                ModelNode {
                    name: node.name.clone(),
                    upstream_models: node
                        .upstream_models
                        .iter()
                        .filter(|u| selected.contains(*u))
                        .cloned()
                        .collect(),
                    external_sources: node.external_sources.clone(),
                },
            );
        }
        Self { topo_order, nodes }
    }
}

/// Build a deterministic topological DAG over all models in `project`.
pub fn build_dag(project: &LoadedProject) -> Result<ProjectDag, Vec<String>> {
    let model_set: BTreeSet<CanonicalTableRef> = project
        .models
        .iter()
        .map(|m| m.canonical_name.clone())
        .collect();

    let mut nodes = BTreeMap::new();
    let mut in_degree: BTreeMap<CanonicalTableRef, usize> = BTreeMap::new();
    let mut dependents: BTreeMap<CanonicalTableRef, Vec<CanonicalTableRef>> = BTreeMap::new();

    for model in &project.models {
        let mut upstream_models = BTreeSet::new();
        let mut external_sources = BTreeSet::new();

        if let Some(q) = &model.def.query {
            for dep in extract_query_dependencies(q) {
                if let Some(resolved) = CanonicalTableRef::resolve(
                    &dep,
                    project.config.default_metalake.as_deref(),
                    project.config.default_catalog.as_deref(),
                    project.config.default_schema.as_deref(),
                ) {
                    if resolved == model.canonical_name {
                        continue;
                    }
                    if model_set.contains(&resolved) {
                        upstream_models.insert(resolved);
                    } else {
                        external_sources.insert(resolved);
                    }
                }
            }
        }

        if let Some(StorageSpec::HybridTiered(hyb)) = &model.def.header.storage {
            if let HotTierSpec::External { table } = &hyb.hot {
                if let Some(resolved) = CanonicalTableRef::resolve(
                    table,
                    project.config.default_metalake.as_deref(),
                    project.config.default_catalog.as_deref(),
                    project.config.default_schema.as_deref(),
                ) {
                    if model_set.contains(&resolved) {
                        upstream_models.insert(resolved);
                    } else {
                        external_sources.insert(resolved);
                    }
                }
            }
        }

        in_degree.insert(model.canonical_name.clone(), upstream_models.len());
        for up in &upstream_models {
            dependents
                .entry(up.clone())
                .or_default()
                .push(model.canonical_name.clone());
        }

        nodes.insert(
            model.canonical_name.clone(),
            ModelNode {
                name: model.canonical_name.clone(),
                upstream_models: upstream_models.into_iter().collect(),
                external_sources: external_sources.into_iter().collect(),
            },
        );
    }

    let mut ready: BTreeSet<CanonicalTableRef> = in_degree
        .iter()
        .filter_map(|(name, &deg)| if deg == 0 { Some(name.clone()) } else { None })
        .collect();

    let mut topo_order = Vec::with_capacity(nodes.len());
    while let Some(next) = ready.pop_first() {
        topo_order.push(next.clone());
        if let Some(children) = dependents.get(&next) {
            for child in children {
                if let Some(deg) = in_degree.get_mut(child) {
                    *deg -= 1;
                    if *deg == 0 {
                        ready.insert(child.clone());
                    }
                }
            }
        }
    }

    if topo_order.len() != nodes.len() {
        let cyclic: Vec<String> = in_degree
            .into_iter()
            .filter_map(
                |(k, deg)| {
                    if deg > 0 {
                        Some(k.display_fqn())
                    } else {
                        None
                    }
                },
            )
            .collect();
        return Err(vec![format!(
            "dependency cycle detected among model(s): {}",
            cyclic.join(", ")
        )]);
    }

    Ok(ProjectDag { topo_order, nodes })
}

/// Run compile-time project safety checks (Iceberg overwrite alignment, `colocate_with`, hybrid retention).
#[must_use]
pub fn validate_project(project: &LoadedProject) -> Vec<String> {
    let mut errors = Vec::new();
    let mut colocate_groups: BTreeMap<String, Vec<(&LoadedModel, &DorisStorageSpec)>> =
        BTreeMap::new();

    for model in &project.models {
        let model_name = model.canonical_name.display_fqn();
        if let ModelKind::ScdType2 { unique_key, .. } = &model.def.header.kind {
            if unique_key.is_empty() {
                errors.push(format!(
                    "model `{model_name}`: SCD_TYPE_2 requires non-empty `unique_key (...)`"
                ));
            }
        }
        match &model.def.header.storage {
            Some(StorageSpec::Iceberg(ice)) => {
                if let ModelKind::IncrementalByTimeRange {
                    batch_size: Some(bs),
                    ..
                } = &model.def.header.kind
                {
                    check_iceberg_overwrite_alignment(
                        &model_name,
                        "batch_size",
                        bs,
                        &ice.partition_by,
                        &mut errors,
                    );
                }
            }
            Some(StorageSpec::Doris(doris)) => {
                if let Some(group) = &doris.colocate_with {
                    colocate_groups
                        .entry(group.clone())
                        .or_default()
                        .push((model, doris));
                }
            }
            Some(StorageSpec::HybridTiered(hyb)) => {
                if let HotTierSpec::Managed(doris) = &hyb.hot {
                    if let Some(group) = &doris.colocate_with {
                        colocate_groups
                            .entry(group.clone())
                            .or_default()
                            .push((model, doris));
                    }
                }

                match hyb.write_mode {
                    HybridWriteMode::HotFirst => {
                        if let Some(offload) = &hyb.offload_after {
                            check_iceberg_overwrite_alignment(
                                &model_name,
                                "offload_after",
                                offload,
                                &hyb.cold.partition_by,
                                &mut errors,
                            );
                            if let Some(retain) = &hyb.retain_hot {
                                if let (Some(ret_h), Some(off_h)) =
                                    (parse_duration_hours(retain), parse_duration_hours(offload))
                                {
                                    if ret_h < off_h {
                                        errors.push(format!(
                                            "model `{model_name}`: HYBRID_TIERED retain_hot ({retain}) cannot be shorter than offload_after ({offload})"
                                        ));
                                    }
                                }
                            }
                        }
                    }
                    HybridWriteMode::ColdFirst | HybridWriteMode::DualWrite => {
                        if let ModelKind::IncrementalByTimeRange {
                            batch_size: Some(bs),
                            ..
                        } = &model.def.header.kind
                        {
                            check_iceberg_overwrite_alignment(
                                &model_name,
                                "batch_size",
                                bs,
                                &hyb.cold.partition_by,
                                &mut errors,
                            );
                        }
                    }
                }
            }
            None => {}
        }
    }

    for (group, members) in colocate_groups {
        validate_colocate_group(&group, &members, &mut errors);
    }

    errors
}

fn check_iceberg_overwrite_alignment(
    model_name: &str,
    field_name: &str,
    duration: &str,
    partition_by: &[Expr],
    errors: &mut Vec<String>,
) {
    let Some(batch_hours) = parse_duration_hours(duration) else {
        return;
    };
    let Some(part_hours) = iceberg_partition_hours(partition_by) else {
        return;
    };
    if batch_hours < part_hours {
        errors.push(format!(
            "model `{model_name}`: `{field_name}` ({duration} = {batch_hours}h) is finer than Iceberg partition granularity ({part_hours}h); dynamic INSERT OVERWRITE would erase sibling data"
        ));
    }
}

fn validate_colocate_group(
    group: &str,
    members: &[(&LoadedModel, &DorisStorageSpec)],
    errors: &mut Vec<String>,
) {
    if members.len() < 2 {
        return;
    }
    let Some((first_model, first_doris)) = members.first() else {
        return;
    };
    let Some((first_buckets, first_cols)) = extract_hash_dist(first_doris) else {
        errors.push(format!(
            "colocate_with group `{group}`: model `{}` must use HASH(...) distribution",
            first_model.canonical_name.display_fqn()
        ));
        return;
    };

    for (model, doris) in members.iter().skip(1) {
        let name = model.canonical_name.display_fqn();
        let Some((buckets, cols)) = extract_hash_dist(doris) else {
            errors.push(format!(
                "colocate_with group `{group}`: model `{name}` must use HASH(...) distribution"
            ));
            continue;
        };
        if buckets != first_buckets {
            errors.push(format!(
                "colocate_with group `{group}` mismatch: `{}` has {first_buckets:?} buckets but `{name}` has {buckets:?}",
                first_model.canonical_name.display_fqn()
            ));
        }
        if cols != first_cols {
            errors.push(format!(
                "colocate_with group `{group}` mismatch: `{}` has {first_cols} hash column(s) but `{name}` has {cols}",
                first_model.canonical_name.display_fqn()
            ));
        }
    }
}

fn extract_hash_dist(doris: &DorisStorageSpec) -> Option<(DorisBuckets, usize)> {
    match &doris.distributed_by {
        Some(DorisDistribution::Hash { columns, buckets }) => {
            Some((buckets.clone(), columns.len()))
        }
        _ => None,
    }
}

/// Parse durations like `1 HOUR`, `1 DAY`, `30 DAYS`, `1 MONTH`, `1 YEAR` into hours.
#[must_use]
pub fn parse_duration_hours(raw: &str) -> Option<u64> {
    let mut parts = raw.split_whitespace();
    let count: u64 = parts.next()?.parse().ok()?;
    let unit = parts.next()?.to_ascii_uppercase();
    let mult = match unit.as_str() {
        "HOUR" | "HOURS" => 1,
        "DAY" | "DAYS" => 24,
        "MONTH" | "MONTHS" => 24 * 30,
        "YEAR" | "YEARS" => 24 * 365,
        _ => return None,
    };
    Some(count * mult)
}

fn iceberg_partition_hours(partition_by: &[Expr]) -> Option<u64> {
    let mut finest: Option<u64> = None;
    for expr in partition_by {
        if let Expr::Function { name, .. } = expr {
            let fn_name = name
                .parts
                .last()
                .map(|p| p.value.to_ascii_lowercase())
                .unwrap_or_default();
            let hours = match fn_name.as_str() {
                "hour" | "hours" => Some(1),
                "day" | "days" => Some(24),
                "month" | "months" => Some(24 * 30),
                "year" | "years" => Some(24 * 365),
                _ => None,
            };
            if let Some(h) = hours {
                finest = Some(finest.map_or(h, |cur| cur.min(h)));
            }
        }
    }
    finest
}
