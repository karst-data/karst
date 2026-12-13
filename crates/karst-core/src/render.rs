//! Doris 4.x executable SQL renderer for `ExecutionPlan` steps.

use std::collections::BTreeMap;
use std::fmt::Write;

use karst_syntax::ast::{
    DorisBuckets, DorisDistribution, DorisKeyType, DorisStorageSpec, FileItem, ModelKind,
    StorageSpec,
};
use karst_syntax::format_file;
use karst_syntax::token::TriviaStore;

use crate::loader::{LoadedModel, LoadedProject};
use crate::plan::{ExecutionPlan, PlanStep, PlannedColumn, PlannedModel, WriteSemantics};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedStepSql {
    pub step_id: String,
    pub model: String,
    pub sql: String,
}

/// Render executable Doris 4.x DDL, DML (`INSERT OVERWRITE`/`INSERT INTO WITH LABEL`),
/// `REFRESH MATERIALIZED VIEW`, and virtual-environment `CREATE OR REPLACE VIEW` statements
/// for every step in `plan`.
#[must_use]
pub fn render_plan_sql(
    project: &LoadedProject,
    plan: &ExecutionPlan,
    view_cutoff_ts: &str,
) -> Vec<RenderedStepSql> {
    let model_def_by_fqn: BTreeMap<String, &LoadedModel> = project
        .models
        .iter()
        .map(|m| (m.canonical_name.display_fqn(), m))
        .collect();
    let planned_by_name: BTreeMap<&str, &PlannedModel> =
        plan.models.iter().map(|m| (m.name.as_str(), m)).collect();

    let plan_short = plan.plan_id.strip_prefix("plan_").unwrap_or(&plan.plan_id);

    let mut out = Vec::with_capacity(plan.steps.len());
    for step in &plan.steps {
        match step {
            PlanStep::CreatePhysicalTable {
                step_id,
                model,
                tier,
                physical_table,
                ..
            } => {
                let loaded = model_def_by_fqn.get(model).copied();
                let planned = planned_by_name.get(model.as_str()).copied();
                let sql = render_create_step(loaded, planned, tier, physical_table);
                out.push(RenderedStepSql {
                    step_id: step_id.clone(),
                    model: model.clone(),
                    sql,
                });
            }
            PlanStep::AlterPhysicalTable {
                step_id,
                model,
                alter_sql,
                ..
            } => {
                let trimmed = alter_sql.trim();
                let sql = if trimmed.ends_with(';') {
                    trimmed.to_string()
                } else {
                    format!("{trimmed};")
                };
                out.push(RenderedStepSql {
                    step_id: step_id.clone(),
                    model: model.clone(),
                    sql,
                });
            }
            PlanStep::PrepareWapBranch {
                step_id,
                model,
                iceberg_table,
                branch,
                ..
            } => {
                out.push(RenderedStepSql {
                    step_id: step_id.clone(),
                    model: model.clone(),
                    sql: format!("ALTER TABLE {iceberg_table} CREATE OR REPLACE BRANCH {branch};"),
                });
            }
            PlanStep::RunFullRefresh(s) => {
                let loaded = model_def_by_fqn.get(&s.model).copied();
                let planned = planned_by_name.get(s.model.as_str()).copied();
                let cols = planned.map(|m| m.output_columns.as_slice()).unwrap_or(&[]);
                let label = format!("karst_{plan_short}_{}", s.step_id);
                if let Some(lm) = loaded {
                    if let ModelKind::ScdType2 {
                        unique_key,
                        updated_at,
                    } = &lm.def.header.kind
                    {
                        let (close_sql, insert_sql) = render_scd_type_2_statements(
                            &s.physical_table,
                            &label,
                            cols,
                            unique_key,
                            updated_at.as_ref(),
                            &s.sql,
                            view_cutoff_ts,
                        );
                        out.push(RenderedStepSql {
                            step_id: s.step_id.clone(),
                            model: s.model.clone(),
                            sql: close_sql,
                        });
                        out.push(RenderedStepSql {
                            step_id: s.step_id.clone(),
                            model: s.model.clone(),
                            sql: insert_sql,
                        });
                        continue;
                    }
                }
                let branch =
                    iceberg_wap_branch(plan.wap_branch.as_deref(), planned, &s.physical_table);
                let sql = render_insert_step(
                    s.write_semantics,
                    &s.physical_table,
                    branch,
                    &label,
                    cols,
                    &s.sql,
                );
                out.push(RenderedStepSql {
                    step_id: s.step_id.clone(),
                    model: s.model.clone(),
                    sql,
                });
            }
            PlanStep::RunIntervalBatch(s) => {
                let planned = planned_by_name.get(s.model.as_str()).copied();
                let cols = planned.map(|m| m.output_columns.as_slice()).unwrap_or(&[]);
                let label = format!("karst_{plan_short}_{}", s.step_id);
                let branch =
                    iceberg_wap_branch(plan.wap_branch.as_deref(), planned, &s.physical_table);
                let sql = render_insert_step(
                    s.write_semantics,
                    &s.physical_table,
                    branch,
                    &label,
                    cols,
                    &s.sql,
                );
                out.push(RenderedStepSql {
                    step_id: s.step_id.clone(),
                    model: s.model.clone(),
                    sql,
                });
            }
            PlanStep::OffloadHotToCold {
                step_id,
                model,
                hot_table,
                cold_table,
                ..
            } => {
                let planned = planned_by_name.get(model.as_str()).copied();
                let cols = planned.map(|m| m.output_columns.as_slice()).unwrap_or(&[]);
                let col_list = column_names_csv(cols);
                let select_cols = if col_list.is_empty() {
                    "*".to_string()
                } else {
                    col_list.clone()
                };
                let label = format!("karst_{plan_short}_{step_id}");
                let mut sql = format!("INSERT OVERWRITE TABLE {cold_table} WITH LABEL {label}");
                if !col_list.is_empty() {
                    let _ = write!(sql, " ({col_list})");
                }
                let _ = write!(sql, "\nSELECT {select_cols} FROM {hot_table};");
                out.push(RenderedStepSql {
                    step_id: step_id.clone(),
                    model: model.clone(),
                    sql,
                });
            }
            PlanStep::RefreshMaterializedView {
                step_id,
                model,
                mv_table,
                ..
            } => {
                out.push(RenderedStepSql {
                    step_id: step_id.clone(),
                    model: model.clone(),
                    sql: format!("REFRESH MATERIALIZED VIEW {mv_table} AUTO;"),
                });
            }
            PlanStep::RunAudit {
                step_id,
                model,
                audit_expr,
                ..
            } => {
                out.push(RenderedStepSql {
                    step_id: step_id.clone(),
                    model: model.clone(),
                    sql: format!("-- audit {model}: {audit_expr}"),
                });
            }
            PlanStep::LoadSeed {
                step_id,
                model,
                physical_table,
                seed_path,
                ..
            } => {
                let label = format!("karst_{plan_short}_{step_id}");
                let sql = if seed_path.is_empty() {
                    format!("-- seed `{model}`: no CSV path specified")
                } else {
                    match crate::seed::parse_csv_seed(std::path::Path::new(seed_path)) {
                        Ok(seed) => {
                            crate::seed::render_seed_insert_sql(physical_table, &label, &seed)
                        }
                        Err(e) => format!("-- seed `{model}` error: {e}"),
                    }
                };
                out.push(RenderedStepSql {
                    step_id: step_id.clone(),
                    model: model.clone(),
                    sql,
                });
            }
            PlanStep::PromoteEnvironment { step_id, env, .. } => {
                for m in &plan.models {
                    let loaded = model_def_by_fqn.get(&m.name).copied();
                    let sql = render_promote_view(env, m, loaded, view_cutoff_ts);
                    out.push(RenderedStepSql {
                        step_id: step_id.clone(),
                        model: m.name.clone(),
                        sql,
                    });
                }
            }
            PlanStep::EvictHotPartitions {
                step_id,
                model,
                hot_table,
                watermark_column,
                before_ts,
                ..
            } => {
                out.push(RenderedStepSql {
                    step_id: step_id.clone(),
                    model: model.clone(),
                    sql: format!(
                        "DELETE FROM {hot_table} WHERE {watermark_column} < '{before_ts}';"
                    ),
                });
            }
        }
    }
    out
}

