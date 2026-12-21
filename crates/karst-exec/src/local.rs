//! `LocalExecutor`: full DAG execution, StateStore interval/snapshot recording,
//! pre-promotion audit gating, and pluggable virtual environment promotion.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use karst_adapter_doris::{
    detect_doris_drift, detect_doris_drift_from_ddl, poll_alter_table_column, AlterJobState,
    AlterPollConfig, DorisViewEnv, DriftStatus, IcebergBranchWapEnv, SqlExecutor,
    VirtualEnvBinding, VirtualEnvStrategy,
};
use karst_catalog_gravitino::{parse_json, JsonValue};
use karst_core::{
    build_dry_run_plan_with_options, parse_batch_size_secs, render_plan_sql, ExecutionPlan,
    ExternalMacroEvaluator, LoadedModel, LoadedProject, MacroContext, PhysicalTarget, PlanOptions,
    PlanStep, PlannedModel,
};
use karst_semantics::{
    classify_model_diff_with_mode, parse_data_type, ChangeCategory, ColumnMeta, DataType,
    ModelSnapshotSummary, StorageTarget,
};
use karst_state::{
    compute_missing_batches, format_utc_timestamp, parse_utc_timestamp, EnvBindingRecord,
    IntervalSet, PlanRecord, SnapshotRecord, StateStore, TimeInterval,
};
use karst_syntax::ast::{
    DorisStorageSpec, HotTierSpec, ModelDef, ModelHeader, ModelKind, StorageSpec,
};
use karst_syntax::{normalize_file, parse_file, FileItem};

use crate::audit::run_audit;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvStrategyKind {
    DorisView,
    IcebergBranchWap { branch_prefix: String },
}

