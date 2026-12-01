//! `LocalExecutor`: full DAG execution, StateStore interval/snapshot recording,
//! pre-promotion audit gating, and pluggable virtual environment promotion.

use std::collections::BTreeMap;

use karst_adapter_doris::{
    DorisViewEnv, IcebergBranchWapEnv, SqlExecutor, VirtualEnvBinding, VirtualEnvStrategy,
};
use karst_core::{
    render_plan_sql, ExecutionPlan, LoadedModel, LoadedProject, PlanStep, PlannedModel,
};
use karst_state::{
    parse_utc_timestamp, EnvBindingRecord, PlanRecord, SnapshotRecord, StateStore, TimeInterval,
};
use karst_syntax::ast::StorageSpec;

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
        snap_by_model.insert(m.name.clone(), m.fingerprints.snapshot_id.clone());
    }

    let rendered = render_plan_sql(project, plan, &cfg.view_cutoff_ts);
    let mut sql_by_step: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for r in rendered {
        sql_by_step.entry(r.step_id).or_default().push(r.sql);
    }

    let loaded_by_fqn: BTreeMap<String, &LoadedModel> = project
        .models
        .iter()
        .map(|m| (m.canonical_name.display_fqn(), m))
        .collect();
    let planned_by_name: BTreeMap<&str, &PlannedModel> =
        plan.models.iter().map(|m| (m.name.as_str(), m)).collect();

    let mut step_logs = Vec::with_capacity(plan.steps.len());
    let mut halted = false;
    let mut new_env_epoch = None;
    let mut last_interval_by_model: BTreeMap<String, TimeInterval> = BTreeMap::new();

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
            | PlanStep::AlterPhysicalTable { model, .. }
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
                        last_interval_by_model.insert(s.model.clone(), iv);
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
                if let (Some(snap_id), Some(&iv)) =
                    (snap_by_model.get(model), last_interval_by_model.get(model))
                {
                    state
                        .record_intervals(snap_id, "cold", &[iv], &plan.plan_id, cfg.now_ts)
                        .map_err(|e| e.to_string())?;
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
                let candidate_tbl = planned_by_name
                    .get(model.as_str())
                    .and_then(|pm| pm.physical_targets.first())
                    .map_or(model.as_str(), |pt| pt.table_fqn.as_str());
                let comment = query_attribution_comment(
                    &plan.plan_id,
                    model,
                    &step_id,
                    cfg.temporal_workflow_id.as_deref(),
                );
                let outcome = run_audit(
                    sql_exec,
                    candidate_tbl,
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

                let mut vbindings = Vec::with_capacity(plan.models.len());
                let mut state_bindings = Vec::with_capacity(plan.models.len());

                for m in &plan.models {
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
                    });

                    state_bindings.push(EnvBindingRecord {
                        env_name: env.clone(),
                        model_name: m.name.clone(),
                        snapshot_id: m.fingerprints.snapshot_id.clone(),
                        virtual_ref: virtual_view_fqn,
                        view_cutoff_ts: if has_cold { cutoff_epoch } else { None },
                    });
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
