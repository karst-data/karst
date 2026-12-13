//! Temporal activity step contract (`karst exec-step`), zero-secret payload serialization,
//! compute-group task queue routing, retry-safety classification, and `KILL QUERY` cancellation.

use std::collections::BTreeMap;

use karst_adapter_doris::SqlExecutor;
use karst_catalog_gravitino::{parse_json, JsonValue};
use karst_core::{
    render_plan_sql, ExecutionPlan, LoadedProject, PlanStep, PlannedModel, WriteSemantics,
};
use karst_state::{
    parse_utc_timestamp, EnvBindingRecord, PlanRecord, SnapshotRecord, StateError, StateStore,
    TimeInterval,
};
use karst_syntax::ast::AuditDef;

use crate::audit::{compile_audit_sql, run_audit};
use crate::local::{derive_virtual_view_name_from_fqn, query_attribution_comment};

#[must_use]
pub fn task_queue_for_step(base_queue: &str, compute_group: Option<&str>) -> String {
    match compute_group {
        Some(cg) if !cg.trim().is_empty() => format!("{base_queue}-{}", cg.trim()),
        _ => base_queue.to_string(),
    }
}

#[must_use]
pub const fn is_retry_safe(write_semantics: WriteSemantics) -> bool {
    !matches!(write_semantics, WriteSemantics::AppendMerge)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemporalStepRequest {
    pub plan_id: String,
    pub workflow_id: String,
    pub env_name: String,
    pub expected_env_epoch: i64,
    pub step_id: String,
    pub step_kind: String,
    pub model: String,
    pub doris_profile: Option<String>,
    pub compute_group: Option<String>,
    pub concurrency_group: Option<String>,
    pub task_queue: String,
    pub depends_on: Vec<String>,
    pub write_semantics: String,
    pub retry_safe: bool,
    pub sql: String,
    pub physical_table: Option<String>,
    pub audit_expr: Option<String>,
    pub tier: Option<String>,
    pub start_ts: Option<String>,
    pub end_ts: Option<String>,
    pub snapshot_id: Option<String>,
    pub plan_json: Option<String>,
}

impl TemporalStepRequest {
    #[must_use]
    pub fn to_json(&self) -> String {
        let mut map = BTreeMap::new();
        map.insert(
            "plan_id".to_string(),
            JsonValue::String(self.plan_id.clone()),
        );
        map.insert(
            "workflow_id".to_string(),
            JsonValue::String(self.workflow_id.clone()),
        );
        map.insert(
            "env_name".to_string(),
            JsonValue::String(self.env_name.clone()),
        );
        map.insert(
            "expected_env_epoch".to_string(),
            JsonValue::Int(self.expected_env_epoch),
        );
        map.insert(
            "step_id".to_string(),
            JsonValue::String(self.step_id.clone()),
        );
        map.insert(
            "step_kind".to_string(),
            JsonValue::String(self.step_kind.clone()),
        );
        map.insert("model".to_string(), JsonValue::String(self.model.clone()));
        map.insert(
            "doris_profile".to_string(),
            opt_str_json(&self.doris_profile),
        );
        map.insert(
            "compute_group".to_string(),
            opt_str_json(&self.compute_group),
        );
        map.insert(
            "concurrency_group".to_string(),
            opt_str_json(&self.concurrency_group),
        );
        map.insert(
            "task_queue".to_string(),
            JsonValue::String(self.task_queue.clone()),
        );
        map.insert(
            "depends_on".to_string(),
            JsonValue::Array(
                self.depends_on
                    .iter()
                    .map(|d| JsonValue::String(d.clone()))
                    .collect(),
            ),
        );
        map.insert(
            "write_semantics".to_string(),
            JsonValue::String(self.write_semantics.clone()),
        );
        map.insert("retry_safe".to_string(), JsonValue::Bool(self.retry_safe));
        map.insert("sql".to_string(), JsonValue::String(self.sql.clone()));
        map.insert(
            "physical_table".to_string(),
            opt_str_json(&self.physical_table),
        );
        map.insert("audit_expr".to_string(), opt_str_json(&self.audit_expr));
        map.insert("tier".to_string(), opt_str_json(&self.tier));
        map.insert("start_ts".to_string(), opt_str_json(&self.start_ts));
        map.insert("end_ts".to_string(), opt_str_json(&self.end_ts));
        map.insert("snapshot_id".to_string(), opt_str_json(&self.snapshot_id));
        if let Some(ref pj) = self.plan_json {
            map.insert("plan_json".to_string(), JsonValue::String(pj.clone()));
        }
        JsonValue::Object(map).to_json_string()
    }

    pub fn from_json(raw: &str) -> Result<Self, String> {
        let json = parse_json(raw)?;
        let req_str = |k: &str| {
            json.get(k)
                .and_then(JsonValue::as_str)
                .map(str::to_string)
                .ok_or_else(|| format!("TemporalStepRequest missing string field `{k}`"))
        };
        let opt_str = |k: &str| json.get(k).and_then(JsonValue::as_str).map(str::to_string);

        let depends_on = json
            .get("depends_on")
            .and_then(JsonValue::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();

        Ok(Self {
            plan_id: req_str("plan_id")?,
            workflow_id: req_str("workflow_id")?,
            env_name: req_str("env_name")?,
            expected_env_epoch: json
                .get("expected_env_epoch")
                .and_then(JsonValue::as_i64)
                .unwrap_or(0),
            step_id: req_str("step_id")?,
            step_kind: req_str("step_kind")?,
            model: req_str("model")?,
            doris_profile: opt_str("doris_profile"),
            compute_group: opt_str("compute_group"),
            concurrency_group: opt_str("concurrency_group"),
            task_queue: req_str("task_queue")?,
            depends_on,
            write_semantics: req_str("write_semantics")?,
            retry_safe: json
                .get("retry_safe")
                .and_then(JsonValue::as_bool)
                .unwrap_or(true),
            sql: req_str("sql")?,
            physical_table: opt_str("physical_table"),
            audit_expr: opt_str("audit_expr"),
            tier: opt_str("tier"),
            start_ts: opt_str("start_ts"),
            end_ts: opt_str("end_ts"),
            snapshot_id: opt_str("snapshot_id"),
            plan_json: opt_str("plan_json"),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TemporalStepResponse {
    pub step_id: String,
    pub status: String,
    pub rows_affected: u64,
    pub connection_id: Option<u32>,
    pub task_queue: String,
    pub audit_passed: Option<bool>,
    pub error: Option<String>,
}

impl TemporalStepResponse {
    #[must_use]
    pub fn to_json(&self) -> String {
        let mut map = BTreeMap::new();
        map.insert(
            "step_id".to_string(),
            JsonValue::String(self.step_id.clone()),
        );
        map.insert("status".to_string(), JsonValue::String(self.status.clone()));
        map.insert(
            "rows_affected".to_string(),
            JsonValue::Int(i64::try_from(self.rows_affected).unwrap_or(i64::MAX)),
        );
        map.insert(
            "connection_id".to_string(),
            match self.connection_id {
                Some(id) => JsonValue::Int(i64::from(id)),
                None => JsonValue::Null,
            },
        );
        map.insert(
            "task_queue".to_string(),
            JsonValue::String(self.task_queue.clone()),
        );
        map.insert(
            "audit_passed".to_string(),
            match self.audit_passed {
                Some(b) => JsonValue::Bool(b),
                None => JsonValue::Null,
            },
        );
        map.insert("error".to_string(), opt_str_json(&self.error));
        JsonValue::Object(map).to_json_string()
    }
}

/// Convert `plan` into zero-secret, self-contained `TemporalStepRequest` payloads.
#[must_use]
pub fn extract_temporal_step_requests(
    project: &LoadedProject,
    plan: &ExecutionPlan,
    workflow_id: &str,
    expected_env_epoch: i64,
    view_cutoff_ts: &str,
    base_task_queue: &str,
    doris_profile: Option<&str>,
) -> Vec<TemporalStepRequest> {
    let rendered = render_plan_sql(project, plan, view_cutoff_ts);
    let mut sql_by_step: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for r in rendered {
        sql_by_step.entry(r.step_id).or_default().push(r.sql);
    }
    let planned_by_name: BTreeMap<&str, &PlannedModel> =
        plan.models.iter().map(|m| (m.name.as_str(), m)).collect();

    let mut out = Vec::with_capacity(plan.steps.len());
    for step in &plan.steps {
        let step_id = step.step_id().to_string();
        let depends_on = step.depends_on().to_vec();
        let sql = sql_by_step
            .get(&step_id)
            .map(|v| v.join("\n"))
            .unwrap_or_default();

        match step {
            PlanStep::CreatePhysicalTable {
                model,
                tier,
                physical_table,
                ..
            } => {
                let pm = planned_by_name.get(model.as_str()).copied();
                let cg = pm.and_then(|p| p.compute_group.clone());
                out.push(TemporalStepRequest {
                    plan_id: plan.plan_id.clone(),
                    workflow_id: workflow_id.to_string(),
                    env_name: plan.env.clone(),
                    expected_env_epoch,
                    step_id,
                    step_kind: "CreatePhysicalTable".to_string(),
                    model: model.clone(),
                    doris_profile: doris_profile.map(str::to_string),
                    compute_group: cg.clone(),
                    concurrency_group: cg.clone(),
                    task_queue: task_queue_for_step(base_task_queue, cg.as_deref()),
                    depends_on,
                    write_semantics: "ddl".to_string(),
                    retry_safe: true,
                    sql,
                    physical_table: Some(physical_table.clone()),
                    audit_expr: None,
                    tier: Some(tier.clone()),
                    start_ts: None,
                    end_ts: None,
                    snapshot_id: pm.map(|p| p.fingerprints.snapshot_id.clone()),
                    plan_json: None,
                });
            }
            PlanStep::AlterPhysicalTable {
                model,
                physical_table,
                ..
            } => {
                let pm = planned_by_name.get(model.as_str()).copied();
                let cg = pm.and_then(|p| p.compute_group.clone());
                out.push(TemporalStepRequest {
                    plan_id: plan.plan_id.clone(),
                    workflow_id: workflow_id.to_string(),
                    env_name: plan.env.clone(),
                    expected_env_epoch,
                    step_id,
                    step_kind: "AlterPhysicalTable".to_string(),
                    model: model.clone(),
                    doris_profile: doris_profile.map(str::to_string),
                    compute_group: cg.clone(),
                    concurrency_group: cg.clone(),
                    task_queue: task_queue_for_step(base_task_queue, cg.as_deref()),
                    depends_on,
                    write_semantics: "ddl".to_string(),
                    retry_safe: true,
                    sql,
                    physical_table: Some(physical_table.clone()),
                    audit_expr: None,
                    tier: Some("primary".to_string()),
                    start_ts: None,
                    end_ts: None,
                    snapshot_id: pm.map(|p| p.fingerprints.snapshot_id.clone()),
                    plan_json: None,
                });
            }
            PlanStep::PrepareWapBranch {
                model,
                iceberg_table,
                ..
            } => {
                let pm = planned_by_name.get(model.as_str()).copied();
                let cg = pm.and_then(|p| p.compute_group.clone());
                out.push(TemporalStepRequest {
                    plan_id: plan.plan_id.clone(),
                    workflow_id: workflow_id.to_string(),
                    env_name: plan.env.clone(),
                    expected_env_epoch,
                    step_id,
                    step_kind: "PrepareWapBranch".to_string(),
                    model: model.clone(),
                    doris_profile: doris_profile.map(str::to_string),
                    compute_group: cg.clone(),
                    concurrency_group: cg.clone(),
                    task_queue: task_queue_for_step(base_task_queue, cg.as_deref()),
                    depends_on,
                    write_semantics: "ddl".to_string(),
                    retry_safe: true,
                    sql,
                    physical_table: Some(iceberg_table.clone()),
                    audit_expr: None,
                    tier: Some("primary".to_string()),
                    start_ts: None,
                    end_ts: None,
                    snapshot_id: pm.map(|p| p.fingerprints.snapshot_id.clone()),
                    plan_json: None,
                });
            }
            PlanStep::RunFullRefresh(s) => {
                let pm = planned_by_name.get(s.model.as_str()).copied();
                let cg = s
                    .compute_group
                    .clone()
                    .or_else(|| pm.and_then(|p| p.compute_group.clone()));
                out.push(TemporalStepRequest {
                    plan_id: plan.plan_id.clone(),
                    workflow_id: workflow_id.to_string(),
                    env_name: plan.env.clone(),
                    expected_env_epoch,
                    step_id,
                    step_kind: "RunFullRefresh".to_string(),
                    model: s.model.clone(),
                    doris_profile: doris_profile.map(str::to_string),
                    compute_group: cg.clone(),
                    concurrency_group: cg.clone(),
                    task_queue: task_queue_for_step(base_task_queue, cg.as_deref()),
                    depends_on,
                    write_semantics: s.write_semantics.as_str().to_string(),
                    retry_safe: is_retry_safe(s.write_semantics),
                    sql,
                    physical_table: Some(s.physical_table.clone()),
                    audit_expr: None,
                    tier: Some("primary".to_string()),
                    start_ts: None,
                    end_ts: None,
                    snapshot_id: pm.map(|p| p.fingerprints.snapshot_id.clone()),
                    plan_json: None,
                });
            }
            PlanStep::RunIntervalBatch(s) => {
                let pm = planned_by_name.get(s.model.as_str()).copied();
                let cg = s
                    .compute_group
                    .clone()
                    .or_else(|| pm.and_then(|p| p.compute_group.clone()));
                out.push(TemporalStepRequest {
                    plan_id: plan.plan_id.clone(),
                    workflow_id: workflow_id.to_string(),
                    env_name: plan.env.clone(),
                    expected_env_epoch,
                    step_id,
                    step_kind: "RunIntervalBatch".to_string(),
                    model: s.model.clone(),
                    doris_profile: doris_profile.map(str::to_string),
                    compute_group: cg.clone(),
                    concurrency_group: cg.clone(),
                    task_queue: task_queue_for_step(base_task_queue, cg.as_deref()),
                    depends_on,
                    write_semantics: s.write_semantics.as_str().to_string(),
                    retry_safe: is_retry_safe(s.write_semantics),
                    sql,
                    physical_table: Some(s.physical_table.clone()),
                    audit_expr: None,
                    tier: Some(s.tier.clone()),
                    start_ts: Some(s.start_ts.clone()),
                    end_ts: Some(s.end_ts.clone()),
                    snapshot_id: pm.map(|p| p.fingerprints.snapshot_id.clone()),
                    plan_json: None,
                });
            }
            PlanStep::OffloadHotToCold {
                model, cold_table, ..
            } => {
                let pm = planned_by_name.get(model.as_str()).copied();
                let cg = pm.and_then(|p| p.compute_group.clone());
                out.push(TemporalStepRequest {
                    plan_id: plan.plan_id.clone(),
                    workflow_id: workflow_id.to_string(),
                    env_name: plan.env.clone(),
                    expected_env_epoch,
                    step_id,
                    step_kind: "OffloadHotToCold".to_string(),
                    model: model.clone(),
                    doris_profile: doris_profile.map(str::to_string),
                    compute_group: cg.clone(),
                    concurrency_group: cg.clone(),
                    task_queue: task_queue_for_step(base_task_queue, cg.as_deref()),
                    depends_on,
                    write_semantics: "overwrite_partition".to_string(),
                    retry_safe: true,
                    sql,
                    physical_table: Some(cold_table.clone()),
                    audit_expr: None,
                    tier: Some("cold".to_string()),
                    start_ts: None,
                    end_ts: None,
                    snapshot_id: pm.map(|p| p.fingerprints.snapshot_id.clone()),
                    plan_json: None,
                });
            }
            PlanStep::RefreshMaterializedView {
                model, mv_table, ..
            } => {
                let pm = planned_by_name.get(model.as_str()).copied();
                let cg = pm.and_then(|p| p.compute_group.clone());
                out.push(TemporalStepRequest {
                    plan_id: plan.plan_id.clone(),
                    workflow_id: workflow_id.to_string(),
                    env_name: plan.env.clone(),
                    expected_env_epoch,
                    step_id,
                    step_kind: "RefreshMaterializedView".to_string(),
                    model: model.clone(),
                    doris_profile: doris_profile.map(str::to_string),
                    compute_group: cg.clone(),
                    concurrency_group: cg.clone(),
                    task_queue: task_queue_for_step(base_task_queue, cg.as_deref()),
                    depends_on,
                    write_semantics: "refresh_mtmv".to_string(),
                    retry_safe: true,
                    sql,
                    physical_table: Some(mv_table.clone()),
                    audit_expr: None,
                    tier: Some("primary".to_string()),
                    start_ts: None,
                    end_ts: None,
                    snapshot_id: pm.map(|p| p.fingerprints.snapshot_id.clone()),
                    plan_json: None,
                });
            }
            PlanStep::RunAudit {
                model, audit_expr, ..
            } => {
                let pm = planned_by_name.get(model.as_str()).copied();
                let cg = pm.and_then(|p| p.compute_group.clone());
                let first_target = pm.and_then(|p| p.physical_targets.first());
                let base_tbl =
                    first_target.map_or_else(|| model.clone(), |pt| pt.table_fqn.clone());
                let candidate_tbl = match (plan.wap_branch.as_deref(), first_target) {
                    (Some(branch), Some(pt)) if pt.storage_kind == "iceberg" => {
                        format!("{base_tbl}@branch({branch})")
                    }
                    _ => base_tbl,
                };
                let audit_sql =
                    compile_audit_sql(&candidate_tbl, audit_expr, &project.audits).unwrap_or(sql);
                out.push(TemporalStepRequest {
                    plan_id: plan.plan_id.clone(),
                    workflow_id: workflow_id.to_string(),
                    env_name: plan.env.clone(),
                    expected_env_epoch,
                    step_id,
                    step_kind: "RunAudit".to_string(),
                    model: model.clone(),
                    doris_profile: doris_profile.map(str::to_string),
                    compute_group: cg.clone(),
                    concurrency_group: cg.clone(),
                    task_queue: task_queue_for_step(base_task_queue, cg.as_deref()),
                    depends_on,
                    write_semantics: "view_only".to_string(),
                    retry_safe: true,
                    sql: audit_sql,
                    physical_table: Some(candidate_tbl),
                    audit_expr: Some(audit_expr.clone()),
                    tier: None,
                    start_ts: None,
                    end_ts: None,
                    snapshot_id: pm.map(|p| p.fingerprints.snapshot_id.clone()),
                    plan_json: None,
                });
            }
            PlanStep::LoadSeed {
                model,
                physical_table,
                ..
            } => {
                let pm = planned_by_name.get(model.as_str()).copied();
                let cg = pm.and_then(|p| p.compute_group.clone());
                out.push(TemporalStepRequest {
                    plan_id: plan.plan_id.clone(),
                    workflow_id: workflow_id.to_string(),
                    env_name: plan.env.clone(),
                    expected_env_epoch,
                    step_id,
                    step_kind: "LoadSeed".to_string(),
                    model: model.clone(),
                    doris_profile: doris_profile.map(str::to_string),
                    compute_group: cg.clone(),
                    concurrency_group: cg.clone(),
                    task_queue: task_queue_for_step(base_task_queue, cg.as_deref()),
                    depends_on,
                    write_semantics: "full_replace".to_string(),
                    retry_safe: true,
                    sql,
                    physical_table: Some(physical_table.clone()),
                    audit_expr: None,
                    tier: Some("primary".to_string()),
                    start_ts: None,
                    end_ts: None,
                    snapshot_id: pm.map(|p| p.fingerprints.snapshot_id.clone()),
                    plan_json: None,
                });
            }
            PlanStep::PromoteEnvironment { env, .. } => {
                out.push(TemporalStepRequest {
                    plan_id: plan.plan_id.clone(),
                    workflow_id: workflow_id.to_string(),
                    env_name: plan.env.clone(),
                    expected_env_epoch,
                    step_id,
                    step_kind: "PromoteEnvironment".to_string(),
                    model: env.clone(),
                    doris_profile: doris_profile.map(str::to_string),
                    compute_group: None,
                    concurrency_group: None,
                    task_queue: base_task_queue.to_string(),
                    depends_on,
                    write_semantics: "view_only".to_string(),
                    retry_safe: true,
                    sql,
                    physical_table: None,
                    audit_expr: None,
                    tier: if plan.models.len() < project.models.len() {
                        Some("partial".to_string())
                    } else {
                        None
                    },
                    start_ts: None,
                    end_ts: if view_cutoff_ts.is_empty() {
                        None
                    } else {
                        Some(view_cutoff_ts.to_string())
                    },
                    snapshot_id: None,
                    plan_json: Some(plan.to_json()),
                });
            }
            PlanStep::EvictHotPartitions {
                model,
                hot_table,
                before_ts,
                ..
            } => {
                let pm = planned_by_name.get(model.as_str()).copied();
                let cg = pm.and_then(|p| p.compute_group.clone());
                out.push(TemporalStepRequest {
                    plan_id: plan.plan_id.clone(),
                    workflow_id: workflow_id.to_string(),
                    env_name: plan.env.clone(),
                    expected_env_epoch,
                    step_id,
                    step_kind: "EvictHotPartitions".to_string(),
                    model: model.clone(),
                    doris_profile: doris_profile.map(str::to_string),
                    compute_group: cg.clone(),
                    concurrency_group: cg.clone(),
                    task_queue: task_queue_for_step(base_task_queue, cg.as_deref()),
                    depends_on,
                    write_semantics: "overwrite_partition".to_string(),
                    retry_safe: true,
                    sql,
                    physical_table: Some(hot_table.clone()),
                    audit_expr: None,
                    tier: Some("hot".to_string()),
                    start_ts: None,
                    end_ts: Some(before_ts.clone()),
                    snapshot_id: pm.map(|p| p.fingerprints.snapshot_id.clone()),
                    plan_json: None,
                });
            }
        }
    }
    out
}

/// Execute a single Temporal activity step payload (`karst exec-step`).
pub fn execute_temporal_step(
    req: &TemporalStepRequest,
    sql_exec: &mut dyn SqlExecutor,
    state: Option<&dyn StateStore>,
    custom_audits: &[AuditDef],
    now_ts: i64,
) -> TemporalStepResponse {
    let comment = query_attribution_comment(
        &req.plan_id,
        &req.model,
        &req.step_id,
        Some(&req.workflow_id),
    );
    let conn_id = sql_exec.connection_id();

    if req.step_kind == "PromoteEnvironment" {
        if let Some(st) = state {
            let actual_epoch = match st.get_environment(&req.env_name) {
                Ok(env) => env.map_or(0, |e| e.env_epoch),
                Err(e) => {
                    return TemporalStepResponse {
                        step_id: req.step_id.clone(),
                        status: "failed".to_string(),
                        rows_affected: 0,
                        connection_id: conn_id,
                        task_queue: req.task_queue.clone(),
                        audit_passed: None,
                        error: Some(e.to_string()),
                    };
                }
            };
            if actual_epoch != req.expected_env_epoch {
                return TemporalStepResponse {
                    step_id: req.step_id.clone(),
                    status: "non_retryable".to_string(),
                    rows_affected: 0,
                    connection_id: conn_id,
                    task_queue: req.task_queue.clone(),
                    audit_passed: None,
                    error: Some(format!(
                        "environment `{}` epoch mismatch: expected {}, found {}",
                        req.env_name, req.expected_env_epoch, actual_epoch
                    )),
                };
            }
        }
    }

    if req.step_kind == "EvictHotPartitions" {
        if let (Some(st), Some(before_ts)) = (state, req.end_ts.as_deref()) {
            let before_epoch = match parse_utc_timestamp(before_ts) {
                Ok(t) => t,
                Err(e) => {
                    return TemporalStepResponse {
                        step_id: req.step_id.clone(),
                        status: "non_retryable".to_string(),
                        rows_affected: 0,
                        connection_id: conn_id,
                        task_queue: req.task_queue.clone(),
                        audit_passed: None,
                        error: Some(e.to_string()),
                    };
                }
            };
            if let Err(e) = st.can_evict_hot_partitions(&req.env_name, &req.model, before_epoch) {
                return TemporalStepResponse {
                    step_id: req.step_id.clone(),
                    status: "non_retryable".to_string(),
                    rows_affected: 0,
                    connection_id: conn_id,
                    task_queue: req.task_queue.clone(),
                    audit_passed: None,
                    error: Some(e.to_string()),
                };
            }
        }
    }

    if req.step_kind == "gc_sweep" || req.step_kind == "GcSweep" {
        let Some(st) = state else {
            return TemporalStepResponse {
                step_id: req.step_id.clone(),
                status: "non_retryable".to_string(),
                rows_affected: 0,
                connection_id: conn_id,
                task_queue: req.task_queue.clone(),
                audit_passed: None,
                error: Some("gc_sweep requires state store (--state)".to_string()),
            };
        };
        let keep_recent = req
            .tier
            .as_deref()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(3);
        let candidates = match st.find_gc_candidates(keep_recent, now_ts) {
            Ok(c) => c,
            Err(e) => {
                return TemporalStepResponse {
                    step_id: req.step_id.clone(),
                    status: "failed".to_string(),
                    rows_affected: 0,
                    connection_id: conn_id,
                    task_queue: req.task_queue.clone(),
                    audit_passed: None,
                    error: Some(e.to_string()),
                };
            }
        };
        let mut dropped: u64 = 0;
        let mut last_conn_id = conn_id;
        for snap in candidates {
            for fqn in extract_physical_table_fqns(&snap.physical_targets_json) {
                let drop_sql = format!("{comment}\nDROP TABLE IF EXISTS {fqn};");
                match sql_exec.execute(&drop_sql) {
                    Ok(res) => {
                        dropped += 1;
                        if res.connection_id.is_some() {
                            last_conn_id = res.connection_id;
                        }
                    }
                    Err(e) => {
                        return TemporalStepResponse {
                            step_id: req.step_id.clone(),
                            status: "failed".to_string(),
                            rows_affected: dropped,
                            connection_id: last_conn_id,
                            task_queue: req.task_queue.clone(),
                            audit_passed: None,
                            error: Some(e),
                        };
                    }
                }
            }
        }
        return TemporalStepResponse {
            step_id: req.step_id.clone(),
            status: "ok".to_string(),
            rows_affected: dropped,
            connection_id: last_conn_id,
            task_queue: req.task_queue.clone(),
            audit_passed: None,
            error: None,
        };
    }

    if req.step_kind == "RunAudit" {
        if !req.sql.trim().is_empty() {
            let attributed_sql = format!("{comment}\n{}", req.sql);
            return match sql_exec.execute(&attributed_sql) {
                Ok(res) if res.rows.is_empty() => TemporalStepResponse {
                    step_id: req.step_id.clone(),
                    status: "ok".to_string(),
                    rows_affected: 0,
                    connection_id: res.connection_id.or(conn_id),
                    task_queue: req.task_queue.clone(),
                    audit_passed: Some(true),
                    error: None,
                },
                Ok(res) => {
                    let failing_rows = res.rows.len();
                    let label = req.audit_expr.as_deref().unwrap_or("<compiled>");
                    TemporalStepResponse {
                        step_id: req.step_id.clone(),
                        status: "non_retryable".to_string(),
                        rows_affected: u64::try_from(failing_rows).unwrap_or(u64::MAX),
                        connection_id: res.connection_id.or(conn_id),
                        task_queue: req.task_queue.clone(),
                        audit_passed: Some(false),
                        error: Some(format!(
                            "audit `{label}` failed with {failing_rows} violating row(s)"
                        )),
                    }
                }
                Err(e) => TemporalStepResponse {
                    step_id: req.step_id.clone(),
                    status: "failed".to_string(),
                    rows_affected: 0,
                    connection_id: conn_id,
                    task_queue: req.task_queue.clone(),
                    audit_passed: Some(false),
                    error: Some(e),
                },
            };
        }
        let Some(audit_expr) = req.audit_expr.as_deref() else {
            return TemporalStepResponse {
                step_id: req.step_id.clone(),
                status: "non_retryable".to_string(),
                rows_affected: 0,
                connection_id: conn_id,
                task_queue: req.task_queue.clone(),
                audit_passed: Some(false),
                error: Some("RunAudit step missing `audit_expr`".to_string()),
            };
        };
        let target_tbl = req.physical_table.as_deref().unwrap_or(req.model.as_str());
        return match run_audit(sql_exec, target_tbl, audit_expr, custom_audits, &comment) {
            Ok(outcome) if outcome.passed => TemporalStepResponse {
                step_id: req.step_id.clone(),
                status: "ok".to_string(),
                rows_affected: 0,
                connection_id: conn_id,
                task_queue: req.task_queue.clone(),
                audit_passed: Some(true),
                error: None,
            },
            Ok(outcome) => TemporalStepResponse {
                step_id: req.step_id.clone(),
                status: "non_retryable".to_string(),
                rows_affected: outcome.failing_rows as u64,
                connection_id: conn_id,
                task_queue: req.task_queue.clone(),
                audit_passed: Some(false),
                error: Some(format!(
                    "audit `{audit_expr}` failed with {} violating row(s)",
                    outcome.failing_rows
                )),
            },
            Err(e) => TemporalStepResponse {
                step_id: req.step_id.clone(),
                status: "failed".to_string(),
                rows_affected: 0,
                connection_id: conn_id,
                task_queue: req.task_queue.clone(),
                audit_passed: Some(false),
                error: Some(e),
            },
        };
    }

    let attributed_sql = format!("{comment}\n{}", req.sql);
    match sql_exec.execute(&attributed_sql) {
        Ok(res) => {
            if req.step_kind == "PromoteEnvironment" {
                if let (Some(st), Some(pj)) = (state, req.plan_json.as_deref()) {
                    if let Err(err) = promote_temporal_state(st, req, pj, now_ts) {
                        let status = match err {
                            StateError::EpochMismatch { .. }
                            | StateError::WatermarkViolation(_) => "non_retryable",
                            _ => "failed",
                        };
                        return TemporalStepResponse {
                            step_id: req.step_id.clone(),
                            status: status.to_string(),
                            rows_affected: res.affected_rows,
                            connection_id: res.connection_id.or(conn_id),
                            task_queue: req.task_queue.clone(),
                            audit_passed: None,
                            error: Some(err.to_string()),
                        };
                    }
                }
            }

            if let (Some(st), Some(snap_id), Some(tier), Some(s_ts), Some(e_ts)) = (
                state,
                req.snapshot_id.as_deref(),
                req.tier.as_deref(),
                req.start_ts.as_deref(),
                req.end_ts.as_deref(),
            ) {
                if !s_ts.is_empty() && !e_ts.is_empty() {
                    if let (Ok(s_ep), Ok(e_ep)) =
                        (parse_utc_timestamp(s_ts), parse_utc_timestamp(e_ts))
                    {
                        if let Some(iv) = TimeInterval::new(s_ep, e_ep) {
                            if matches!(st.get_snapshot(snap_id), Ok(None)) {
                                let targets_json = req
                                    .physical_table
                                    .as_deref()
                                    .map(|tbl| format!("{tier}:doris_internal:{tbl}"))
                                    .unwrap_or_default();
                                let _ = st.put_snapshot(&SnapshotRecord {
                                    snapshot_id: snap_id.to_string(),
                                    model_name: req.model.clone(),
                                    data_hash: String::new(),
                                    physical_hash: String::new(),
                                    meta_hash: String::new(),
                                    storage_kind: "doris_internal".to_string(),
                                    physical_targets_json: targets_json,
                                    schema_json: String::new(),
                                    upstream_ids_json: String::new(),
                                    created_at: now_ts,
                                });
                            }
                            if let Err(err) =
                                st.record_intervals(snap_id, tier, &[iv], &req.plan_id, now_ts)
                            {
                                return TemporalStepResponse {
                                    step_id: req.step_id.clone(),
                                    status: "failed".to_string(),
                                    rows_affected: res.affected_rows,
                                    connection_id: res.connection_id.or(conn_id),
                                    task_queue: req.task_queue.clone(),
                                    audit_passed: None,
                                    error: Some(err.to_string()),
                                };
                            }
                        }
                    }
                }
            }

            TemporalStepResponse {
                step_id: req.step_id.clone(),
                status: "ok".to_string(),
                rows_affected: res.affected_rows,
                connection_id: res.connection_id.or(conn_id),
                task_queue: req.task_queue.clone(),
                audit_passed: None,
                error: None,
            }
        }
        Err(e) => TemporalStepResponse {
            step_id: req.step_id.clone(),
            status: if req.retry_safe {
                "failed".to_string()
            } else {
                "non_retryable".to_string()
            },
            rows_affected: 0,
            connection_id: conn_id,
            task_queue: req.task_queue.clone(),
            audit_passed: None,
            error: Some(e),
        },
    }
}

fn promote_temporal_state(
    state: &dyn StateStore,
    req: &TemporalStepRequest,
    plan_json: &str,
    now_ts: i64,
) -> Result<i64, StateError> {
    let plan_root = parse_json(plan_json)
        .map_err(|e| StateError::Db(format!("corrupt Temporal plan_json: {e}")))?;
    let models = plan_root
        .get("models")
        .and_then(JsonValue::as_array)
        .ok_or_else(|| StateError::Db("Temporal plan_json missing `models` array".to_string()))?;

    let cutoff_epoch = match req.end_ts.as_deref().filter(|s| !s.is_empty()) {
        Some(ts) => Some(parse_utc_timestamp(ts).map_err(StateError::Db)?),
        None => None,
    };

    state.record_plan(&PlanRecord {
        plan_id: req.plan_id.clone(),
        env_name: req.env_name.clone(),
        base_env_epoch: req.expected_env_epoch,
        status: "running".to_string(),
        plan_json: plan_json.to_string(),
        catalog_snapshot_json: "{}".to_string(),
        temporal_workflow_id: Some(req.workflow_id.clone()),
        created_at: now_ts,
        completed_at: None,
    })?;

    let mut state_bindings = Vec::with_capacity(models.len());
    let mut included_models = std::collections::BTreeSet::new();

    for m in models {
        let model_name = m
            .get("name")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| StateError::Db("planned model missing `name`".to_string()))?
            .to_string();
        let snapshot_id = m
            .get("snapshot_id")
            .and_then(JsonValue::as_str)
            .ok_or_else(|| StateError::Db(format!("model `{model_name}` missing `snapshot_id`")))?
            .to_string();
        let data_hash = m
            .get("data_hash")
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .to_string();
        let physical_hash = m
            .get("physical_hash")
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .to_string();
        let meta_hash = m
            .get("meta_hash")
            .and_then(JsonValue::as_str)
            .unwrap_or("")
            .to_string();

        let targets = m
            .get("physical_targets")
            .and_then(JsonValue::as_array)
            .unwrap_or(&[]);
        let storage_kind = targets
            .first()
            .and_then(|t| t.get("storage_kind"))
            .and_then(JsonValue::as_str)
            .unwrap_or("view")
            .to_string();
        let has_cold = targets
            .iter()
            .any(|t| t.get("tier").and_then(JsonValue::as_str) == Some("cold"));
        let targets_str = targets
            .iter()
            .filter_map(|t| {
                let tier = t.get("tier").and_then(JsonValue::as_str)?;
                let sk = t.get("storage_kind").and_then(JsonValue::as_str)?;
                let fqn = t.get("table_fqn").and_then(JsonValue::as_str)?;
                Some(format!("{tier}:{sk}:{fqn}"))
            })
            .collect::<Vec<_>>()
            .join(",");

        let schema_tsv = m
            .get("output_columns")
            .and_then(JsonValue::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|c| {
                        let cname = c.get("name").and_then(JsonValue::as_str)?;
                        let ctype = c
                            .get("data_type")
                            .and_then(JsonValue::as_str)
                            .unwrap_or("STRING");
                        let nullable = c
                            .get("nullable")
                            .and_then(JsonValue::as_bool)
                            .unwrap_or(true);
                        Some(format!("{cname}|{ctype}|{nullable}"))
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_default();

        let upstream_ids_json = m
            .get("upstream_models")
            .and_then(JsonValue::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(JsonValue::as_str)
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .unwrap_or_default();

        state.put_snapshot(&SnapshotRecord {
            snapshot_id: snapshot_id.clone(),
            model_name: model_name.clone(),
            data_hash,
            physical_hash,
            meta_hash,
            storage_kind,
            physical_targets_json: targets_str,
            schema_json: schema_tsv,
            upstream_ids_json,
            created_at: now_ts,
        })?;

        included_models.insert(model_name.clone());
        state_bindings.push(EnvBindingRecord {
            env_name: req.env_name.clone(),
            model_name: model_name.clone(),
            snapshot_id,
            virtual_ref: derive_virtual_view_name_from_fqn(&req.env_name, &model_name),
            view_cutoff_ts: if has_cold { cutoff_epoch } else { None },
        });
    }

    if req.tier.as_deref() == Some("partial") {
        for prev in state.get_environment_bindings(&req.env_name)? {
            if !included_models.contains(&prev.model_name) {
                state_bindings.push(prev);
            }
        }
    }

    state.promote_environment(
        &req.env_name,
        req.expected_env_epoch,
        &req.plan_id,
        &state_bindings,
        None,
        now_ts,
    )
}

/// Cancel a running Doris query upon Temporal activity cancellation.
pub fn cancel_temporal_step(
    sql_exec: &mut dyn SqlExecutor,
    connection_id: u32,
) -> Result<(), String> {
    sql_exec.kill_query(connection_id)
}

/// Format a structured single-line JSON event emitted before query execution so
/// Temporal activities can capture live `connection_id` and `query_tag` for cancellation.
#[must_use]
pub fn format_connected_event(
    step_id: &str,
    connection_id: Option<u32>,
    query_tag: &str,
) -> String {
    let mut map = BTreeMap::new();
    map.insert(
        "event".to_string(),
        JsonValue::String("connected".to_string()),
    );
    map.insert(
        "step_id".to_string(),
        JsonValue::String(step_id.to_string()),
    );
    map.insert(
        "connection_id".to_string(),
        match connection_id {
            Some(id) => JsonValue::Int(i64::from(id)),
            None => JsonValue::Null,
        },
    );
    map.insert(
        "query_tag".to_string(),
        JsonValue::String(query_tag.to_string()),
    );
    JsonValue::Object(map).to_json_string()
}

/// Cancel all active Doris queries whose `SHOW FULL PROCESSLIST` `Info` column matches
/// `query_tag` (fallback when the connection ID was not captured before worker/activity cancel).
pub fn cancel_temporal_step_by_tag(
    sql_exec: &mut dyn SqlExecutor,
    query_tag: &str,
) -> Result<Vec<u32>, String> {
    let needle = query_tag.trim();
    if needle.is_empty() {
        return Err("query_tag must not be empty".to_string());
    }
    let self_id = sql_exec.connection_id();
    let res = sql_exec.execute("SHOW FULL PROCESSLIST")?;

    let id_col = res
        .columns
        .iter()
        .position(|c| c.eq_ignore_ascii_case("id"))
        .unwrap_or(0);
    let info_col = res
        .columns
        .iter()
        .position(|c| c.eq_ignore_ascii_case("info"))
        .unwrap_or_else(|| res.columns.len().saturating_sub(1));

    let mut killed = Vec::new();
    for row in &res.rows {
        let Some(info) = row.get(info_col).and_then(|c| c.as_deref()) else {
            continue;
        };
        if !info.contains(needle) || info.contains("SHOW FULL PROCESSLIST") {
            continue;
        }
        let Some(id_str) = row.get(id_col).and_then(|c| c.as_deref()) else {
            continue;
        };
        let Ok(conn_id) = id_str.trim().parse::<u32>() else {
            continue;
        };
        if self_id == Some(conn_id) {
            continue;
        }
        sql_exec.kill_query(conn_id)?;
        killed.push(conn_id);
    }
    Ok(killed)
}

fn extract_physical_table_fqns(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    if trimmed.starts_with('[') {
        if let Ok(JsonValue::Array(items)) = parse_json(trimmed) {
            for item in items {
                let tbl = item
                    .get("table_fqn")
                    .or_else(|| item.get("table_ref"))
                    .and_then(JsonValue::as_str);
                if let Some(t) = tbl {
                    let t = t.trim();
                    if !t.is_empty() {
                        out.push(t.to_string());
                    }
                }
            }
        }
        return out;
    }

    for entry in trimmed.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let mut parts = entry.splitn(3, ':');
        let _tier = parts.next();
        let _kind = parts.next();
        let fqn = parts.next().unwrap_or(entry).trim();
        if !fqn.is_empty() {
            out.push(fqn.to_string());
        }
    }
    out
}

fn opt_str_json(v: &Option<String>) -> JsonValue {
    match v {
        Some(s) => JsonValue::String(s.clone()),
        None => JsonValue::Null,
    }
}