#[derive(Debug, Clone)]
pub struct ExecutionConfig {
    pub env_name: String,
    pub view_cutoff_ts: String,
    pub strategy: EnvStrategyKind,
    pub fail_fast_on_audit: bool,
    pub now_ts: i64,
    pub expires_at: Option<i64>,
    pub temporal_workflow_id: Option<String>,
    /// When true (used for `--select` subgraph runs), keep existing `environment_bindings`
    /// entries for models not included in this partial `ExecutionPlan`.
    pub preserve_unselected_bindings: bool,
    /// When `Some(...)`, wait for Doris `SHOW ALTER TABLE COLUMN` jobs triggered by schema changes
    /// (`ADD COLUMN`, `DROP COLUMN`, `MODIFY COLUMN`) before advancing to downstream steps.
    pub alter_poll: Option<AlterPollConfig>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepStatus {
    Succeeded,
    Failed,
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepExecutionLog {
    pub step_id: String,
    pub kind: String,
    pub model: String,
    pub status: StepStatus,
    pub statements_executed: Vec<String>,
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExecutionReport {
    pub plan_id: String,
    pub env_name: String,
    pub new_env_epoch: Option<i64>,
    pub steps: Vec<StepExecutionLog>,
    pub succeeded: bool,
}

/// Format query attribution comment carried by every executed statement.
#[must_use]
pub fn query_attribution_comment(
    plan_id: &str,
    model: &str,
    step_id: &str,
    workflow_id: Option<&str>,
) -> String {
    match workflow_id {
        Some(wf) => format!("/* karst: wf={wf} plan={plan_id} model={model} step={step_id} */"),
        None => format!("/* karst: plan={plan_id} model={model} step={step_id} */"),
    }
}

/// Execute `plan` sequentially against `sql_exec` and `state`.
/// If any `RunAudit` fails, execution stops before `PromoteEnvironment`, leaving the target
/// environment untouched.
pub fn execute_plan_locally(
    project: &LoadedProject,
    plan: &ExecutionPlan,
    sql_exec: &mut dyn SqlExecutor,
    state: &dyn StateStore,
    cfg: &ExecutionConfig,
) -> Result<ExecutionReport, String> {
    let expected_epoch = state
        .get_environment(&cfg.env_name)
        .map_err(|e| e.to_string())?
        .map_or(0, |e| e.env_epoch);

    state
        .record_plan(&PlanRecord {
            plan_id: plan.plan_id.clone(),
            env_name: cfg.env_name.clone(),
            base_env_epoch: expected_epoch,
            status: "running".to_string(),
            plan_json: plan.to_json(),
            catalog_snapshot_json: "{}".to_string(),
            temporal_workflow_id: cfg.temporal_workflow_id.clone(),
            created_at: cfg.now_ts,
            completed_at: None,
        })
        .map_err(|e| e.to_string())?;

    let loaded_by_fqn: BTreeMap<String, &LoadedModel> = project
        .models
        .iter()
        .map(|m| (m.canonical_name.display_fqn(), m))
        .collect();

    let mut snap_by_model: BTreeMap<String, String> = BTreeMap::new();
    for m in &plan.models {
        let storage_kind = m
            .physical_targets
            .first()
            .map_or("view", |p| p.storage_kind.as_str())
            .to_string();
        let targets_str = m
            .physical_targets
            .iter()
            .map(|p| format!("{}:{}:{}", p.tier, p.storage_kind, p.table_fqn))
            .collect::<Vec<_>>()
            .join(",");
        let schema_tsv = m
            .output_columns
            .iter()
            .map(|c| {
                format!(
                    "{}|{}|{}",
                    c.name,
                    c.data_type.as_deref().unwrap_or("STRING"),
                    c.nullable
                )
            })
            .collect::<Vec<_>>()
            .join("\n");

        state
            .put_snapshot(&SnapshotRecord {
                snapshot_id: m.fingerprints.snapshot_id.clone(),
                model_name: m.name.clone(),
                data_hash: m.fingerprints.data_hash.clone(),
                physical_hash: m.fingerprints.physical_hash.clone(),
                meta_hash: m.fingerprints.meta_hash.clone(),
                storage_kind,
                physical_targets_json: targets_str,
                schema_json: schema_tsv,
                upstream_ids_json: m.upstream_models.join(","),
                created_at: cfg.now_ts,
            })
            .map_err(|e| e.to_string())?;
        if let Some(lm) = loaded_by_fqn.get(&m.name).copied() {
            state
                .set_snapshot_storage_header(
                    &m.fingerprints.snapshot_id,
                    &serialize_model_storage_header(lm),
                )
                .map_err(|e| e.to_string())?;
        }
        snap_by_model.insert(m.name.clone(), m.fingerprints.snapshot_id.clone());
    }

    let rendered = render_plan_sql(project, plan, &cfg.view_cutoff_ts);
    let mut sql_by_step: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for r in rendered {
        sql_by_step.entry(r.step_id).or_default().push(r.sql);
    }

    let planned_by_name: BTreeMap<&str, &PlannedModel> =
        plan.models.iter().map(|m| (m.name.as_str(), m)).collect();

    let mut step_logs = Vec::with_capacity(plan.steps.len());
    let mut halted = false;
    let mut new_env_epoch = None;
    let mut hot_intervals_by_model: BTreeMap<String, Vec<TimeInterval>> = BTreeMap::new();

    for step in &plan.steps {
        let step_id = step.step_id().to_string();
        if halted {
            step_logs.push(StepExecutionLog {
                step_id,
                kind: step_kind_name(step).to_string(),
                model: step_model_name(step).to_string(),
                status: StepStatus::Skipped,
                statements_executed: Vec::new(),
                message: Some("skipped due to prior audit failure".to_string()),
            });
            continue;
        }

        match step {
            PlanStep::CreatePhysicalTable { model, .. }
            | PlanStep::PrepareWapBranch { model, .. }
            | PlanStep::RefreshMaterializedView { model, .. }
            | PlanStep::LoadSeed { model, .. } => {
                let stmts = sql_by_step.get(&step_id).cloned().unwrap_or_default();
                let comment = query_attribution_comment(
                    &plan.plan_id,
                    model,
                    &step_id,
                    cfg.temporal_workflow_id.as_deref(),
                );
                let mut executed = Vec::with_capacity(stmts.len());
                for s in stmts {
                    let attributed = format!("{comment}\n{s}");
                    sql_exec.execute(&attributed)?;
                    executed.push(attributed);
                }
                step_logs.push(StepExecutionLog {
                    step_id,
                    kind: step_kind_name(step).to_string(),
                    model: model.clone(),
                    status: StepStatus::Succeeded,
                    statements_executed: executed,
                    message: None,
                });
            }
            PlanStep::AlterPhysicalTable {
                model,
                physical_table,
                ..
            } => {
                let stmts = sql_by_step.get(&step_id).cloned().unwrap_or_default();
                let comment = query_attribution_comment(
                    &plan.plan_id,
                    model,
                    &step_id,
                    cfg.temporal_workflow_id.as_deref(),
                );
                let mut executed = Vec::with_capacity(stmts.len());
                let mut triggers_schema_job = false;
                for s in stmts {
                    let upper = s.to_ascii_uppercase();
                    if upper.contains("ADD COLUMN")
                        || upper.contains("DROP COLUMN")
                        || (upper.contains("MODIFY COLUMN") && !is_comment_only_modify_column(&s))
                    {
                        triggers_schema_job = true;
                    }
                    let attributed = format!("{comment}\n{s}");
                    sql_exec.execute(&attributed)?;
                    executed.push(attributed);
                }
                if triggers_schema_job {
                    if let Some(ref poll_cfg) = cfg.alter_poll {
                        match poll_alter_table_column(sql_exec, physical_table, poll_cfg)? {
                            AlterJobState::Finished => {}
                            AlterJobState::Cancelled(msg) => {
                                return Err(format!(
                                    "Doris ALTER TABLE COLUMN cancelled for `{physical_table}`: {msg}"
                                ));
                            }
                            other => {
                                return Err(format!(
                                    "unexpected Doris ALTER TABLE COLUMN state for `{physical_table}`: {other:?}"
                                ));
                            }
                        }
                    }
                }
                step_logs.push(StepExecutionLog {
                    step_id,
                    kind: "AlterPhysicalTable".to_string(),
                    model: model.clone(),
                    status: StepStatus::Succeeded,
                    statements_executed: executed,
                    message: None,
                });
            }
            PlanStep::RunFullRefresh(s) => {
                let stmts = sql_by_step.get(&step_id).cloned().unwrap_or_default();
                let comment = query_attribution_comment(
                    &plan.plan_id,
                    &s.model,
                    &step_id,
                    cfg.temporal_workflow_id.as_deref(),
                );
                let mut executed = Vec::with_capacity(stmts.len());
                for stmt in stmts {
                    let attributed = format!("{comment}\n{stmt}");
                    sql_exec.execute(&attributed)?;
                    executed.push(attributed);
                }
                step_logs.push(StepExecutionLog {
                    step_id,
                    kind: "RunFullRefresh".to_string(),
                    model: s.model.clone(),
                    status: StepStatus::Succeeded,
                    statements_executed: executed,
                    message: None,
                });
            }
            PlanStep::RunIntervalBatch(s) => {
                let stmts = sql_by_step.get(&step_id).cloned().unwrap_or_default();
                let comment = query_attribution_comment(
                    &plan.plan_id,
                    &s.model,
                    &step_id,
                    cfg.temporal_workflow_id.as_deref(),
                );
                let mut executed = Vec::with_capacity(stmts.len());
                for stmt in stmts {
                    let attributed = format!("{comment}\n{stmt}");
                    sql_exec.execute(&attributed)?;
                    executed.push(attributed);
                }
                if !s.start_ts.is_empty() && !s.end_ts.is_empty() {
                    let start_ep = parse_utc_timestamp(&s.start_ts).map_err(|e| e.to_string())?;
                    let end_ep = parse_utc_timestamp(&s.end_ts).map_err(|e| e.to_string())?;
                    if let Some(iv) = TimeInterval::new(start_ep, end_ep) {
                        if let Some(snap_id) = snap_by_model.get(&s.model) {
                            state
                                .record_intervals(
                                    snap_id,
                                    &s.tier,
                                    &[iv],
                                    &plan.plan_id,
                                    cfg.now_ts,
                                )
                                .map_err(|e| e.to_string())?;
                        }
                        if s.tier != "cold" {
                            hot_intervals_by_model
                                .entry(s.model.clone())
                                .or_default()
                                .push(iv);
                        }
                    }
                }
                step_logs.push(StepExecutionLog {
                    step_id,
                    kind: "RunIntervalBatch".to_string(),
                    model: s.model.clone(),
                    status: StepStatus::Succeeded,
                    statements_executed: executed,
                    message: None,
                });
            }
            PlanStep::OffloadHotToCold { model, .. } => {
                let stmts = sql_by_step.get(&step_id).cloned().unwrap_or_default();
                let comment = query_attribution_comment(
                    &plan.plan_id,
                    model,
                    &step_id,
                    cfg.temporal_workflow_id.as_deref(),
                );
                let mut executed = Vec::with_capacity(stmts.len());
                for stmt in stmts {
                    let attributed = format!("{comment}\n{stmt}");
                    sql_exec.execute(&attributed)?;
                    executed.push(attributed);
                }
                if let (Some(snap_id), Some(ivs)) =
                    (snap_by_model.get(model), hot_intervals_by_model.get(model))
                {
                    if !ivs.is_empty() {
                        state
                            .record_intervals(snap_id, "cold", ivs, &plan.plan_id, cfg.now_ts)
                            .map_err(|e| e.to_string())?;
                    }
                }
                step_logs.push(StepExecutionLog {
                    step_id,
                    kind: "OffloadHotToCold".to_string(),
                    model: model.clone(),
                    status: StepStatus::Succeeded,
                    statements_executed: executed,
                    message: None,
                });
            }
            PlanStep::RunAudit {
                model, audit_expr, ..
            } => {
                let first_target = planned_by_name
                    .get(model.as_str())
                    .and_then(|pm| pm.physical_targets.first());
                let base_tbl = first_target.map_or(model.as_str(), |pt| pt.table_fqn.as_str());
                let candidate_tbl = match (plan.wap_branch.as_deref(), first_target) {
                    (Some(branch), Some(pt)) if pt.storage_kind == "iceberg" => {
                        format!("{base_tbl}@branch({branch})")
                    }
                    _ => base_tbl.to_string(),
                };
                let comment = query_attribution_comment(
                    &plan.plan_id,
                    model,
                    &step_id,
                    cfg.temporal_workflow_id.as_deref(),
                );
                let outcome = run_audit(
                    sql_exec,
                    &candidate_tbl,
                    audit_expr,
                    &project.audits,
                    &comment,
                )?;
                if !outcome.passed {
                    step_logs.push(StepExecutionLog {
                        step_id,
                        kind: "RunAudit".to_string(),
                        model: model.clone(),
                        status: StepStatus::Failed,
                        statements_executed: vec![outcome.sql],
                        message: Some(format!(
                            "audit `{audit_expr}` failed with {} violating row(s)",
                            outcome.failing_rows
                        )),
                    });
                    if cfg.fail_fast_on_audit {
                        halted = true;
                    }
                } else {
                    step_logs.push(StepExecutionLog {
                        step_id,
                        kind: "RunAudit".to_string(),
                        model: model.clone(),
                        status: StepStatus::Succeeded,
                        statements_executed: vec![outcome.sql],
                        message: None,
                    });
                }
            }
            PlanStep::PromoteEnvironment { env, .. } => {
                let cutoff_epoch = if cfg.view_cutoff_ts.is_empty() {
                    None
                } else {
                    Some(parse_utc_timestamp(&cfg.view_cutoff_ts).map_err(|e| e.to_string())?)
                };

                let rollback_tag = match &cfg.strategy {
                    EnvStrategyKind::IcebergBranchWap { branch_prefix }
                        if env.eq_ignore_ascii_case("prod") =>
                    {
                        Some(format!("{branch_prefix}_prod_epoch_{}", expected_epoch + 1))
                    }
                    _ => None,
                };

                let mut vbindings = Vec::with_capacity(plan.models.len());
                let mut state_bindings = Vec::with_capacity(plan.models.len());

                for m in &plan.models {
                    if let Some(ref cat) = m.change_category {
                        state
                            .set_snapshot_change_meta(
                                &m.fingerprints.snapshot_id,
                                cat,
                                m.parent_snapshot_id.as_deref(),
                            )
                            .map_err(|e| e.to_string())?;
                    }
                    if let Some(ref parent_id) = m.parent_snapshot_id {
                        for tier in ["primary", "hot", "cold"] {
                            state
                                .carry_forward_intervals(
                                    parent_id,
                                    &m.fingerprints.snapshot_id,
                                    tier,
                                    &plan.plan_id,
                                    cfg.now_ts,
                                )
                                .map_err(|e| e.to_string())?;
                        }
                    }

                    let loaded = loaded_by_fqn.get(&m.name).copied();
                    let virtual_view_fqn = derive_virtual_view_name(env, loaded, &m.name);
                    let cols: Vec<String> =
                        m.output_columns.iter().map(|c| c.name.clone()).collect();
                    let primary_table_fqn = m
                        .physical_targets
                        .first()
                        .map_or_else(|| m.name.clone(), |p| p.table_fqn.clone());
                    let cold_table_fqn = m
                        .physical_targets
                        .iter()
                        .find(|p| p.tier == "cold")
                        .map(|p| p.table_fqn.clone());
                    let watermark_column = loaded.and_then(|lm| match &lm.def.header.storage {
                        Some(StorageSpec::HybridTiered(h)) => {
                            Some(h.watermark_column.value.clone())
                        }
                        _ => None,
                    });
                    let has_cold = cold_table_fqn.is_some();

                    vbindings.push(VirtualEnvBinding {
                        env_name: env.clone(),
                        model_name: m.name.clone(),
                        virtual_view_fqn: virtual_view_fqn.clone(),
                        primary_table_fqn,
                        cold_table_fqn,
                        watermark_column,
                        view_cutoff_ts: if has_cold {
                            Some(cfg.view_cutoff_ts.clone())
                        } else {
                            None
                        },
                        columns: cols,
                        rollback_tag: rollback_tag.clone(),
                    });

                    state_bindings.push(EnvBindingRecord {
                        env_name: env.clone(),
                        model_name: m.name.clone(),
                        snapshot_id: m.fingerprints.snapshot_id.clone(),
                        virtual_ref: virtual_view_fqn,
                        view_cutoff_ts: if has_cold { cutoff_epoch } else { None },
                    });
                }

                if cfg.preserve_unselected_bindings {
                    let prev_bindings = state
                        .get_environment_bindings(&cfg.env_name)
                        .map_err(|e| e.to_string())?;
                    for b in prev_bindings {
                        if !planned_by_name.contains_key(b.model_name.as_str()) {
                            state_bindings.push(b);
                        }
                    }
                }

                let executed = match &cfg.strategy {
                    EnvStrategyKind::DorisView => DorisViewEnv.promote(sql_exec, &vbindings)?,
                    EnvStrategyKind::IcebergBranchWap { branch_prefix } => IcebergBranchWapEnv {
                        branch_prefix: branch_prefix.clone(),
                    }
                    .promote(sql_exec, &vbindings)?,
                };

                let epoch = state
                    .promote_environment(
                        &cfg.env_name,
                        expected_epoch,
                        &plan.plan_id,
                        &state_bindings,
                        cfg.expires_at,
                        cfg.now_ts,
                    )
                    .map_err(|e| e.to_string())?;
                new_env_epoch = Some(epoch);

                step_logs.push(StepExecutionLog {
                    step_id,
                    kind: "PromoteEnvironment".to_string(),
                    model: env.clone(),
                    status: StepStatus::Succeeded,
                    statements_executed: executed,
                    message: Some(format!("promoted env_epoch={epoch}")),
                });
            }
            PlanStep::EvictHotPartitions {
                model, before_ts, ..
            } => {
                let before_epoch = parse_utc_timestamp(before_ts).map_err(|e| e.to_string())?;
                state
                    .can_evict_hot_partitions(&cfg.env_name, model, before_epoch)
                    .map_err(|e| e.to_string())?;

                let stmts = sql_by_step.get(&step_id).cloned().unwrap_or_default();
                let comment = query_attribution_comment(
                    &plan.plan_id,
                    model,
                    &step_id,
                    cfg.temporal_workflow_id.as_deref(),
                );
                let mut executed = Vec::with_capacity(stmts.len());
                for stmt in stmts {
                    let attributed = format!("{comment}\n{stmt}");
                    sql_exec.execute(&attributed)?;
                    executed.push(attributed);
                }
                step_logs.push(StepExecutionLog {
                    step_id,
                    kind: "EvictHotPartitions".to_string(),
                    model: model.clone(),
                    status: StepStatus::Succeeded,
                    statements_executed: executed,
                    message: None,
                });
            }
        }
    }

    let succeeded = !halted && step_logs.iter().all(|s| s.status != StepStatus::Failed);
    if !succeeded {
        let _ = state.record_plan(&PlanRecord {
            plan_id: plan.plan_id.clone(),
            env_name: cfg.env_name.clone(),
            base_env_epoch: expected_epoch,
            status: "failed".to_string(),
            plan_json: plan.to_json(),
            catalog_snapshot_json: "{}".to_string(),
            temporal_workflow_id: cfg.temporal_workflow_id.clone(),
            created_at: cfg.now_ts,
            completed_at: Some(cfg.now_ts),
        });
    }

    Ok(ExecutionReport {
        plan_id: plan.plan_id.clone(),
        env_name: cfg.env_name.clone(),
        new_env_epoch,
        steps: step_logs,
        succeeded,
    })
}

/// Inspect `StateStore` bindings (`view_cutoff_ts`) and recorded `intervals` for `env_name`,
/// populating `opts.view_cutoffs` and `opts.interval_batches` per incremental model according
/// to each model's `batch_size`, `lookback`, and whether `--restate` was requested.
pub fn populate_state_plan_options(
    project: &LoadedProject,
    env_name: &str,
    ctx: &MacroContext,
    plugin_eval: Option<&dyn ExternalMacroEvaluator>,
    store: &dyn StateStore,
    restate: bool,
    opts: &mut PlanOptions,
) -> Result<(), String> {
    let bindings = store
        .get_environment_bindings(env_name)
        .map_err(|e| e.to_string())?;
    let mut binding_by_model: BTreeMap<String, EnvBindingRecord> = BTreeMap::new();
    for b in bindings {
        if let Some(cutoff) = b.view_cutoff_ts {
            opts.view_cutoffs
                .entry(b.model_name.clone())
                .or_insert_with(|| format_utc_timestamp(cutoff));
        }
        binding_by_model.insert(b.model_name.clone(), b);
    }

    let baseline = build_dry_run_plan_with_options(
        project,
        env_name,
        ctx,
        plugin_eval,
        &PlanOptions::default(),
    )
    .map_err(|errs| errs.join("; "))?;

    let model_by_fqn: BTreeMap<String, &LoadedModel> = project
        .models
        .iter()
        .map(|m| (m.canonical_name.display_fqn(), m))
        .collect();

    let mut forward_or_non_breaking_models: BTreeSet<String> = BTreeSet::new();
    for pm in &baseline.models {
        let Some(lm) = model_by_fqn.get(&pm.name).copied() else {
            continue;
        };
        let Some(prev_binding) = binding_by_model.get(&pm.name) else {
            continue;
        };
        let Some(prev_snap) = store
            .get_snapshot(&prev_binding.snapshot_id)
            .map_err(|e| e.to_string())?
        else {
            continue;
        };

        let stored_storage = store
            .get_snapshot_storage_header(&prev_snap.snapshot_id)
            .map_err(|e| e.to_string())?
            .and_then(|sql| parse_storage_header_sql(&sql));
        let old_storage = if stored_storage.is_some() {
            stored_storage
        } else if prev_snap.physical_hash == pm.fingerprints.physical_hash {
            lm.def.header.storage.clone()
        } else {
            None
        };

        let old_summary = ModelSnapshotSummary {
            data_hash: prev_snap.data_hash.clone(),
            physical_hash: prev_snap.physical_hash.clone(),
            meta_hash: prev_snap.meta_hash.clone(),
            storage: old_storage,
            columns: parse_schema_tsv(&prev_snap.schema_json),
        };
        let new_summary = ModelSnapshotSummary {
            data_hash: pm.fingerprints.data_hash.clone(),
            physical_hash: pm.fingerprints.physical_hash.clone(),
            meta_hash: pm.fingerprints.meta_hash.clone(),
            storage: lm.def.header.storage.clone(),
            columns: planned_cols_to_meta(pm),
        };

        let any_upstream_non_breaking = pm
            .upstream_models
            .iter()
            .any(|u| forward_or_non_breaking_models.contains(u));
        let effective_forward_only =
            opts.forward_only || lm.def.header.is_forward_only() || any_upstream_non_breaking;
        let target = match &lm.def.header.storage {
            Some(StorageSpec::Iceberg(_)) => StorageTarget::Iceberg { format_version: 2 },
            Some(StorageSpec::HybridTiered(_)) => StorageTarget::HybridTiered {
                iceberg_format_version: 2,
            },
            _ => StorageTarget::DorisInternal,
        };

        let diff = classify_model_diff_with_mode(
            &old_summary,
            &new_summary,
            target,
            effective_forward_only,
        )
        .map_err(|e| format!("model `{}`: {e}", pm.name))?;

        opts.change_categories
            .insert(pm.name.clone(), diff.category.as_str().to_string());

        if matches!(
            diff.category,
            ChangeCategory::ForwardOnly
                | ChangeCategory::NonBreakingForward
                | ChangeCategory::OnlineAlter
                | ChangeCategory::MetadataOnly
                | ChangeCategory::NoChange
        ) {
            forward_or_non_breaking_models.insert(pm.name.clone());
            let prev_targets = parse_physical_targets(&prev_snap.physical_targets_json);
            if !prev_targets.is_empty() {
                if !diff.added_columns.is_empty() && !opts.online_alters.contains_key(&pm.name) {
                    let target_tbl = &prev_targets[0].table_fqn;
                    let alter_stmts: Vec<String> = diff
                        .added_columns
                        .iter()
                        .map(|col_name| {
                            let dtype = pm
                                .output_columns
                                .iter()
                                .find(|c| c.name.eq_ignore_ascii_case(col_name))
                                .and_then(|c| c.data_type.as_deref())
                                .unwrap_or("STRING");
                            format!("ALTER TABLE {target_tbl} ADD COLUMN {col_name} {dtype} NULL;")
                        })
                        .collect();
                    if !alter_stmts.is_empty() {
                        opts.online_alters.insert(pm.name.clone(), alter_stmts);
                    }
                }
                if !opts.physical_table_overrides.contains_key(&pm.name) {
                    opts.physical_table_overrides
                        .insert(pm.name.clone(), prev_targets);
                }
            }
            if !restate && prev_snap.snapshot_id != pm.fingerprints.snapshot_id {
                opts.parent_snapshot_ids
                    .entry(pm.name.clone())
                    .or_insert_with(|| prev_snap.snapshot_id.clone());
            }
        }
    }

    if ctx.start_ts.is_empty() || ctx.end_ts.is_empty() {
        return Ok(());
    }
    let raw_start_ep = parse_utc_timestamp(&ctx.start_ts).map_err(|e| e.to_string())?;
    let start_ep = match opts.effective_from.as_deref() {
        Some(ef) if !ef.is_empty() => {
            let ef_ep = parse_utc_timestamp(ef).map_err(|e| e.to_string())?;
            raw_start_ep.max(ef_ep)
        }
        _ => raw_start_ep,
    };
    let end_ep = parse_utc_timestamp(&ctx.end_ts).map_err(|e| e.to_string())?;
    let target = TimeInterval::new(start_ep, end_ep);

    for pm in &baseline.models {
        if opts.interval_batches.contains_key(&pm.name) {
            continue;
        }
        let Some(lm) = model_by_fqn.get(&pm.name).copied() else {
            continue;
        };
        let ModelKind::IncrementalByTimeRange {
            batch_size,
            lookback,
            ..
        } = &lm.def.header.kind
        else {
            continue;
        };

        let Some(target) = target else {
            opts.interval_batches.insert(pm.name.clone(), Vec::new());
            continue;
        };

        let batch_secs = batch_size
            .as_deref()
            .and_then(parse_batch_size_secs)
            .unwrap_or_else(|| target.duration_secs());
        let lookback_batches = lookback.unwrap_or(0);

        let filled = if restate {
            IntervalSet::default()
        } else {
            let mut set = if matches!(lm.def.header.storage, Some(StorageSpec::HybridTiered(_))) {
                let hot = store
                    .get_intervals(&pm.fingerprints.snapshot_id, "hot")
                    .map_err(|e| e.to_string())?;
                let cold = store
                    .get_intervals(&pm.fingerprints.snapshot_id, "cold")
                    .map_err(|e| e.to_string())?;
                hot.union(&cold)
            } else {
                store
                    .get_intervals(&pm.fingerprints.snapshot_id, "primary")
                    .map_err(|e| e.to_string())?
            };
            if let Some(parent_id) = opts.parent_snapshot_ids.get(&pm.name) {
                let parent_set =
                    if matches!(lm.def.header.storage, Some(StorageSpec::HybridTiered(_))) {
                        let hot = store
                            .get_intervals(parent_id, "hot")
                            .map_err(|e| e.to_string())?;
                        let cold = store
                            .get_intervals(parent_id, "cold")
                            .map_err(|e| e.to_string())?;
                        hot.union(&cold)
                    } else {
                        store
                            .get_intervals(parent_id, "primary")
                            .map_err(|e| e.to_string())?
                    };
                set = set.union(&parent_set);
            }
            set
        };

        let mut batches =
            compute_missing_batches(target, &filled, &[], batch_secs, lookback_batches, true);
        if !env_name.eq_ignore_ascii_case("prod") {
            if let Some(limit) = opts.dev_preview_intervals {
                if limit == 0 {
                    batches.clear();
                } else if batches.len() > limit {
                    batches.drain(..batches.len() - limit);
                }
            }
        }
        let windows: Vec<(String, String)> = batches
            .into_iter()
            .map(|iv| {
                (
                    format_utc_timestamp(iv.start_ts),
                    format_utc_timestamp(iv.end_ts),
                )
            })
            .collect();
        opts.interval_batches.insert(pm.name.clone(), windows);
    }

    Ok(())
}

fn serialize_model_storage_header(model: &LoadedModel) -> String {
    let phys_model = ModelDef {
        header: ModelHeader {
            name: model.def.header.name.clone(),
            kind: model.def.header.kind.clone(),
            storage: model.def.header.storage.clone(),
            grain: Vec::new(),
            audits: Vec::new(),
            session: Vec::new(),
            raw_props: Vec::new(),
            span: model.def.header.span,
        },
        query: None,
        span: model.def.span,
    };
    normalize_file(&[FileItem::Model(Box::new(phys_model))])
}

fn parse_storage_header_sql(sql: &str) -> Option<StorageSpec> {
    let parsed = parse_file(sql);
    parsed.value.into_iter().find_map(|item| match item {
        FileItem::Model(m) => m.header.storage,
        _ => None,
    })
}

fn parse_schema_tsv(schema_json: &str) -> Vec<ColumnMeta> {
    schema_json
        .lines()
        .filter(|line| !line.trim().is_empty())
        .filter_map(|line| {
            let mut parts = line.splitn(3, '|');
            let name = parts.next()?.trim();
            if name.is_empty() {
                return None;
            }
            let dtype = parts.next().unwrap_or("STRING");
            let nullable = parts
                .next()
                .is_none_or(|s| s.trim().eq_ignore_ascii_case("true"));
            Some(ColumnMeta {
                name: name.to_string(),
                data_type: parse_data_type(dtype).unwrap_or(DataType::String),
                nullable,
                comment: None,
                field_id: None,
            })
        })
        .collect()
}

fn parse_physical_targets(targets_str: &str) -> Vec<PhysicalTarget> {
    targets_str
        .split(',')
        .filter(|entry| !entry.trim().is_empty())
        .filter_map(|entry| {
            let mut parts = entry.trim().splitn(3, ':');
            let tier = parts.next()?.to_string();
            let storage_kind = parts.next()?.to_string();
            let table_fqn = parts.next()?.to_string();
            Some(PhysicalTarget {
                tier,
                storage_kind,
                table_fqn,
            })
        })
        .collect()
}

fn doris_spec_for_model(m: &LoadedModel) -> Option<&DorisStorageSpec> {
    match &m.def.header.storage {
        Some(StorageSpec::Doris(d)) => Some(d),
        Some(StorageSpec::HybridTiered(hyb)) => match &hyb.hot {
            HotTierSpec::Managed(d) => Some(d),
            HotTierSpec::External { .. } => None,
        },
        _ => None,
    }
}

fn planned_cols_to_meta(pm: &PlannedModel) -> Vec<ColumnMeta> {
    pm.output_columns
        .iter()
        .map(|c| ColumnMeta {
            name: c.name.clone(),
            data_type: c
                .data_type
                .as_deref()
                .and_then(parse_data_type)
                .unwrap_or(DataType::String),
            nullable: c.nullable,
            comment: None,
            field_id: None,
        })
        .collect()
}

/// Inspect offline `SHOW CREATE TABLE` DDL snapshots under `ddl_dir` (`<fqn>.sql` or `<table>.sql`),
/// populating `opts.online_alters` with online-alterable statements and returning warnings for
/// models requiring an immutable rebuild.
pub fn populate_online_alters_from_ddl_dir(
    project: &LoadedProject,
    baseline: &ExecutionPlan,
    ddl_dir: &Path,
    opts: &mut PlanOptions,
) -> Result<Vec<String>, String> {
    let model_by_fqn: BTreeMap<String, &LoadedModel> = project
        .models
        .iter()
        .map(|m| (m.canonical_name.display_fqn(), m))
        .collect();
    let mut rebuild_warnings = Vec::new();

    for pm in &baseline.models {
        let Some(lm) = model_by_fqn.get(&pm.name).copied() else {
            continue;
        };
        let Some(doris_spec) = doris_spec_for_model(lm) else {
            continue;
        };

        let fqn_path = ddl_dir.join(format!("{}.sql", pm.name));
        let short_path = ddl_dir.join(format!("{}.sql", lm.canonical_name.table));
        let ddl_path = if fqn_path.exists() {
            fqn_path
        } else if short_path.exists() {
            short_path
        } else {
            continue;
        };

        let live_ddl = std::fs::read_to_string(&ddl_path)
            .map_err(|e| format!("failed reading `{}`: {e}", ddl_path.display()))?;
        let rendered_ddl =
            karst_syntax::interpolate_template_vars(&live_ddl, &project.effective_vars);
        let target_table = pm
            .physical_targets
            .first()
            .map_or(pm.name.as_str(), |t| t.table_fqn.as_str());
        let cols = planned_cols_to_meta(pm);
        let report = detect_doris_drift_from_ddl(target_table, doris_spec, &cols, &rendered_ddl)?;
        match report.status {
            DriftStatus::NoDrift => {}
            DriftStatus::OnlineAlter(stmts) => {
                opts.online_alters.insert(pm.name.clone(), stmts);
            }
            DriftStatus::ImmutableRebuild(reasons) => {
                rebuild_warnings.push(format!(
                    "{}: immutable rebuild required ({})",
                    pm.name,
                    reasons.join("; ")
                ));
            }
        }
    }

    Ok(rebuild_warnings)
}

/// Query live Doris FE via `SHOW CREATE TABLE` for each Doris-backed model in `baseline`,
/// populating `opts.online_alters` for existing tables that have online-alterable drift.
pub fn populate_online_alters_live(
    project: &LoadedProject,
    baseline: &ExecutionPlan,
    sql_exec: &mut dyn SqlExecutor,
    opts: &mut PlanOptions,
) -> Result<Vec<String>, String> {
    let model_by_fqn: BTreeMap<String, &LoadedModel> = project
        .models
        .iter()
        .map(|m| (m.canonical_name.display_fqn(), m))
        .collect();
    let mut rebuild_warnings = Vec::new();

    for pm in &baseline.models {
        let Some(lm) = model_by_fqn.get(&pm.name).copied() else {
            continue;
        };
        let Some(doris_spec) = doris_spec_for_model(lm) else {
            continue;
        };
        let target_table = pm
            .physical_targets
            .first()
            .map_or(pm.name.as_str(), |t| t.table_fqn.as_str());
        let cols = planned_cols_to_meta(pm);
        let Ok(report) = detect_doris_drift(sql_exec, target_table, doris_spec, &cols) else {
            continue;
        };
        match report.status {
            DriftStatus::NoDrift => {}
            DriftStatus::OnlineAlter(stmts) => {
                opts.online_alters.insert(pm.name.clone(), stmts);
            }
            DriftStatus::ImmutableRebuild(reasons) => {
                rebuild_warnings.push(format!(
                    "{}: immutable rebuild required ({})",
                    pm.name,
                    reasons.join("; ")
                ));
            }
        }
    }

    Ok(rebuild_warnings)
}

#[derive(Debug, Clone)]
pub struct RollbackConfig {
    pub env_name: String,
    pub target_plan_id: Option<String>,
    pub strategy: EnvStrategyKind,
    pub now_ts: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollbackReport {
    pub env_name: String,
    pub from_plan_id: Option<String>,
    pub to_plan_id: String,
    pub rollback_plan_id: String,
    pub new_env_epoch: i64,
    pub bindings_restored: usize,
    pub statements_executed: Vec<String>,
}

/// Instant, zero-compute rollback of `env_name` to a previously applied `PlanRecord`.
/// Re-points virtual views (or Iceberg branches) to the frozen physical table snapshots
/// recorded in `target_plan.plan_json` and atomically advances `env_epoch`.
pub fn rollback_environment(
    sql_exec: &mut dyn SqlExecutor,
    state: &dyn StateStore,
    cfg: &RollbackConfig,
) -> Result<RollbackReport, String> {
    let env = state
        .get_environment(&cfg.env_name)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("environment `{}` has not been initialized", cfg.env_name))?;

    let target_plan = match &cfg.target_plan_id {
        Some(id) => {
            let p = state
                .get_plan(id)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("plan `{id}` not found in state store"))?;
            if p.env_name != cfg.env_name {
                return Err(format!(
                    "plan `{id}` belongs to environment `{}`, expected `{}`",
                    p.env_name, cfg.env_name
                ));
            }
            if p.status != "applied" {
                return Err(format!(
                    "cannot rollback to plan `{id}` with status `{}` (expected `applied`)",
                    p.status
                ));
            }
            p
        }
        None => {
            let history = state
                .list_plans(&cfg.env_name, 50)
                .map_err(|e| e.to_string())?;
            history
                .into_iter()
                .find(|p| {
                    p.status == "applied"
                        && Some(p.plan_id.as_str()) != env.active_plan_id.as_deref()
                })
                .ok_or_else(|| {
                    format!(
                        "no previous applied plan found for environment `{}`",
                        cfg.env_name
                    )
                })?
        }
    };

    let existing_bindings: BTreeMap<String, EnvBindingRecord> = state
        .get_environment_bindings(&cfg.env_name)
        .map_err(|e| e.to_string())?
        .into_iter()
        .map(|b| (b.model_name.clone(), b))
        .collect();

    let plan_root = parse_json(&target_plan.plan_json)
        .map_err(|e| format!("corrupt plan_json for `{}`: {e}", target_plan.plan_id))?;

    let mut watermark_by_model: BTreeMap<String, String> = BTreeMap::new();
    if let Some(steps) = plan_root.get("steps").and_then(JsonValue::as_array) {
        for s in steps {
            if let (Some(m), Some(wm)) = (
                s.get("model").and_then(JsonValue::as_str),
                s.get("watermark_column").and_then(JsonValue::as_str),
            ) {
                watermark_by_model.insert(m.to_string(), wm.to_string());
            }
        }
    }

    let models = plan_root
        .get("models")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| format!("plan `{}` is missing `models` array", target_plan.plan_id))?;

    let mut vbindings = Vec::with_capacity(models.len());
    let mut state_bindings = Vec::with_capacity(models.len());

    for m in models {
        let model_name = m
            .get("name")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| "planned model entry missing `name`".to_string())?
            .to_string();
        let snapshot_id = m
            .get("snapshot_id")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| format!("model `{model_name}` missing `snapshot_id`"))?
            .to_string();

