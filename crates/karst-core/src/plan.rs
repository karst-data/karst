//! Dry-run `ExecutionPlan` builder and JSON serializer.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

use karst_semantics::CanonicalTableRef;
use karst_syntax::ast::{
    DorisKeyType, Expr, FileItem, HotTierSpec, HybridWriteMode, ModelKind, Statement, StorageSpec,
};
use karst_syntax::format_file;
use karst_syntax::token::TriviaStore;

use crate::dag::{build_dag, validate_project};
use crate::fingerprint::{compute_fingerprints_with_plugins, sha256_hex, ModelFingerprints};
use crate::lineage::{build_project_lineage, validate_bound_output_types};
use crate::loader::{LoadedModel, LoadedProject};
use crate::macros::{expand_query_with_plugins, ExternalMacroEvaluator, MacroContext};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteSemantics {
    OverwritePartition,
    UpsertMoW,
    AppendMerge,
    RefreshMtmv,
    FullReplace,
    ViewOnly,
}

impl WriteSemantics {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OverwritePartition => "overwrite_partition",
            Self::UpsertMoW => "upsert_mow",
            Self::AppendMerge => "append_merge",
            Self::RefreshMtmv => "refresh_mtmv",
            Self::FullReplace => "full_replace",
            Self::ViewOnly => "view_only",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhysicalTarget {
    pub tier: String,
    pub storage_kind: String,
    pub table_fqn: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedColumn {
    pub name: String,
    pub data_type: Option<String>,
    pub nullable: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedModel {
    pub name: String,
    pub kind: String,
    pub write_semantics: WriteSemantics,
    pub fingerprints: ModelFingerprints,
    pub physical_targets: Vec<PhysicalTarget>,
    pub output_columns: Vec<PlannedColumn>,
    pub upstream_models: Vec<String>,
    pub external_sources: Vec<String>,
    pub compute_group: Option<String>,
    pub expanded_sql: Option<String>,
    pub change_category: Option<String>,
    pub parent_snapshot_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FullRefreshStep {
    pub step_id: String,
    pub model: String,
    pub physical_table: String,
    pub write_semantics: WriteSemantics,
    pub sql: String,
    pub compute_group: Option<String>,
    pub depends_on: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntervalBatchStep {
    pub step_id: String,
    pub model: String,
    pub tier: String,
    pub physical_table: String,
    pub write_semantics: WriteSemantics,
    pub start_ts: String,
    pub end_ts: String,
    pub sql: String,
    pub compute_group: Option<String>,
    pub depends_on: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanStep {
    CreatePhysicalTable {
        step_id: String,
        model: String,
        tier: String,
        storage_kind: String,
        physical_table: String,
        depends_on: Vec<String>,
    },
    AlterPhysicalTable {
        step_id: String,
        model: String,
        physical_table: String,
        alter_sql: String,
        depends_on: Vec<String>,
    },
    PrepareWapBranch {
        step_id: String,
        model: String,
        iceberg_table: String,
        branch: String,
        depends_on: Vec<String>,
    },
    RunFullRefresh(Box<FullRefreshStep>),
    RunIntervalBatch(Box<IntervalBatchStep>),
    OffloadHotToCold {
        step_id: String,
        model: String,
        hot_table: String,
        cold_table: String,
        offload_after: Option<String>,
        depends_on: Vec<String>,
    },
    RefreshMaterializedView {
        step_id: String,
        model: String,
        mv_table: String,
        refresh_mode: String,
        depends_on: Vec<String>,
    },
    RunAudit {
        step_id: String,
        model: String,
        audit_expr: String,
        depends_on: Vec<String>,
    },
    LoadSeed {
        step_id: String,
        model: String,
        physical_table: String,
        seed_path: String,
        row_count: usize,
        depends_on: Vec<String>,
    },
    PromoteEnvironment {
        step_id: String,
        env: String,
        binding_count: usize,
        depends_on: Vec<String>,
    },
    EvictHotPartitions {
        step_id: String,
        model: String,
        hot_table: String,
        watermark_column: String,
        before_ts: String,
        depends_on: Vec<String>,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PlanOptions {
    pub view_cutoffs: BTreeMap<String, String>,
    pub evict_hot_before: Option<String>,
    pub online_alters: BTreeMap<String, Vec<String>>,
    /// Optional explicit `[start_ts, end_ts)` batch windows per model FQN.
    /// When present with an empty `Vec`, all requested intervals are already filled and 0 batches are emitted.
    pub interval_batches: BTreeMap<String, Vec<(String, String)>>,
    /// Optional dbt/SQLMesh-style model selectors (`model`, `+model`, `model+`, `+model+`).
    pub model_selectors: Vec<String>,
    /// Reuse existing physical tables and carry forward historical intervals on breaking logic changes.
    pub forward_only: bool,
    /// Earliest UTC timestamp (`YYYY-MM-DD[ HH:MM:SS]`) to backfill in forward-only mode.
    pub effective_from: Option<String>,
    /// Cap missing interval batches in non-prod environments when previewing forward-only changes.
    pub dev_preview_intervals: Option<usize>,
    /// Physical target overrides per model FQN (populated from active bindings on forward-only/non-breaking reuse).
    pub physical_table_overrides: BTreeMap<String, Vec<PhysicalTarget>>,
    /// Classified change category per model FQN (for `StateStore` v2 tracking).
    pub change_categories: BTreeMap<String, String>,
    /// Prior active `snapshot_id` per model FQN (for `StateStore` v2 interval carry-forward).
    pub parent_snapshot_ids: BTreeMap<String, String>,
    /// When set, isolate Iceberg table writes and audits onto this WAP branch before promotion.
    pub wap_branch: Option<String>,
}

/// Parse an interval batch size specification (e.g. `"1 DAY"`, `"1 HOUR"`, `"15 MINUTES"`)
/// into positive seconds.
#[must_use]
pub fn parse_batch_size_secs(raw: &str) -> Option<i64> {
    let mut parts = raw.split_whitespace();
    let count: i64 = parts.next()?.parse().ok()?;
    let unit = parts.next()?;
    if parts.next().is_some() || count <= 0 {
        return None;
    }
    let mult = match unit.to_ascii_uppercase().as_str() {
        "SECOND" | "SECONDS" => 1,
        "MINUTE" | "MINUTES" => 60,
        "HOUR" | "HOURS" => 3_600,
        "DAY" | "DAYS" => 86_400,
        "WEEK" | "WEEKS" => 604_800,
        _ => return None,
    };
    count.checked_mul(mult)
}

impl PlanStep {
    #[must_use]
    pub fn step_id(&self) -> &str {
        match self {
            Self::CreatePhysicalTable { step_id, .. }
            | Self::AlterPhysicalTable { step_id, .. }
            | Self::PrepareWapBranch { step_id, .. }
            | Self::OffloadHotToCold { step_id, .. }
            | Self::RefreshMaterializedView { step_id, .. }
            | Self::RunAudit { step_id, .. }
            | Self::LoadSeed { step_id, .. }
            | Self::PromoteEnvironment { step_id, .. }
            | Self::EvictHotPartitions { step_id, .. } => step_id,
            Self::RunFullRefresh(s) => &s.step_id,
            Self::RunIntervalBatch(s) => &s.step_id,
        }
    }

    #[must_use]
    pub fn depends_on(&self) -> &[String] {
        match self {
            Self::CreatePhysicalTable { depends_on, .. }
            | Self::AlterPhysicalTable { depends_on, .. }
            | Self::PrepareWapBranch { depends_on, .. }
            | Self::OffloadHotToCold { depends_on, .. }
            | Self::RefreshMaterializedView { depends_on, .. }
            | Self::RunAudit { depends_on, .. }
            | Self::LoadSeed { depends_on, .. }
            | Self::PromoteEnvironment { depends_on, .. }
            | Self::EvictHotPartitions { depends_on, .. } => depends_on,
            Self::RunFullRefresh(s) => &s.depends_on,
            Self::RunIntervalBatch(s) => &s.depends_on,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionPlan {
    pub plan_id: String,
    pub env: String,
    pub wap_branch: Option<String>,
    pub topo_order: Vec<String>,
    pub models: Vec<PlannedModel>,
    pub steps: Vec<PlanStep>,
}

impl ExecutionPlan {
    /// Group `self.steps` into deterministic topological execution waves where every step in
    /// wave `k` has all its `depends_on` predecessors satisfied in waves `< k`.
    pub fn execution_layers(&self) -> Result<Vec<Vec<&PlanStep>>, String> {
        let mut idx_by_id: BTreeMap<&str, usize> = BTreeMap::new();
        for (idx, step) in self.steps.iter().enumerate() {
            let sid = step.step_id();
            if idx_by_id.insert(sid, idx).is_some() {
                return Err(format!("duplicate step_id `{sid}` in execution plan"));
            }
        }

        let n = self.steps.len();
        let mut in_degree = vec![0usize; n];
        let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); n];
        for (idx, step) in self.steps.iter().enumerate() {
            let mut seen_deps: BTreeSet<&str> = BTreeSet::new();
            for dep in step.depends_on() {
                if !seen_deps.insert(dep.as_str()) {
                    continue;
                }
                let &dep_idx = idx_by_id.get(dep.as_str()).ok_or_else(|| {
                    format!(
                        "step `{}` references unknown dependency `{dep}`",
                        step.step_id()
                    )
                })?;
                in_degree[idx] += 1;
                dependents[dep_idx].push(idx);
            }
        }

        let mut layers: Vec<Vec<&PlanStep>> = Vec::new();
        let mut remaining = n;
        let mut ready: Vec<usize> = (0..n).filter(|&i| in_degree[i] == 0).collect();

        while !ready.is_empty() {
            let mut wave = Vec::with_capacity(ready.len());
            let mut next_ready = Vec::new();
            for idx in ready {
                wave.push(&self.steps[idx]);
                remaining -= 1;
                for &child in &dependents[idx] {
                    in_degree[child] -= 1;
                    if in_degree[child] == 0 {
                        next_ready.push(child);
                    }
                }
            }
            next_ready.sort_unstable();
            layers.push(wave);
            ready = next_ready;
        }

        if remaining > 0 {
            return Err("cycle detected in execution plan step dependencies".to_string());
        }
        Ok(layers)
    }

    #[must_use]
    pub fn render_summary(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "ExecutionPlan {} (env: {})", self.plan_id, self.env);
        let _ = writeln!(out, "Models ({}):", self.models.len());
        for m in &self.models {
            let _ = writeln!(
                out,
                "  - {} [{}] write={} snapshot={}..",
                m.name,
                m.kind,
                m.write_semantics.as_str(),
                &m.fingerprints.snapshot_id[..12]
            );
            for pt in &m.physical_targets {
                let _ = writeln!(
                    out,
                    "      tier={} ({}) -> {}",
                    pt.tier, pt.storage_kind, pt.table_fqn
                );
            }
            if !m.output_columns.is_empty() {
                let cols: Vec<String> = m
                    .output_columns
                    .iter()
                    .map(|c| format!("{}:{}", c.name, c.data_type.as_deref().unwrap_or("UNKNOWN")))
                    .collect();
                let _ = writeln!(out, "      schema=[{}]", cols.join(", "));
            }
        }
        let _ = writeln!(out, "Steps ({}):", self.steps.len());
        for s in &self.steps {
            let _ = writeln!(out, "  - {}", describe_step(s));
        }
        out
    }

    #[must_use]
    pub fn to_json(&self) -> String {
        let mut out = String::new();
        out.push_str("{\n");
        let _ = writeln!(out, "  \"plan_id\": \"{}\",", json_escape(&self.plan_id));
        let _ = writeln!(out, "  \"env\": \"{}\",", json_escape(&self.env));
        if let Some(ref branch) = self.wap_branch {
            let _ = writeln!(out, "  \"wap_branch\": \"{}\",", json_escape(branch));
        }

        out.push_str("  \"topo_order\": [");
        for (i, m) in self.topo_order.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            let _ = write!(out, "\"{}\"", json_escape(m));
        }
        out.push_str("],\n");

        out.push_str("  \"models\": [\n");
        for (i, m) in self.models.iter().enumerate() {
            if i > 0 {
                out.push_str(",\n");
            }
            write_planned_model_json(m, &mut out);
        }
        out.push_str("\n  ],\n");

        out.push_str("  \"steps\": [\n");
        for (i, s) in self.steps.iter().enumerate() {
            if i > 0 {
                out.push_str(",\n");
            }
            write_step_json(s, &mut out);
        }
        out.push_str("\n  ]\n}");
        out
    }
}

/// Build a dry-run `ExecutionPlan` for `project` targeting `env`.
pub fn build_dry_run_plan(
    project: &LoadedProject,
    env: &str,
    base_ctx: &MacroContext,
) -> Result<ExecutionPlan, Vec<String>> {
    build_dry_run_plan_with_options(project, env, base_ctx, None, &PlanOptions::default())
}

/// Build a dry-run `ExecutionPlan` with optional Tier-2 WASM plugin macro evaluation.
pub fn build_dry_run_plan_with_plugins(
    project: &LoadedProject,
    env: &str,
    base_ctx: &MacroContext,
    plugin_eval: Option<&dyn ExternalMacroEvaluator>,
) -> Result<ExecutionPlan, Vec<String>> {
    build_dry_run_plan_with_options(project, env, base_ctx, plugin_eval, &PlanOptions::default())
}

/// Build a dry-run `ExecutionPlan` with WASM plugins, per-model watermark cutoffs, and hot eviction options.
pub fn build_dry_run_plan_with_options(
    project: &LoadedProject,
    env: &str,
    base_ctx: &MacroContext,
    plugin_eval: Option<&dyn ExternalMacroEvaluator>,
    options: &PlanOptions,
) -> Result<ExecutionPlan, Vec<String>> {
    let dag = build_dag(project)?;
    let val_errors = validate_project(project);
    if !val_errors.is_empty() {
        return Err(val_errors);
    }
    let selected_set: Option<BTreeSet<CanonicalTableRef>> = if options.model_selectors.is_empty() {
        None
    } else {
        Some(dag.select_models(&options.model_selectors)?)
    };

    let model_by_name: BTreeMap<&CanonicalTableRef, &LoadedModel> = project
        .models
        .iter()
        .map(|m| (&m.canonical_name, m))
        .collect();

    let mut macro_expanded_queries = BTreeMap::new();
    let mut fp_expanded_queries = BTreeMap::new();
    let mut used_macros_by_model: BTreeMap<CanonicalTableRef, Vec<String>> = BTreeMap::new();
    let mut plugin_hashes_by_model: BTreeMap<CanonicalTableRef, BTreeMap<String, String>> =
        BTreeMap::new();
    for name in &dag.topo_order {
        let model = model_by_name[name];
        let mut model_ctx = base_ctx.clone();
        model_ctx.env = env.to_string();
        model_ctx.this_model = name.display_fqn();
        let fp_ctx = MacroContext::for_fingerprint(env, &model_ctx.this_model);

        if let Some(q) = &model.def.query {
            let (eq, used, plugin_hashes) =
                expand_query_with_plugins(q, &project.macros, &model_ctx, plugin_eval)?;
            let (fp_eq, _, _) =
                expand_query_with_plugins(q, &project.macros, &fp_ctx, plugin_eval)?;
            macro_expanded_queries.insert(name.clone(), eq);
            fp_expanded_queries.insert(name.clone(), fp_eq);
            used_macros_by_model.insert(name.clone(), used);
            plugin_hashes_by_model.insert(name.clone(), plugin_hashes);
        }
    }

    let lineage = build_project_lineage(project, &dag, &macro_expanded_queries);
    let fp_lineage = build_project_lineage(project, &dag, &fp_expanded_queries);
    let type_errors = validate_bound_output_types(project, &lineage);
    if !type_errors.is_empty() {
        return Err(type_errors);
    }

    let mut data_hashes: BTreeMap<CanonicalTableRef, String> = BTreeMap::new();
    let mut terminal_step_by_model: BTreeMap<CanonicalTableRef, Vec<String>> = BTreeMap::new();
    let mut planned_models = Vec::new();
    let mut steps = Vec::new();
    let mut audit_step_ids = Vec::new();
    let mut pending_evictions: Vec<(String, String, String, String)> = Vec::new();
    let mut step_seq = 0usize;

    let mut next_step_id = |prefix: &str| {
        step_seq += 1;
        format!("{prefix}_{step_seq:03}")
    };

    for name in &dag.topo_order {
        let model = model_by_name[name];
        let node = &dag.nodes[name];
        let model_fqn = name.display_fqn();

        let mut model_ctx = base_ctx.clone();
        model_ctx.env = env.to_string();
        model_ctx.this_model = model_fqn.clone();

        let lin = lineage.models.get(name);
        let fp_expanded_query = fp_lineage
            .models
            .get(name)
            .and_then(|l| l.expanded_query.as_ref());
        let used_macros = used_macros_by_model
            .get(name)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let mut output_columns: Vec<PlannedColumn> = lin
            .map(|l| {
                l.columns
                    .iter()
                    .map(|c| PlannedColumn {
                        name: c.name.clone(),
                        data_type: c.data_type.as_ref().map(|d| d.display_sql()),
                        nullable: c.nullable,
                    })
                    .collect()
            })
            .unwrap_or_default();

        if matches!(model.def.header.kind, ModelKind::ScdType2 { .. }) {
            for (col_name, col_type, nullable) in [
                ("valid_from", "DATETIME(6)", false),
                ("valid_to", "DATETIME(6)", true),
                ("is_current", "BOOLEAN", false),
            ] {
                if !output_columns
                    .iter()
                    .any(|c| c.name.eq_ignore_ascii_case(col_name))
                {
                    output_columns.push(PlannedColumn {
                        name: col_name.to_string(),
                        data_type: Some(col_type.to_string()),
                        nullable,
                    });
                }
            }
        }

        let mut resolved_seed = None;
        if matches!(model.def.header.kind, ModelKind::Seed) {
            if let Some(seed_path) = crate::seed::resolve_seed_path(&project.root, model) {
                if let Ok(seed) = crate::seed::parse_csv_seed(&seed_path) {
                    if output_columns.is_empty() {
                        output_columns.clone_from(&seed.columns);
                    }
                    resolved_seed = Some((seed_path, seed));
                }
            }
        }

        let mut upstream_hashes = BTreeMap::new();
        for up in &node.upstream_models {
            if let Some(h) = data_hashes.get(up) {
                upstream_hashes.insert(up.clone(), h.clone());
            }
        }

        let empty_plugins = BTreeMap::new();
        let plugin_hashes = plugin_hashes_by_model.get(name).unwrap_or(&empty_plugins);
        let mut fingerprints = compute_fingerprints_with_plugins(
            model,
            fp_expanded_query,
            used_macros,
            &project.macros,
            &upstream_hashes,
            plugin_hashes,
        );
        if let Some((ref seed_path, _)) = resolved_seed {
            if let Ok(bytes) = std::fs::read(seed_path) {
                let seed_sha = sha256_hex(&bytes);
                fingerprints.data_hash = sha256_hex(
                    format!("{}:seed_csv={seed_sha}", fingerprints.data_hash).as_bytes(),
                );
                fingerprints.snapshot_id = sha256_hex(
                    format!(
                        "{model_fqn}:{}:{}",
                        fingerprints.data_hash, fingerprints.physical_hash
                    )
                    .as_bytes(),
                );
            }
        }
        data_hashes.insert(name.clone(), fingerprints.data_hash.clone());
        if selected_set.as_ref().is_some_and(|s| !s.contains(name)) {
            continue;
        }

        let expanded_query = lin.and_then(|l| l.expanded_query.as_ref());
        let write_semantics = determine_write_semantics(model);
        let reused_existing_physical = options
            .physical_table_overrides
            .get(&model_fqn)
            .filter(|v| !v.is_empty())
            .cloned();
        let physical_targets = reused_existing_physical
            .as_ref()
            .cloned()
            .unwrap_or_else(|| derive_physical_targets(model, &fingerprints.snapshot_id));
        let compute_group = extract_compute_group(model);
        let expanded_sql = expanded_query.map(format_query_sql);

        let upstream_deps: Vec<String> = node
            .upstream_models
            .iter()
            .flat_map(|u| terminal_step_by_model.get(u).into_iter().flatten().cloned())
            .collect();

        let mut model_exec_deps = Vec::new();
        if write_semantics != WriteSemantics::ViewOnly && reused_existing_physical.is_none() {
            for pt in &physical_targets {
                if pt.storage_kind == "external_doris" {
                    continue;
                }
                let create_id = next_step_id("create");
                steps.push(PlanStep::CreatePhysicalTable {
                    step_id: create_id.clone(),
                    model: model_fqn.clone(),
                    tier: pt.tier.clone(),
                    storage_kind: pt.storage_kind.clone(),
                    physical_table: pt.table_fqn.clone(),
                    depends_on: upstream_deps.clone(),
                });
                model_exec_deps.push(create_id);
            }
        } else {
            model_exec_deps.extend(upstream_deps);
        }
        if let Some(alters) = options.online_alters.get(&model_fqn) {
            let primary_tbl = physical_targets
                .first()
                .map(|p| p.table_fqn.clone())
                .unwrap_or_else(|| model_fqn.clone());
            for alter_sql in alters {
                let alter_id = next_step_id("alter");
                steps.push(PlanStep::AlterPhysicalTable {
                    step_id: alter_id.clone(),
                    model: model_fqn.clone(),
                    physical_table: primary_tbl.clone(),
                    alter_sql: alter_sql.clone(),
                    depends_on: std::mem::take(&mut model_exec_deps),
                });
                model_exec_deps.push(alter_id);
            }
        }
        if let Some(branch) = options.wap_branch.as_deref().filter(|b| !b.is_empty()) {
            for pt in &physical_targets {
                if pt.storage_kind == "iceberg" {
                    let wap_id = next_step_id("wap_branch");
                    steps.push(PlanStep::PrepareWapBranch {
                        step_id: wap_id.clone(),
                        model: model_fqn.clone(),
                        iceberg_table: pt.table_fqn.clone(),
                        branch: branch.to_string(),
                        depends_on: std::mem::take(&mut model_exec_deps),
                    });
                    model_exec_deps.push(wap_id);
                }
            }
        }

        let sql_text = expanded_sql.clone().unwrap_or_default();
        let main_step_ids: Vec<String> = match (&model.def.header.kind, &model.def.header.storage) {
            (ModelKind::MaterializedView { refresh, .. }, _) => {
                let id = next_step_id("refresh_mv");
                let mv_table = physical_targets
                    .first()
                    .map(|p| p.table_fqn.clone())
                    .unwrap_or_else(|| model_fqn.clone());
                steps.push(PlanStep::RefreshMaterializedView {
                    step_id: id.clone(),
                    model: model_fqn.clone(),
                    mv_table,
                    refresh_mode: refresh.clone(),
                    depends_on: model_exec_deps,
                });
                vec![id]
            }
            (_, Some(StorageSpec::HybridTiered(hyb))) => {
                let hot_target = &physical_targets[0];
                let cold_target = &physical_targets[1];
                if let HotTierSpec::Managed(_) = &hyb.hot {
                    if let Some(before_ts) = &options.evict_hot_before {
                        if !before_ts.is_empty() {
                            pending_evictions.push((
                                model_fqn.clone(),
                                hot_target.table_fqn.clone(),
                                hyb.watermark_column.value.clone(),
                                before_ts.clone(),
                            ));
                        }
                    }
                }

                let default_window = [(model_ctx.start_ts.clone(), model_ctx.end_ts.clone())];
                let windows: &[(String, String)] = match options.interval_batches.get(&model_fqn) {
                    Some(explicit) => explicit.as_slice(),
                    None => &default_window,
                };
                if windows.is_empty() {
                    model_exec_deps
                } else {
                    let cutoff = options
                        .view_cutoffs
                        .get(&model_fqn)
                        .or_else(|| options.view_cutoffs.get("*"))
                        .map(String::as_str)
                        .unwrap_or("");
                    let mut cold_ids = Vec::new();
                    let mut hot_ids = Vec::new();

                    for (w_start, w_end) in windows {
                        let start = w_start.as_str();
                        let end = w_end.as_str();

                        if !cutoff.is_empty()
                            && !start.is_empty()
                            && !end.is_empty()
                            && end <= cutoff
                        {
                            let batch_sql = expand_window_sql(
                                model,
                                &model_ctx,
                                &sql_text,
                                start,
                                end,
                                &project.macros,
                                plugin_eval,
                            )?;
                            let write_id = next_step_id("interval");
                            steps.push(PlanStep::RunIntervalBatch(Box::new(IntervalBatchStep {
                                step_id: write_id.clone(),
                                model: model_fqn.clone(),
                                tier: cold_target.tier.clone(),
                                physical_table: cold_target.table_fqn.clone(),
                                write_semantics,
                                start_ts: start.to_string(),
                                end_ts: end.to_string(),
                                sql: batch_sql,
                                compute_group: compute_group.clone(),
                                depends_on: model_exec_deps.clone(),
                            })));
                            cold_ids.push(write_id);
                        } else if !cutoff.is_empty()
                            && !start.is_empty()
                            && !end.is_empty()
                            && start < cutoff
                            && cutoff < end
                        {
                            let cold_sql = expand_window_sql(
                                model,
                                &model_ctx,
                                &sql_text,
                                start,
                                cutoff,
                                &project.macros,
                                plugin_eval,
                            )?;
                            let hot_sql = expand_window_sql(
                                model,
                                &model_ctx,
                                &sql_text,
                                cutoff,
                                end,
                                &project.macros,
                                plugin_eval,
                            )?;

                            let cold_id = next_step_id("interval");
                            steps.push(PlanStep::RunIntervalBatch(Box::new(IntervalBatchStep {
                                step_id: cold_id.clone(),
                                model: model_fqn.clone(),
                                tier: cold_target.tier.clone(),
                                physical_table: cold_target.table_fqn.clone(),
                                write_semantics,
                                start_ts: start.to_string(),
                                end_ts: cutoff.to_string(),
                                sql: cold_sql,
                                compute_group: compute_group.clone(),
                                depends_on: model_exec_deps.clone(),
                            })));
                            cold_ids.push(cold_id);

                            let hot_id = next_step_id("interval");
                            steps.push(PlanStep::RunIntervalBatch(Box::new(IntervalBatchStep {
                                step_id: hot_id.clone(),
                                model: model_fqn.clone(),
                                tier: hot_target.tier.clone(),
                                physical_table: hot_target.table_fqn.clone(),
                                write_semantics,
                                start_ts: cutoff.to_string(),
                                end_ts: end.to_string(),
                                sql: hot_sql,
                                compute_group: compute_group.clone(),
                                depends_on: model_exec_deps.clone(),
                            })));
                            hot_ids.push(hot_id);
                        } else {
                            let batch_sql = expand_window_sql(
                                model,
                                &model_ctx,
                                &sql_text,
                                start,
                                end,
                                &project.macros,
                                plugin_eval,
                            )?;
                            let write_id = next_step_id("interval");
                            let (write_tier, write_table, is_hot) = match hyb.write_mode {
                                HybridWriteMode::HotFirst | HybridWriteMode::DualWrite => {
                                    (&hot_target.tier, &hot_target.table_fqn, true)
                                }
                                HybridWriteMode::ColdFirst => {
                                    (&cold_target.tier, &cold_target.table_fqn, false)
                                }
                            };
                            steps.push(PlanStep::RunIntervalBatch(Box::new(IntervalBatchStep {
                                step_id: write_id.clone(),
                                model: model_fqn.clone(),
                                tier: write_tier.clone(),
                                physical_table: write_table.clone(),
                                write_semantics,
                                start_ts: start.to_string(),
                                end_ts: end.to_string(),
                                sql: batch_sql,
                                compute_group: compute_group.clone(),
                                depends_on: model_exec_deps.clone(),
                            })));
                            if is_hot {
                                hot_ids.push(write_id);
                            } else {
                                cold_ids.push(write_id);
                            }
                        }
                    }

                    if !hot_ids.is_empty()
                        && matches!(
                            hyb.write_mode,
                            HybridWriteMode::HotFirst | HybridWriteMode::DualWrite
                        )
                    {
                        let offload_id = next_step_id("offload");
                        steps.push(PlanStep::OffloadHotToCold {
                            step_id: offload_id.clone(),
                            model: model_fqn.clone(),
                            hot_table: hot_target.table_fqn.clone(),
                            cold_table: cold_target.table_fqn.clone(),
                            offload_after: hyb.offload_after.clone(),
                            depends_on: hot_ids,
                        });
                        cold_ids.push(offload_id);
                    }
                    cold_ids
                }
            }
            (ModelKind::IncrementalByTimeRange { .. }, _) => {
                let default_window = [(model_ctx.start_ts.clone(), model_ctx.end_ts.clone())];
                let windows: &[(String, String)] = match options.interval_batches.get(&model_fqn) {
                    Some(explicit) => explicit.as_slice(),
                    None => &default_window,
                };
                if windows.is_empty() {
                    model_exec_deps
                } else {
                    let target = physical_targets
                        .first()
                        .map(|p| p.table_fqn.clone())
                        .unwrap_or_else(|| model_fqn.clone());
                    let mut batch_ids = Vec::with_capacity(windows.len());
                    for (w_start, w_end) in windows {
                        let batch_sql = expand_window_sql(
                            model,
                            &model_ctx,
                            &sql_text,
                            w_start,
                            w_end,
                            &project.macros,
                            plugin_eval,
                        )?;
                        let id = next_step_id("interval");
                        steps.push(PlanStep::RunIntervalBatch(Box::new(IntervalBatchStep {
                            step_id: id.clone(),
                            model: model_fqn.clone(),
                            tier: "primary".to_string(),
                            physical_table: target.clone(),
                            write_semantics,
                            start_ts: w_start.clone(),
                            end_ts: w_end.clone(),
                            sql: batch_sql,
                            compute_group: compute_group.clone(),
                            depends_on: model_exec_deps.clone(),
                        })));
                        batch_ids.push(id);
                    }
                    batch_ids
                }
            }
            (
                ModelKind::Full
                | ModelKind::IncrementalByUniqueKey { .. }
                | ModelKind::ScdType2 { .. },
                _,
            ) => {
                let id = next_step_id("refresh");
                let target = physical_targets
                    .first()
                    .map(|p| p.table_fqn.clone())
                    .unwrap_or_else(|| model_fqn.clone());
                steps.push(PlanStep::RunFullRefresh(Box::new(FullRefreshStep {
                    step_id: id.clone(),
                    model: model_fqn.clone(),
                    physical_table: target,
                    write_semantics,
                    sql: sql_text,
                    compute_group: compute_group.clone(),
                    depends_on: model_exec_deps,
                })));
                vec![id]
            }
            (ModelKind::Seed, _) => {
                let id = next_step_id("seed");
                let target = physical_targets
                    .first()
                    .map(|p| p.table_fqn.clone())
                    .unwrap_or_else(|| model_fqn.clone());
                let (seed_path_str, row_count) = match &resolved_seed {
                    Some((p, seed)) => (p.to_string_lossy().to_string(), seed.rows.len()),
                    None => (String::new(), 0),
                };
                steps.push(PlanStep::LoadSeed {
                    step_id: id.clone(),
                    model: model_fqn.clone(),
                    physical_table: target,
                    seed_path: seed_path_str,
                    row_count,
                    depends_on: model_exec_deps,
                });
                vec![id]
            }
            (ModelKind::View | ModelKind::External, _) => model_exec_deps,
        };

        let mut model_terminals = main_step_ids.clone();
        for audit_expr in &model.def.header.audits {
            let audit_id = next_step_id("audit");
            let rendered_audit = format_expr_inline(audit_expr);
            steps.push(PlanStep::RunAudit {
                step_id: audit_id.clone(),
                model: model_fqn.clone(),
                audit_expr: rendered_audit,
                depends_on: main_step_ids.clone(),
            });
            audit_step_ids.push(audit_id.clone());
            model_terminals = vec![audit_id];
        }

        if !model_terminals.is_empty() {
            terminal_step_by_model.insert(name.clone(), model_terminals);
        }

        let change_category = options.change_categories.get(&model_fqn).cloned();
        let parent_snapshot_id = options.parent_snapshot_ids.get(&model_fqn).cloned();

        planned_models.push(PlannedModel {
            name: model_fqn,
            kind: model_kind_label(&model.def.header.kind).to_string(),
            write_semantics,
            fingerprints,
            physical_targets,
            output_columns,
            upstream_models: node
                .upstream_models
                .iter()
                .map(CanonicalTableRef::display_fqn)
                .collect(),
            external_sources: node
                .external_sources
                .iter()
                .map(CanonicalTableRef::display_fqn)
                .collect(),
            compute_group,
            expanded_sql,
            change_category,
            parent_snapshot_id,
        });
    }

    let mut promote_deps: Vec<String> = terminal_step_by_model.into_values().flatten().collect();
    for a_id in audit_step_ids {
        if !promote_deps.contains(&a_id) {
            promote_deps.push(a_id);
        }
    }
    let promote_id = next_step_id("promote");
    steps.push(PlanStep::PromoteEnvironment {
        step_id: promote_id.clone(),
        env: env.to_string(),
        binding_count: planned_models.len(),
        depends_on: promote_deps,
    });
    for (model, hot_table, watermark_column, before_ts) in pending_evictions {
        let evict_id = next_step_id("evict");
        steps.push(PlanStep::EvictHotPartitions {
            step_id: evict_id,
            model,
            hot_table,
            watermark_column,
            before_ts,
            depends_on: vec![promote_id.clone()],
        });
    }

    let mut plan_seed = format!("env:{env}");
    for m in &planned_models {
        let _ = write!(plan_seed, "|{}:{}", m.name, m.fingerprints.snapshot_id);
    }
    for s in &steps {
        if let PlanStep::RunIntervalBatch(b) = s {
            let _ = write!(
                plan_seed,
                "|batch:{}:{}:{}..{}",
                b.model, b.tier, b.start_ts, b.end_ts
            );
        }
    }
    let plan_id = format!("plan_{}", &sha256_hex(plan_seed.as_bytes())[..12]);

    Ok(ExecutionPlan {
        plan_id,
        env: env.to_string(),
        wap_branch: options.wap_branch.clone(),
        topo_order: dag
            .topo_order
            .iter()
            .filter(|m| selected_set.as_ref().is_none_or(|s| s.contains(*m)))
            .map(CanonicalTableRef::display_fqn)
            .collect(),
        models: planned_models,
        steps,
    })
}

fn expand_window_sql(
    model: &LoadedModel,
    base_ctx: &MacroContext,
    fallback_sql: &str,
    start_ts: &str,
    end_ts: &str,
    macros: &crate::macros::MacroRegistry,
    plugin_eval: Option<&dyn ExternalMacroEvaluator>,
) -> Result<String, Vec<String>> {
    if start_ts == base_ctx.start_ts && end_ts == base_ctx.end_ts {
        return Ok(fallback_sql.to_string());
    }
    let Some(q) = &model.def.query else {
        return Ok(fallback_sql.to_string());
    };
    let mut w_ctx = base_ctx.clone();
    w_ctx.start_ts = start_ts.to_string();
    w_ctx.start_ds = start_ts.chars().take(10).collect();
    w_ctx.end_ts = end_ts.to_string();
    w_ctx.end_ds = end_ts.chars().take(10).collect();
    let (eq, _, _) = expand_query_with_plugins(q, macros, &w_ctx, plugin_eval)?;
    Ok(format_query_sql(&eq))
}

fn format_query_sql(q: &karst_syntax::ast::Query) -> String {
    format_file(
        &[FileItem::Statement(Statement::Query(Box::new(q.clone())))],
        &TriviaStore::default(),
    )
    .trim()
    .to_string()
}

fn determine_write_semantics(model: &LoadedModel) -> WriteSemantics {
    match &model.def.header.kind {
        ModelKind::View | ModelKind::External => WriteSemantics::ViewOnly,
        ModelKind::Full | ModelKind::Seed => WriteSemantics::FullReplace,
        ModelKind::MaterializedView { .. } => WriteSemantics::RefreshMtmv,
        ModelKind::IncrementalByUniqueKey { .. } | ModelKind::ScdType2 { .. } => {
            WriteSemantics::UpsertMoW
        }
        ModelKind::IncrementalByTimeRange { .. } => {
            if let Some(StorageSpec::Doris(d)) = &model.def.header.storage {
                if let Some(km) = &d.key_model {
                    return match km.key_type {
                        DorisKeyType::Aggregate => WriteSemantics::AppendMerge,
                        DorisKeyType::Unique => WriteSemantics::UpsertMoW,
                        DorisKeyType::Duplicate => WriteSemantics::OverwritePartition,
                    };
                }
            }
            WriteSemantics::OverwritePartition
        }
    }
}

fn derive_physical_targets(model: &LoadedModel, snapshot_id: &str) -> Vec<PhysicalTarget> {
    let short = &snapshot_id[..8];
    let c = &model.canonical_name;
    let prefix = match (&c.metalake, &c.catalog, &c.schema) {
        (Some(ml), Some(cat), Some(sch)) => format!("{ml}.{cat}.mesh__{sch}"),
        (None, Some(cat), Some(sch)) => format!("{cat}.mesh__{sch}"),
        (_, _, Some(sch)) => format!("mesh__{sch}"),
        _ => "mesh__default".to_string(),
    };
    let base = format!("{prefix}.{}", c.table);

    match &model.def.header.storage {
        Some(StorageSpec::Doris(_)) => vec![PhysicalTarget {
            tier: "primary".to_string(),
            storage_kind: "doris_internal".to_string(),
            table_fqn: format!("{base}__{short}"),
        }],
        Some(StorageSpec::Iceberg(ice)) => {
            let cat = ice
                .catalog
                .as_ref()
                .map(|id| id.value.as_str())
                .or(c.catalog.as_deref())
                .unwrap_or("lakehouse");
            let sch = c.schema.as_deref().unwrap_or("default");
            vec![PhysicalTarget {
                tier: "primary".to_string(),
                storage_kind: "iceberg".to_string(),
                table_fqn: format!("{cat}.mesh__{sch}.{}__{short}", c.table),
            }]
        }
        Some(StorageSpec::HybridTiered(hyb)) => {
            let hot_target = match &hyb.hot {
                HotTierSpec::Managed(_) => PhysicalTarget {
                    tier: "hot".to_string(),
                    storage_kind: "doris_internal".to_string(),
                    table_fqn: format!(
                        "internal.mesh__{}.{}__{short}_hot",
                        c.schema.as_deref().unwrap_or("default"),
                        c.table
                    ),
                },
                HotTierSpec::External { table } => PhysicalTarget {
                    tier: "hot".to_string(),
                    storage_kind: "external_doris".to_string(),
                    table_fqn: table.display_name(),
                },
            };
            let cold_cat = hyb
                .cold
                .catalog
                .as_ref()
                .map(|id| id.value.as_str())
                .unwrap_or("lakehouse");
            let cold_target = PhysicalTarget {
                tier: "cold".to_string(),
                storage_kind: "iceberg".to_string(),
                table_fqn: format!(
                    "{cold_cat}.mesh__{}.{}__{short}_cold",
                    c.schema.as_deref().unwrap_or("default"),
                    c.table
                ),
            };
            vec![hot_target, cold_target]
        }
        None => Vec::new(),
    }
}

fn extract_compute_group(model: &LoadedModel) -> Option<String> {
    for (k, v) in &model.def.header.session {
        if k.value.eq_ignore_ascii_case("compute_group")
            || k.value.eq_ignore_ascii_case("workload_group")
        {
            return match v {
                Expr::String(s) | Expr::Number(s) => Some(s.clone()),
                Expr::Ident(id) => Some(id.value.clone()),
                _ => None,
            };
        }
    }
    None
}

const fn model_kind_label(kind: &ModelKind) -> &'static str {
    match kind {
        ModelKind::View => "VIEW",
        ModelKind::Full => "FULL",
        ModelKind::IncrementalByTimeRange { .. } => "INCREMENTAL_BY_TIME_RANGE",
        ModelKind::IncrementalByUniqueKey { .. } => "INCREMENTAL_BY_UNIQUE_KEY",
        ModelKind::MaterializedView { .. } => "MATERIALIZED_VIEW",
        ModelKind::ScdType2 { .. } => "SCD_TYPE_2",
        ModelKind::Seed => "SEED",
        ModelKind::External => "EXTERNAL",
    }
}

fn format_expr_inline(expr: &Expr) -> String {
    match expr {
        Expr::Function {
            name, args, filter, ..
        } => {
            let rendered_args: Vec<String> = args.iter().map(format_expr_inline).collect();
            let base = format!("{}({})", name.display_name(), rendered_args.join(", "));
            if let Some(pred) = filter {
                format!("{base} FILTER (WHERE {})", format_expr_inline(pred))
            } else {
                base
            }
        }
        Expr::Ident(id) => id.value.clone(),
        Expr::CompoundIdent(parts) => parts
            .iter()
            .map(|p| p.value.as_str())
            .collect::<Vec<_>>()
            .join("."),
        Expr::String(s) => format!("'{s}'"),
        Expr::Number(n) => n.clone(),
        _ => format!("{expr:?}"),
    }
}

fn describe_step(step: &PlanStep) -> String {
    match step {
        PlanStep::CreatePhysicalTable {
            step_id,
            model,
            tier,
            storage_kind,
            physical_table,
            ..
        } => format!("{step_id}: CREATE {storage_kind} [{tier}] {physical_table} (for {model})"),
        PlanStep::AlterPhysicalTable {
            step_id,
            model,
            physical_table,
            alter_sql,
            ..
        } => format!("{step_id}: ALTER {model} ({physical_table}) :: {alter_sql}"),
        PlanStep::PrepareWapBranch {
            step_id,
            model,
            iceberg_table,
            branch,
            ..
        } => format!("{step_id}: PREPARE_WAP {model} ({iceberg_table} branch={branch})"),
        PlanStep::RunFullRefresh(s) => {
            format!(
                "{}: FULL_REFRESH {} -> {} ({})",
                s.step_id,
                s.model,
                s.physical_table,
                s.write_semantics.as_str()
            )
        }
        PlanStep::RunIntervalBatch(s) => {
            format!(
                "{}: INTERVAL_BATCH [{tier}] {model} [{start} .. {end}) -> {tbl} ({sem})",
                s.step_id,
                tier = s.tier,
                model = s.model,
                start = s.start_ts,
                end = s.end_ts,
                tbl = s.physical_table,
                sem = s.write_semantics.as_str()
            )
        }
        PlanStep::OffloadHotToCold {
            step_id,
            model,
            hot_table,
            cold_table,
            offload_after,
            ..
        } => format!(
            "{step_id}: OFFLOAD {model} ({hot_table} -> {cold_table}, after={})",
            offload_after.as_deref().unwrap_or("default")
        ),
        PlanStep::RefreshMaterializedView {
            step_id,
            model,
            mv_table,
            refresh_mode,
            ..
        } => format!("{step_id}: REFRESH_MV {model} ({mv_table}, mode={refresh_mode})"),
        PlanStep::RunAudit {
            step_id,
            model,
            audit_expr,
            ..
        } => format!("{step_id}: AUDIT {model} :: {audit_expr}"),
        PlanStep::LoadSeed {
            step_id,
            model,
            physical_table,
            row_count,
            ..
        } => format!("{step_id}: LOAD_SEED {model} -> {physical_table} ({row_count} row(s))"),
        PlanStep::PromoteEnvironment {
            step_id,
            env,
            binding_count,
            ..
        } => format!("{step_id}: PROMOTE env={env} ({binding_count} binding(s))"),
        PlanStep::EvictHotPartitions {
            step_id,
            model,
            hot_table,
            watermark_column,
            before_ts,
            ..
        } => format!(
            "{step_id}: EVICT_HOT {model} ({hot_table} WHERE {watermark_column} < '{before_ts}')"
        ),
    }
}

fn write_planned_model_json(m: &PlannedModel, out: &mut String) {
    out.push_str("    {\n");
    let _ = writeln!(out, "      \"name\": \"{}\",", json_escape(&m.name));
    let _ = writeln!(out, "      \"kind\": \"{}\",", json_escape(&m.kind));
    let _ = writeln!(
        out,
        "      \"write_semantics\": \"{}\",",
        m.write_semantics.as_str()
    );
    let _ = writeln!(
        out,
        "      \"snapshot_id\": \"{}\",",
        json_escape(&m.fingerprints.snapshot_id)
    );
    let _ = writeln!(
        out,
        "      \"data_hash\": \"{}\",",
        json_escape(&m.fingerprints.data_hash)
    );
    let _ = writeln!(
        out,
        "      \"physical_hash\": \"{}\",",
        json_escape(&m.fingerprints.physical_hash)
    );
    let _ = writeln!(
        out,
        "      \"meta_hash\": \"{}\",",
        json_escape(&m.fingerprints.meta_hash)
    );
    match &m.compute_group {
        Some(cg) => {
            let _ = writeln!(out, "      \"compute_group\": \"{}\",", json_escape(cg));
        }
        None => {
            out.push_str("      \"compute_group\": null,\n");
        }
    }
    if let Some(ref cat) = m.change_category {
        let _ = writeln!(out, "      \"change_category\": \"{}\",", json_escape(cat));
    }
    if let Some(ref pid) = m.parent_snapshot_id {
        let _ = writeln!(
            out,
            "      \"parent_snapshot_id\": \"{}\",",
            json_escape(pid)
        );
    }
    out.push_str("      \"physical_targets\": [");
    for (i, pt) in m.physical_targets.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        let _ = write!(
            out,
            "{{\"tier\": \"{}\", \"storage_kind\": \"{}\", \"table_fqn\": \"{}\"}}",
            json_escape(&pt.tier),
            json_escape(&pt.storage_kind),
            json_escape(&pt.table_fqn)
        );
    }
    out.push_str("],\n");
    let _ = writeln!(
        out,
        "      \"upstream_models\": {},",
        json_str_array(&m.upstream_models)
    );
    let _ = writeln!(
        out,
        "      \"external_sources\": {},",
        json_str_array(&m.external_sources)
    );
    out.push_str("      \"output_columns\": [");
    for (i, col) in m.output_columns.iter().enumerate() {
        if i > 0 {
            out.push_str(", ");
        }
        let ty = col
            .data_type
            .as_deref()
            .map(|t| format!("\"{}\"", json_escape(t)))
            .unwrap_or_else(|| "null".to_string());
        let _ = write!(
            out,
            "{{\"name\": \"{}\", \"data_type\": {ty}, \"nullable\": {}}}",
            json_escape(&col.name),
            col.nullable
        );
    }
    out.push_str("]\n    }");
}

fn write_step_json(step: &PlanStep, out: &mut String) {
    out.push_str("    {");
    match step {
        PlanStep::CreatePhysicalTable {
            step_id,
            model,
            tier,
            storage_kind,
            physical_table,
            depends_on,
        } => {
            let _ = write!(
                out,
                "\"step_id\": \"{}\", \"type\": \"CreatePhysicalTable\", \"model\": \"{}\", \"tier\": \"{}\", \"storage_kind\": \"{}\", \"physical_table\": \"{}\", \"depends_on\": {}",
                json_escape(step_id),
                json_escape(model),
                json_escape(tier),
                json_escape(storage_kind),
                json_escape(physical_table),
                json_str_array(depends_on)
            );
        }
        PlanStep::AlterPhysicalTable {
            step_id,
            model,
            physical_table,
            alter_sql,
            depends_on,
        } => {
            let _ = write!(
                out,
                "\"step_id\": \"{}\", \"type\": \"AlterPhysicalTable\", \"model\": \"{}\", \"physical_table\": \"{}\", \"alter_sql\": \"{}\", \"depends_on\": {}",
                json_escape(step_id),
                json_escape(model),
                json_escape(physical_table),
                json_escape(alter_sql),
                json_str_array(depends_on)
            );
        }
        PlanStep::PrepareWapBranch {
            step_id,
            model,
            iceberg_table,
            branch,
            depends_on,
        } => {
            let _ = write!(
                out,
                "\"step_id\": \"{}\", \"type\": \"PrepareWapBranch\", \"model\": \"{}\", \"iceberg_table\": \"{}\", \"branch\": \"{}\", \"depends_on\": {}",
                json_escape(step_id),
                json_escape(model),
                json_escape(iceberg_table),
                json_escape(branch),
                json_str_array(depends_on)
            );
        }
        PlanStep::RunFullRefresh(s) => {
            let _ = write!(
                out,
                "\"step_id\": \"{}\", \"type\": \"RunFullRefresh\", \"model\": \"{}\", \"physical_table\": \"{}\", \"write_semantics\": \"{}\", \"depends_on\": {}",
                json_escape(&s.step_id),
                json_escape(&s.model),
                json_escape(&s.physical_table),
                s.write_semantics.as_str(),
                json_str_array(&s.depends_on)
            );
        }
        PlanStep::RunIntervalBatch(s) => {
            let _ = write!(
                out,
                "\"step_id\": \"{}\", \"type\": \"RunIntervalBatch\", \"model\": \"{}\", \"tier\": \"{}\", \"physical_table\": \"{}\", \"write_semantics\": \"{}\", \"start_ts\": \"{}\", \"end_ts\": \"{}\", \"depends_on\": {}",
                json_escape(&s.step_id),
                json_escape(&s.model),
                json_escape(&s.tier),
                json_escape(&s.physical_table),
                s.write_semantics.as_str(),
                json_escape(&s.start_ts),
                json_escape(&s.end_ts),
                json_str_array(&s.depends_on)
            );
        }
        PlanStep::OffloadHotToCold {
            step_id,
            model,
            hot_table,
            cold_table,
            offload_after,
            depends_on,
        } => {
            let off = offload_after
                .as_deref()
                .map(|v| format!("\"{}\"", json_escape(v)))
                .unwrap_or_else(|| "null".to_string());
            let _ = write!(
                out,
                "\"step_id\": \"{}\", \"type\": \"OffloadHotToCold\", \"model\": \"{}\", \"hot_table\": \"{}\", \"cold_table\": \"{}\", \"offload_after\": {off}, \"depends_on\": {}",
                json_escape(step_id),
                json_escape(model),
                json_escape(hot_table),
                json_escape(cold_table),
                json_str_array(depends_on)
            );
        }
        PlanStep::RefreshMaterializedView {
            step_id,
            model,
            mv_table,
            refresh_mode,
            depends_on,
        } => {
            let _ = write!(
                out,
                "\"step_id\": \"{}\", \"type\": \"RefreshMaterializedView\", \"model\": \"{}\", \"mv_table\": \"{}\", \"refresh_mode\": \"{}\", \"depends_on\": {}",
                json_escape(step_id),
                json_escape(model),
                json_escape(mv_table),
                json_escape(refresh_mode),
                json_str_array(depends_on)
            );
        }
        PlanStep::RunAudit {
            step_id,
            model,
            audit_expr,
            depends_on,
        } => {
            let _ = write!(
                out,
                "\"step_id\": \"{}\", \"type\": \"RunAudit\", \"model\": \"{}\", \"audit_expr\": \"{}\", \"depends_on\": {}",
                json_escape(step_id),
                json_escape(model),
                json_escape(audit_expr),
                json_str_array(depends_on)
            );
        }
        PlanStep::LoadSeed {
            step_id,
            model,
            physical_table,
            seed_path,
            row_count,
            depends_on,
        } => {
            let _ = write!(
                out,
                "\"step_id\": \"{}\", \"type\": \"LoadSeed\", \"model\": \"{}\", \"physical_table\": \"{}\", \"seed_path\": \"{}\", \"row_count\": {row_count}, \"depends_on\": {}",
                json_escape(step_id),
                json_escape(model),
                json_escape(physical_table),
                json_escape(seed_path),
                json_str_array(depends_on)
            );
        }
        PlanStep::PromoteEnvironment {
            step_id,
            env,
            binding_count,
            depends_on,
        } => {
            let _ = write!(
                out,
                "\"step_id\": \"{}\", \"type\": \"PromoteEnvironment\", \"env\": \"{}\", \"binding_count\": {binding_count}, \"depends_on\": {}",
                json_escape(step_id),
                json_escape(env),
                json_str_array(depends_on)
            );
        }
        PlanStep::EvictHotPartitions {
            step_id,
            model,
            hot_table,
            watermark_column,
            before_ts,
            depends_on,
        } => {
            let _ = write!(
                out,
                "\"step_id\": \"{}\", \"type\": \"EvictHotPartitions\", \"model\": \"{}\", \"hot_table\": \"{}\", \"watermark_column\": \"{}\", \"before_ts\": \"{}\", \"depends_on\": {}",
                json_escape(step_id),
                json_escape(model),
                json_escape(hot_table),
                json_escape(watermark_column),
                json_escape(before_ts),
                json_str_array(depends_on)
            );
        }
    }
    out.push('}');
}

fn json_str_array(items: &[String]) -> String {
    let inner: Vec<String> = items
        .iter()
        .map(|s| format!("\"{}\"", json_escape(s)))
        .collect();
    format!("[{}]", inner.join(", "))
}

pub(crate) fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out
}