fn render_scd_type_2_statements(
    physical_table: &str,
    label: &str,
    cols: &[PlannedColumn],
    unique_key: &[karst_syntax::ast::Ident],
    updated_at: Option<&karst_syntax::ast::Ident>,
    query_sql: &str,
    view_cutoff_ts: &str,
) -> (String, String) {
    let biz_cols: Vec<&str> = cols
        .iter()
        .map(|c| c.name.as_str())
        .filter(|name| {
            !matches!(
                name.to_ascii_lowercase().as_str(),
                "valid_from" | "valid_to" | "is_current"
            )
        })
        .collect();

    let mut all_cols = biz_cols.clone();
    all_cols.extend(["valid_from", "valid_to", "is_current"]);
    let all_cols_csv = all_cols.join(", ");

    let tgt_biz_csv = if biz_cols.is_empty() {
        "tgt.*".to_string()
    } else {
        biz_cols
            .iter()
            .map(|c| format!("tgt.{c}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let src_biz_csv = if biz_cols.is_empty() {
        "src.*".to_string()
    } else {
        biz_cols
            .iter()
            .map(|c| format!("src.{c}"))
            .collect::<Vec<_>>()
            .join(", ")
    };

    let ts_expr = updated_at
        .map(|u| format!("src.{}", u.value))
        .unwrap_or_else(|| {
            let ts = if view_cutoff_ts.is_empty() {
                "1970-01-01 00:00:00"
            } else {
                view_cutoff_ts
            };
            format!("CAST('{ts}' AS DATETIME(6))")
        });

    let key_join = if unique_key.is_empty() {
        "1 = 0".to_string()
    } else {
        unique_key
            .iter()
            .map(|k| format!("tgt.{} = src.{}", k.value, k.value))
            .collect::<Vec<_>>()
            .join(" AND ")
    };

    let body = query_sql.trim().trim_end_matches(';');
    let close_sql = format!(
        "INSERT INTO {physical_table} WITH LABEL {label}_close ({all_cols_csv})\n\
         SELECT {tgt_biz_csv}, tgt.valid_from, {ts_expr} AS valid_to, FALSE AS is_current\n\
         FROM {physical_table} AS tgt\n\
         JOIN ({body}) AS src ON {key_join}\n\
         WHERE tgt.is_current = TRUE;"
    );
    let insert_sql = format!(
        "INSERT INTO {physical_table} WITH LABEL {label}_insert ({all_cols_csv})\n\
         SELECT {src_biz_csv}, {ts_expr} AS valid_from, NULL AS valid_to, TRUE AS is_current\n\
         FROM ({body}) AS src;"
    );

    (close_sql, insert_sql)
}

fn render_create_step(
    loaded: Option<&LoadedModel>,
    planned: Option<&PlannedModel>,
    tier: &str,
    physical_table: &str,
) -> String {
    if let Some(m) = loaded {
        if let ModelKind::MaterializedView {
            refresh,
            partition_by,
        } = &m.def.header.kind
        {
            let mut out = format!(
                "CREATE MATERIALIZED VIEW IF NOT EXISTS {physical_table} BUILD DEFERRED REFRESH AUTO {refresh}"
            );
            if !partition_by.is_empty() {
                // Render partition expressions using query formatter helper via a dummy file if needed;
                // simple ident/function forms are common in MV partition_by.
                out.push_str(" PARTITION BY (");
                for (i, expr) in partition_by.iter().enumerate() {
                    if i > 0 {
                        out.push_str(", ");
                    }
                    let _ = write!(out, "{}", format_simple_expr(expr));
                }
                out.push(')');
            }
            if let Some(StorageSpec::Doris(d)) = &m.def.header.storage {
                append_doris_clauses(&mut out, d, false);
            }
            let body = planned
                .and_then(|p| p.expanded_sql.as_deref())
                .unwrap_or("SELECT 1")
                .trim_end_matches(';');
            let _ = write!(out, " AS\n{body};");
            return out;
        }
    }

    let mut out = format!("CREATE TABLE IF NOT EXISTS {physical_table} (\n");
    let cols = planned.map(|p| p.output_columns.as_slice()).unwrap_or(&[]);
    if cols.is_empty() {
        out.push_str("  _karst_placeholder STRING NULL\n");
    } else {
        for (i, c) in cols.iter().enumerate() {
            if i > 0 {
                out.push_str(",\n");
            }
            let ty = c.data_type.as_deref().unwrap_or("STRING");
            let null_kw = if c.nullable { "NULL" } else { "NOT NULL" };
            let _ = write!(out, "  {} {ty} {null_kw}", c.name);
        }
        out.push('\n');
    }
    out.push(')');

    if let Some(m) = loaded {
        match &m.def.header.storage {
            Some(StorageSpec::Doris(d)) => {
                append_doris_clauses(&mut out, d, true);
            }
            Some(StorageSpec::Iceberg(ice)) => {
                append_iceberg_clauses(&mut out, &ice.partition_by, &ice.properties);
            }
            Some(StorageSpec::HybridTiered(hyb)) => {
                if tier == "cold" {
                    append_iceberg_clauses(&mut out, &hyb.cold.partition_by, &hyb.cold.properties);
                } else if let karst_syntax::ast::HotTierSpec::Managed(d) = &hyb.hot {
                    append_doris_clauses(&mut out, d, true);
                }
            }
            None => {}
        }
    }

    out.push(';');
    out
}

fn append_doris_clauses(out: &mut String, d: &DorisStorageSpec, include_key_and_part: bool) {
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
                let b = match buckets {
                    DorisBuckets::Count(n) => n.to_string(),
                    DorisBuckets::Auto => "AUTO".to_string(),
                    DorisBuckets::Template(t) => t.clone(),
                };
                let _ = write!(
                    out,
                    "\nDISTRIBUTED BY HASH({}) BUCKETS {b}",
                    cols.join(", ")
                );
            }
            DorisDistribution::Random { buckets } => {
                let b = match buckets {
                    DorisBuckets::Count(n) => n.to_string(),
                    DorisBuckets::Auto => "AUTO".to_string(),
                    DorisBuckets::Template(t) => t.clone(),
                };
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
            out.push_str(" PROPERTIES (");
            for (i, (k, v)) in idx.properties.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                let _ = write!(out, "'{k}' = '{v}'");
            }
            out.push(')');
        }
    }
    if !d.properties.is_empty() {
        out.push_str("\nPROPERTIES (");
        for (i, (k, v)) in d.properties.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            let _ = write!(out, "'{k}' = '{v}'");
        }
        out.push(')');
    }
}