        if state
            .get_snapshot(&snapshot_id)
            .map_err(|e| e.to_string())?
            .is_none()
        {
            return Err(format!(
                "cannot rollback `{model_name}`: snapshot `{snapshot_id}` is missing or was purged by GC"
            ));
        }

        let targets = m
            .get("physical_targets")
            .and_then(JsonValue::as_array)
            .unwrap_or(&[]);
        let primary_table_fqn = targets
            .first()
            .and_then(|t| t.get("table_fqn"))
            .and_then(JsonValue::as_str)
            .unwrap_or(&model_name)
            .to_string();
        let cold_table_fqn = targets
            .iter()
            .find(|t| t.get("tier").and_then(JsonValue::as_str) == Some("cold"))
            .and_then(|t| t.get("table_fqn"))
            .and_then(JsonValue::as_str)
            .map(str::to_string);

        let cols: Vec<String> = m
            .get("output_columns")
            .and_then(JsonValue::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|c| {
                        c.get("name")
                            .and_then(JsonValue::as_str)
                            .map(str::to_string)
                    })
                    .collect()
            })
            .unwrap_or_default();

        let prev_binding = existing_bindings.get(&model_name);
        let virtual_view_fqn = prev_binding.map_or_else(
            || derive_virtual_view_name_from_fqn(&cfg.env_name, &model_name),
            |b| b.virtual_ref.clone(),
        );
        let cutoff_epoch = if cold_table_fqn.is_some() {
            prev_binding.and_then(|b| b.view_cutoff_ts)
        } else {
            None
        };
        let cutoff_str = cutoff_epoch.map(format_utc_timestamp);

        vbindings.push(VirtualEnvBinding {
            env_name: cfg.env_name.clone(),
            model_name: model_name.clone(),
            virtual_view_fqn: virtual_view_fqn.clone(),
            primary_table_fqn,
            cold_table_fqn,
            watermark_column: watermark_by_model.get(&model_name).cloned(),
            view_cutoff_ts: cutoff_str,
            columns: cols,
            rollback_tag: None,
        });

        state_bindings.push(EnvBindingRecord {
            env_name: cfg.env_name.clone(),
            model_name,
            snapshot_id,
            virtual_ref: virtual_view_fqn,
            view_cutoff_ts: cutoff_epoch,
        });
    }

    let statements_executed = match &cfg.strategy {
        EnvStrategyKind::DorisView => DorisViewEnv.promote(sql_exec, &vbindings)?,
        EnvStrategyKind::IcebergBranchWap { branch_prefix } => IcebergBranchWapEnv {
            branch_prefix: branch_prefix.clone(),
        }
        .promote(sql_exec, &vbindings)?,
    };

    let rollback_plan_id = format!("rollback_{}_e{}", target_plan.plan_id, env.env_epoch + 1);
    state
        .record_plan(&PlanRecord {
            plan_id: rollback_plan_id.clone(),
            env_name: cfg.env_name.clone(),
            base_env_epoch: env.env_epoch,
            status: "running".to_string(),
            plan_json: target_plan.plan_json,
            catalog_snapshot_json: target_plan.catalog_snapshot_json,
            temporal_workflow_id: None,
            created_at: cfg.now_ts,
            completed_at: None,
        })
        .map_err(|e| e.to_string())?;

    let new_env_epoch = state
        .promote_environment(
            &cfg.env_name,
            env.env_epoch,
            &rollback_plan_id,
            &state_bindings,
            env.expires_at,
            cfg.now_ts,
        )
        .map_err(|e| e.to_string())?;

    Ok(RollbackReport {
        env_name: cfg.env_name.clone(),
        from_plan_id: env.active_plan_id,
        to_plan_id: target_plan.plan_id,
        rollback_plan_id,
        new_env_epoch,
        bindings_restored: state_bindings.len(),
        statements_executed,
    })
}

pub(crate) fn derive_virtual_view_name_from_fqn(env: &str, model_fqn: &str) -> String {
    let parts: Vec<&str> = model_fqn.split('.').collect();
    match parts.as_slice() {
        [_, cat, sch, tbl] | [cat, sch, tbl] => format!("{cat}.{env}_{sch}.{tbl}"),
        [sch, tbl] => format!("{env}_{sch}.{tbl}"),
        _ => format!("{env}.{model_fqn}"),
    }
}

fn derive_virtual_view_name(env: &str, loaded: Option<&LoadedModel>, fallback: &str) -> String {
    if let Some(lm) = loaded {
        let c = &lm.canonical_name;
        let sch = c.schema.as_deref().unwrap_or("default");
        return match &c.catalog {
            Some(cat) => format!("{cat}.{env}_{sch}.{}", c.table),
            None => format!("{env}_{sch}.{}", c.table),
        };
    }
    format!("{env}.{fallback}")
}

const fn step_kind_name(step: &PlanStep) -> &'static str {
    match step {
        PlanStep::CreatePhysicalTable { .. } => "CreatePhysicalTable",
        PlanStep::AlterPhysicalTable { .. } => "AlterPhysicalTable",
        PlanStep::PrepareWapBranch { .. } => "PrepareWapBranch",
        PlanStep::RunFullRefresh(_) => "RunFullRefresh",
        PlanStep::RunIntervalBatch(_) => "RunIntervalBatch",
        PlanStep::OffloadHotToCold { .. } => "OffloadHotToCold",
        PlanStep::RefreshMaterializedView { .. } => "RefreshMaterializedView",
        PlanStep::RunAudit { .. } => "RunAudit",
        PlanStep::LoadSeed { .. } => "LoadSeed",
        PlanStep::PromoteEnvironment { .. } => "PromoteEnvironment",
        PlanStep::EvictHotPartitions { .. } => "EvictHotPartitions",
    }
}