fn append_iceberg_clauses(
    out: &mut String,
    partition_by: &[karst_syntax::ast::Expr],
    properties: &[(String, String)],
) {
    if !partition_by.is_empty() {
        out.push_str("\nPARTITION BY (");
        for (i, e) in partition_by.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            let _ = write!(out, "{}", format_simple_expr(e));
        }
        out.push(')');
    }
    if !properties.is_empty() {
        out.push_str("\nPROPERTIES (");
        for (i, (k, v)) in properties.iter().enumerate() {
            if i > 0 {
                out.push_str(", ");
            }
            let _ = write!(out, "'{k}' = '{v}'");
        }
        out.push(')');
    }
}

fn iceberg_wap_branch<'a>(
    wap_branch: Option<&'a str>,
    planned: Option<&PlannedModel>,
    physical_table: &str,
) -> Option<&'a str> {
    let branch = wap_branch.filter(|b| !b.is_empty())?;
    let is_iceberg = planned.is_some_and(|pm| {
        pm.physical_targets
            .iter()
            .any(|pt| pt.table_fqn == physical_table && pt.storage_kind == "iceberg")
    });
    is_iceberg.then_some(branch)
}

fn render_insert_step(
    write_semantics: WriteSemantics,
    physical_table: &str,
    wap_branch: Option<&str>,
    label: &str,
    cols: &[PlannedColumn],
    query_sql: &str,
) -> String {
    let verb = match write_semantics {
        WriteSemantics::UpsertMoW | WriteSemantics::AppendMerge => "INSERT INTO",
        _ => "INSERT OVERWRITE TABLE",
    };
    let col_list = column_names_csv(cols);
    let body = query_sql.trim().trim_end_matches(';');
    let mut out = match wap_branch {
        Some(branch) => {
            format!("{verb} {physical_table} FOR BRANCH {branch} WITH LABEL {label}")
        }
        None => format!("{verb} {physical_table} WITH LABEL {label}"),
    };
    if !col_list.is_empty() {
        let _ = write!(out, " ({col_list})");
    }
    let _ = write!(out, "\n{body};");
    out
}