fn step_model_name(step: &PlanStep) -> &str {
    match step {
        PlanStep::CreatePhysicalTable { model, .. }
        | PlanStep::AlterPhysicalTable { model, .. }
        | PlanStep::PrepareWapBranch { model, .. }
        | PlanStep::OffloadHotToCold { model, .. }
        | PlanStep::RefreshMaterializedView { model, .. }
        | PlanStep::RunAudit { model, .. }
        | PlanStep::LoadSeed { model, .. }
        | PlanStep::EvictHotPartitions { model, .. } => model,
        PlanStep::RunFullRefresh(s) => &s.model,
        PlanStep::RunIntervalBatch(s) => &s.model,
        PlanStep::PromoteEnvironment { env, .. } => env,
    }
}

fn is_comment_only_modify_column(sql: &str) -> bool {
    let upper = sql.to_ascii_uppercase();
    let Some(idx) = upper.find("MODIFY COLUMN") else {
        return false;
    };
    if sql[..idx].contains(',') {
        return false;
    }
    let rest = sql[idx + "MODIFY COLUMN".len()..].trim_start();
    let after_ident = if let Some(inner) = rest.strip_prefix('`') {
        let mut chars = inner.char_indices().peekable();
        let mut end = None;
        while let Some((i, ch)) = chars.next() {
            if ch == '`' {
                if chars.peek().is_some_and(|&(_, next)| next == '`') {
                    chars.next();
                    continue;
                }
                end = Some(i + 1);
                break;
            }
        }
        let Some(end) = end else {
            return false;
        };
        &inner[end..]
    } else {
        let end = rest
            .find(|c: char| c.is_ascii_whitespace())
            .unwrap_or(rest.len());
        if end == 0 {
            return false;
        }
        &rest[end..]
    };
    let after_ident = after_ident.trim_start();
    if after_ident
        .get(..7)
        .is_none_or(|kw| !kw.eq_ignore_ascii_case("COMMENT"))
    {
        return false;
    }
    let tail = &after_ident[7..];
    if !tail.starts_with(|c: char| c.is_ascii_whitespace()) {
        return false;
    }
    let lit = tail.trim_start();
    let mut chars = lit.char_indices().peekable();
    let Some((_, quote @ ('\'' | '"'))) = chars.next() else {
        return false;
    };
    while let Some((i, ch)) = chars.next() {
        if ch == '\\' {
            chars.next();
            continue;
        }
        if ch == quote {
            if chars.peek().is_some_and(|&(_, next)| next == quote) {
                chars.next();
                continue;
            }
            let after_lit = lit[i + quote.len_utf8()..].trim();
            return after_lit.is_empty() || after_lit == ";";
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::is_comment_only_modify_column;

    #[test]
    fn detects_comment_only_modify_column() {
        assert!(is_comment_only_modify_column(
            "ALTER TABLE db.t MODIFY COLUMN id COMMENT 'Primary key ID';"
        ));
        assert!(is_comment_only_modify_column(
            "ALTER TABLE db.t MODIFY COLUMN `nct_id` COMMENT \"e.g. \\\"NCT06123456\\\"\";"
        ));
        assert!(is_comment_only_modify_column(
            "alter table db.t modify column id comment ''"
        ));
        assert!(!is_comment_only_modify_column(
            "ALTER TABLE db.t MODIFY COLUMN id VARCHAR(64) COMMENT 'Primary key ID';"
        ));
        assert!(!is_comment_only_modify_column(
            "ALTER TABLE db.t MODIFY COLUMN id VARCHAR(64) NOT NULL;"
        ));
        assert!(!is_comment_only_modify_column(
            "ALTER TABLE db.t MODIFY COLUMN comment VARCHAR(64);"
        ));
        assert!(!is_comment_only_modify_column(
            "ALTER TABLE db.t MODIFY COLUMN id COMMENT 'pk', MODIFY COLUMN name VARCHAR(64);"
        ));
        assert!(!is_comment_only_modify_column(
            "ALTER TABLE db.t MODIFY x INT, MODIFY COLUMN id COMMENT 'pk';"
        ));
    }
}