fn render_promote_view(
    env: &str,
    m: &PlannedModel,
    loaded: Option<&LoadedModel>,
    view_cutoff_ts: &str,
) -> String {
    let view_name = derive_virtual_view_name(env, loaded, &m.name);
    let col_list = column_names_csv(&m.output_columns);
    let select_cols = if col_list.is_empty() {
        "*".to_string()
    } else {
        col_list
    };

    if let Some(lm) = loaded {
        if let Some(StorageSpec::HybridTiered(hyb)) = &lm.def.header.storage {
            if m.physical_targets.len() >= 2 {
                let hot_tbl = &m.physical_targets[0].table_fqn;
                let cold_tbl = &m.physical_targets[1].table_fqn;
                let wm = &hyb.watermark_column.value;
                return format!(
                    "CREATE OR REPLACE VIEW {view_name} AS\n\
                     SELECT {select_cols}\nFROM {hot_tbl}\nWHERE {wm} >= '{view_cutoff_ts}'\n\
                     UNION ALL\n\
                     SELECT {select_cols}\nFROM {cold_tbl}\nWHERE {wm} < '{view_cutoff_ts}';"
                );
            }
        }
    }

    let primary_tbl = m
        .physical_targets
        .first()
        .map(|p| p.table_fqn.as_str())
        .unwrap_or(m.name.as_str());
    format!("CREATE OR REPLACE VIEW {view_name} AS\nSELECT {select_cols}\nFROM {primary_tbl};")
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

fn column_names_csv(cols: &[PlannedColumn]) -> String {
    cols.iter()
        .map(|c| c.name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

fn format_simple_expr(expr: &karst_syntax::ast::Expr) -> String {
    let dummy_select = karst_syntax::ast::Select {
        hints: Vec::new(),
        distinct: false,
        projection: vec![karst_syntax::ast::SelectItem::Expr {
            expr: expr.clone(),
            alias: None,
        }],
        from: Vec::new(),
        where_clause: None,
        group_by: Vec::new(),
        having: None,
        qualify: None,
    };
    let dummy_q = karst_syntax::ast::Query {
        with: Vec::new(),
        body: karst_syntax::ast::SetExpr::Select(Box::new(dummy_select)),
        order_by: Vec::new(),
        limit: None,
        offset: None,
        span: karst_syntax::Span::default(),
    };
    let rendered = format_file(
        &[FileItem::Statement(karst_syntax::ast::Statement::Query(
            Box::new(dummy_q),
        ))],
        &TriviaStore::default(),
    );
    rendered
        .strip_prefix("SELECT\n  ")
        .unwrap_or(&rendered)
        .trim()
        .trim_end_matches(';')
        .to_string()
}
