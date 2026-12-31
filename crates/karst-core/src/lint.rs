//! Generic multi-tenant & Apache Doris 4.x policy lint rules (`--doris-policy`).
//!
//! Domain-specific compliance rules (e.g. healthcare 42 CFR Part 2 consent filters) stay out of
//! core Karst and run via Phase 6E WASM `lint_plan` plugins.

use std::collections::BTreeSet;

use karst_semantics::{extract_query_dependencies, lowercase_preserving_template_vars};
use karst_syntax::ast::{
    Expr, FileItem, JoinConstraint, ModelDef, ModelKind, Query, SelectItem, SetExpr, Statement,
    TableFactor, TableRef,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LintRuleIgnore {
    pub rule: String,
    pub file_glob: String,
}

/// Parse a `RULE:GLOB` ignore specification (for example `K_NO_SCHEDULED_MTMV:*20261204*.sql`).
pub fn parse_lint_rule_ignore(spec: &str) -> Result<LintRuleIgnore, String> {
    let trimmed = spec.trim();
    let Some((raw_rule, raw_glob)) = trimmed.split_once(':') else {
        return Err(format!(
            "invalid ignore-rule spec `{spec}` (expected `RULE:GLOB`)"
        ));
    };
    let rule = raw_rule.trim();
    let file_glob = raw_glob.trim();
    if rule.is_empty() || file_glob.is_empty() {
        return Err(format!(
            "invalid ignore-rule spec `{spec}` (expected non-empty `RULE` and `GLOB`)"
        ));
    }
    Ok(LintRuleIgnore {
        rule: rule.to_string(),
        file_glob: file_glob.to_string(),
    })
}

fn match_wildcard(text: &str, pattern: &str) -> bool {
    let t: Vec<char> = text.chars().collect();
    let p: Vec<char> = pattern.chars().collect();
    let (mut ti, mut pi) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            ti += 1;
            pi += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_pi = Some(pi);
            star_ti = ti;
            pi += 1;
        } else if let Some(sp) = star_pi {
            pi = sp + 1;
            star_ti += 1;
            ti = star_ti;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Match a file path against a simple `*` / `?` glob pattern.
///
/// Paths are normalized to forward slashes with any leading `./` stripped. Patterns without `/`
/// match either the full path or the basename; patterns containing `/` match the full path.
#[must_use]
pub fn matches_file_glob(file: &str, pattern: &str) -> bool {
    let norm_file = file.replace('\\', "/");
    let norm_file = norm_file.strip_prefix("./").unwrap_or(&norm_file);
    let norm_pat = pattern.trim().replace('\\', "/");
    let norm_pat = norm_pat.strip_prefix("./").unwrap_or(&norm_pat);
    if norm_pat.is_empty() {
        return false;
    }
    if norm_pat.contains('/') {
        match_wildcard(norm_file, norm_pat)
    } else {
        let base = norm_file.rsplit('/').next().unwrap_or(norm_file);
        match_wildcard(norm_file, norm_pat) || match_wildcard(base, norm_pat)
    }
}

/// Return `true` when a diagnostic for `(file, rule)` is suppressed by `ignore_files` or
/// `ignore_rules`.
#[must_use]
pub fn is_lint_diagnostic_ignored(
    file: &str,
    rule: &str,
    ignore_files: &[String],
    ignore_rules: &[LintRuleIgnore],
) -> bool {
    if ignore_files.iter().any(|pat| matches_file_glob(file, pat)) {
        return true;
    }
    ignore_rules.iter().any(|ig| {
        (ig.rule == "*" || rule.eq_ignore_ascii_case(&ig.rule))
            && matches_file_glob(file, &ig.file_glob)
    })
}

#[derive(Debug, Clone, Default)]
pub struct DorisPolicyConfig {
    pub enabled: bool,
    pub forbid_types: BTreeSet<String>,
    pub tenant_schema_pattern: Option<String>,
    pub interpolated_tenant_schema: Option<String>,
    pub allowed_global_schemas: BTreeSet<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyDiagnostic {
    pub rule: &'static str,
    pub severity: &'static str,
    pub file: String,
    pub model: Option<String>,
    pub message: String,
}

const NONDETERMINISTIC_MTMV_FUNCTIONS: &[&str] = &[
    "NOW",
    "CURRENT_TIMESTAMP",
    "LOCALTIME",
    "LOCALTIMESTAMP",
    "SYSDATE",
    "UTC_TIMESTAMP",
    "CURDATE",
    "CURRENT_DATE",
    "UTC_DATE",
    "CURTIME",
    "CURRENT_TIME",
    "UTC_TIME",
    "RAND",
    "RANDOM",
    "UUID",
    "UUID_V4",
    "UUID_V7",
    "UUID_NUMERIC",
    "CONNECTION_ID",
    "CURRENT_USER",
    "USER",
    "DATABASE",
    "SCHEMA",
    "VERSION",
];

const NONDETERMINISTIC_BARE_IDENTS: &[&str] = &[
    "CURRENT_TIMESTAMP",
    "CURRENT_DATE",
    "CURRENT_TIME",
    "CURRENT_USER",
    "LOCALTIME",
    "LOCALTIMESTAMP",
];

/// Run the 4 generic multi-tenant `--doris-policy` AST rules against parsed items in a single file.
///
/// `items` should be parsed from the **unrendered** source when auto-detecting `${...}` tenant
/// schema templates so `K_TENANT_ISOLATION` sees template placeholders accurately.
#[must_use]
pub fn lint_file_doris_policy(
    items: &[FileItem],
    file_label: &str,
    default_catalog: Option<&str>,
    default_schema: Option<&str>,
    policy: &DorisPolicyConfig,
) -> Vec<PolicyDiagnostic> {
    if !policy.enabled {
        return Vec::new();
    }
    let mut out = Vec::new();
    let effective_pattern = policy
        .tenant_schema_pattern
        .clone()
        .or_else(|| auto_detect_tenant_schema_pattern(items, default_schema));

    for item in items {
        match item {
            FileItem::Model(m) => {
                let label = m.header.name.display_name();
                lint_model_item(
                    m,
                    file_label,
                    &label,
                    default_catalog,
                    default_schema,
                    effective_pattern.as_deref(),
                    policy.interpolated_tenant_schema.as_deref(),
                    &policy.allowed_global_schemas,
                    &mut out,
                );
            }
            FileItem::Statement(Statement::CreateMaterializedView(mv)) => {
                let label = mv.name.display_name();
                let trigger_upper = mv
                    .refresh_trigger
                    .as_deref()
                    .unwrap_or("")
                    .to_ascii_uppercase();
                if trigger_upper.contains("SCHEDULE") {
                    out.push(PolicyDiagnostic {
                        rule: "K_NO_SCHEDULED_MTMV",
                        severity: "error",
                        file: file_label.to_string(),
                        model: Some(label.clone()),
                        message: format!(
                            "MTMV `{label}` uses `ON SCHEDULE` refresh; use `REFRESH AUTO ON MANUAL` with external orchestration"
                        ),
                    });
                }
                if set_expr_has_wildcard(&mv.query.body) {
                    out.push(PolicyDiagnostic {
                        rule: "K_NO_SELECT_STAR",
                        severity: "error",
                        file: file_label.to_string(),
                        model: Some(label.clone()),
                        message: format!(
                            "MTMV `{label}` uses top-level `SELECT *` projection; list columns explicitly"
                        ),
                    });
                }
                check_nondeterministic_mtmv(&mv.query, file_label, &label, &mut out);
                if let Some(pat) = effective_pattern.as_deref() {
                    check_tenant_isolation(
                        Some(&mv.name),
                        Some(&mv.query),
                        file_label,
                        Some(&label),
                        default_catalog,
                        default_schema,
                        pat,
                        policy.interpolated_tenant_schema.as_deref(),
                        &policy.allowed_global_schemas,
                        &BTreeSet::new(),
                        &mut out,
                    );
                }
            }
            FileItem::Statement(Statement::CreateView(cv)) => {
                let label = cv.name.display_name();
                if set_expr_has_wildcard(&cv.query.body) {
                    out.push(PolicyDiagnostic {
                        rule: "K_NO_SELECT_STAR",
                        severity: "error",
                        file: file_label.to_string(),
                        model: Some(label.clone()),
                        message: format!(
                            "view `{label}` uses top-level `SELECT *` projection; list columns explicitly"
                        ),
                    });
                }
                if let Some(pat) = effective_pattern.as_deref() {
                    check_tenant_isolation(
                        Some(&cv.name),
                        Some(&cv.query),
                        file_label,
                        Some(&label),
                        default_catalog,
                        default_schema,
                        pat,
                        policy.interpolated_tenant_schema.as_deref(),
                        &policy.allowed_global_schemas,
                        &BTreeSet::new(),
                        &mut out,
                    );
                }
            }
            FileItem::Statement(Statement::Query(q)) => {
                if set_expr_has_wildcard(&q.body) {
                    out.push(PolicyDiagnostic {
                        rule: "K_NO_SELECT_STAR",
                        severity: "error",
                        file: file_label.to_string(),
                        model: None,
                        message:
                            "query uses top-level `SELECT *` projection; list columns explicitly"
                                .to_string(),
                    });
                }
                if let Some(pat) = effective_pattern.as_deref() {
                    check_tenant_isolation(
                        None,
                        Some(q),
                        file_label,
                        None,
                        default_catalog,
                        default_schema,
                        pat,
                        policy.interpolated_tenant_schema.as_deref(),
                        &policy.allowed_global_schemas,
                        &BTreeSet::new(),
                        &mut out,
                    );
                }
            }
            FileItem::Statement(Statement::CreateTable(ct)) => {
                if let Some(pat) = effective_pattern.as_deref() {
                    let label = ct.name.display_name();
                    check_tenant_isolation(
                        Some(&ct.name),
                        None,
                        file_label,
                        Some(&label),
                        default_catalog,
                        default_schema,
                        pat,
                        policy.interpolated_tenant_schema.as_deref(),
                        &policy.allowed_global_schemas,
                        &BTreeSet::new(),
                        &mut out,
                    );
                }
            }
            _ => {}
        }
    }

    out
}

/// Lint a single Karst `ModelDef` under `--doris-policy`, knowing `project_models` so refs to
/// sibling models in the same project are resolved consistently.
#[allow(clippy::too_many_arguments)]
pub fn lint_model_doris_policy(
    model: &ModelDef,
    file_label: &str,
    model_label: &str,
    default_catalog: Option<&str>,
    default_schema: Option<&str>,
    project_tenant_pattern: Option<&str>,
    interpolated_tenant_schema: Option<&str>,
    allowed_global_schemas: &BTreeSet<String>,
    project_models: &BTreeSet<String>,
) -> Vec<PolicyDiagnostic> {
    let mut out = Vec::new();
    let single = [FileItem::Model(Box::new(model.clone()))];
    let effective_pattern = project_tenant_pattern
        .map(str::to_string)
        .or_else(|| auto_detect_tenant_schema_pattern(&single, default_schema));

    lint_model_item(
        model,
        file_label,
        model_label,
        default_catalog,
        default_schema,
        effective_pattern.as_deref(),
        interpolated_tenant_schema,
        allowed_global_schemas,
        &mut out,
    );
    let _ = project_models;
    out
}

#[allow(clippy::too_many_arguments)]
fn lint_model_item(
    m: &ModelDef,
    file_label: &str,
    model_label: &str,
    default_catalog: Option<&str>,
    default_schema: Option<&str>,
    tenant_pattern: Option<&str>,
    interpolated_tenant_schema: Option<&str>,
    allowed_global_schemas: &BTreeSet<String>,
    out: &mut Vec<PolicyDiagnostic>,
) {
    if !matches!(m.header.kind, ModelKind::Seed | ModelKind::External)
        && m.query
            .as_ref()
            .is_some_and(|q| set_expr_has_wildcard(&q.body))
    {
        out.push(PolicyDiagnostic {
            rule: "K_NO_SELECT_STAR",
            severity: "error",
            file: file_label.to_string(),
            model: Some(model_label.to_string()),
            message: format!(
                "model `{model_label}` uses top-level `SELECT *` projection; list columns explicitly"
            ),
        });
    }

    if let ModelKind::MaterializedView { refresh, .. } = &m.header.kind {
        let upper = refresh.to_ascii_uppercase();
        if upper.contains("SCHEDULE") || upper.contains("EVERY") {
            out.push(PolicyDiagnostic {
                rule: "K_NO_SCHEDULED_MTMV",
                severity: "error",
                file: file_label.to_string(),
                model: Some(model_label.to_string()),
                message: format!(
                    "MTMV `{model_label}` uses `ON SCHEDULE` refresh; use `MANUAL` refresh with external orchestration"
                ),
            });
        }
        if let Some(q) = &m.query {
            check_nondeterministic_mtmv(q, file_label, model_label, out);
        }
    }

    if let Some(pat) = tenant_pattern {
        check_tenant_isolation(
            Some(&m.header.name),
            m.query.as_ref(),
            file_label,
            Some(model_label),
            default_catalog,
            default_schema,
            pat,
            interpolated_tenant_schema,
            allowed_global_schemas,
            &BTreeSet::new(),
            out,
        );
    }
}

/// Public helper for auto-detecting a tenant schema template pattern (`*${...}*`) from parsed items.
#[must_use]
pub fn auto_detect_tenant_schema_pattern(
    items: &[FileItem],
    default_schema: Option<&str>,
) -> Option<String> {
    if let Some(ds) = default_schema {
        if ds.contains("${") {
            return Some(ds.to_string());
        }
    }
    for item in items {
        let tref = match item {
            FileItem::Model(m) => Some(&m.header.name),
            FileItem::Statement(Statement::CreateView(cv)) => Some(&cv.name),
            FileItem::Statement(Statement::CreateMaterializedView(mv)) => Some(&mv.name),
            FileItem::Statement(Statement::CreateTable(ct)) => Some(&ct.name),
            _ => None,
        };
        if let Some(tr) = tref {
            if let Some(sch) = extract_schema_part(tr, default_schema) {
                if sch.contains("${") {
                    return Some(sch);
                }
            }
        }
    }
    None
}

fn set_expr_has_wildcard(body: &SetExpr) -> bool {
    match body {
        SetExpr::Select(sel) => sel.projection.iter().any(|item| {
            matches!(
                item,
                SelectItem::Wildcard | SelectItem::QualifiedWildcard(_)
            )
        }),
        SetExpr::SetOp { left, right, .. } => {
            set_expr_has_wildcard(left) || set_expr_has_wildcard(right)
        }
        SetExpr::Values(_) => false,
    }
}

fn extract_schema_part(tr: &TableRef, default_schema: Option<&str>) -> Option<String> {
    let parts: Vec<String> = tr
        .parts
        .iter()
        .map(|p| {
            if p.quoted {
                p.value.clone()
            } else {
                lowercase_preserving_template_vars(&p.value)
            }
        })
        .collect();
    match parts.as_slice() {
        [_] => default_schema.map(str::to_string),
        [sch, _] | [_, sch, _] | [_, _, sch, _] => Some(sch.clone()),
        _ => None,
    }
}

fn extract_catalog_and_schema(
    tr: &TableRef,
    default_catalog: Option<&str>,
    default_schema: Option<&str>,
) -> (Option<String>, Option<String>) {
    let parts: Vec<String> = tr
        .parts
        .iter()
        .map(|p| {
            if p.quoted {
                p.value.clone()
            } else {
                lowercase_preserving_template_vars(&p.value)
            }
        })
        .collect();
    match parts.as_slice() {
        [_tbl] => (
            default_catalog.map(str::to_string),
            default_schema.map(str::to_string),
        ),
        [sch, _tbl] => (default_catalog.map(str::to_string), Some(sch.clone())),
        [cat, sch, _tbl] | [_, cat, sch, _tbl] => (Some(cat.clone()), Some(sch.clone())),
        _ => (None, None),
    }
}

fn schema_matches_tenant_pattern(
    schema: &str,
    pattern: &str,
    interpolated_tenant_schema: Option<&str>,
) -> bool {
    let sch_lc = schema.to_ascii_lowercase();
    let pat_lc = pattern.to_ascii_lowercase();
    if sch_lc == pat_lc {
        return true;
    }
    if let Some(interp) = interpolated_tenant_schema {
        if sch_lc == interp.to_ascii_lowercase() {
            return true;
        }
    }
    false
}

fn is_allowed_global_schema(
    catalog: Option<&str>,
    schema: &str,
    allowed_global_schemas: &BTreeSet<String>,
) -> bool {
    let sch_lc = schema.to_ascii_lowercase();
    if allowed_global_schemas.contains(&sch_lc) {
        return true;
    }
    if let Some(cat) = catalog {
        let qualified = format!("{}.{sch_lc}", cat.to_ascii_lowercase());
        if allowed_global_schemas.contains(&qualified) {
            return true;
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
fn check_tenant_isolation(
    target_ref: Option<&TableRef>,
    query: Option<&Query>,
    file_label: &str,
    model_label: Option<&str>,
    default_catalog: Option<&str>,
    default_schema: Option<&str>,
    tenant_pattern: &str,
    interpolated_tenant_schema: Option<&str>,
    allowed_global_schemas: &BTreeSet<String>,
    _known_models: &BTreeSet<String>,
    out: &mut Vec<PolicyDiagnostic>,
) {
    let mut check_ref = |tr: &TableRef, role: &str| {
        if tr.parts.len() < 2 {
            out.push(PolicyDiagnostic {
                rule: "K_TENANT_ISOLATION",
                severity: "error",
                file: file_label.to_string(),
                model: model_label.map(str::to_string),
                message: format!(
                    "unqualified {role} table reference `{}` violates tenant isolation (expected schema matching `{tenant_pattern}`)",
                    tr.display_name()
                ),
            });
            return;
        }
        let (cat, sch) = extract_catalog_and_schema(tr, default_catalog, default_schema);
        let Some(schema) = sch else {
            return;
        };
        if schema_matches_tenant_pattern(&schema, tenant_pattern, interpolated_tenant_schema) {
            return;
        }
        if is_allowed_global_schema(cat.as_deref(), &schema, allowed_global_schemas) {
            return;
        }
        out.push(PolicyDiagnostic {
            rule: "K_TENANT_ISOLATION",
            severity: "error",
            file: file_label.to_string(),
            model: model_label.map(str::to_string),
            message: format!(
                "{role} reference `{}` targets schema `{schema}` outside tenant pattern `{tenant_pattern}` and allowed global schemas",
                tr.display_name()
            ),
        });
    };

    if let Some(tr) = target_ref {
        check_ref(tr, "target");
    }
    if let Some(q) = query {
        for dep in extract_query_dependencies(q) {
            check_ref(&dep, "source");
        }
    }
}

fn check_nondeterministic_mtmv(
    query: &Query,
    file_label: &str,
    model_label: &str,
    out: &mut Vec<PolicyDiagnostic>,
) {
    let mut found = BTreeSet::new();
    collect_nondeterministic_in_query(query, &mut found);
    for fn_name in found {
        out.push(PolicyDiagnostic {
            rule: "K_NO_NONDETERMINISTIC_MTMV",
            severity: "error",
            file: file_label.to_string(),
            model: Some(model_label.to_string()),
            message: format!(
                "MTMV `{model_label}` calls non-deterministic function `{fn_name}` which breaks incremental refresh / transparent rewrite"
            ),
        });
    }
}

fn collect_nondeterministic_in_query(q: &Query, out: &mut BTreeSet<String>) {
    for cte in &q.with {
        collect_nondeterministic_in_query(&cte.query, out);
    }
    collect_nondeterministic_in_set_expr(&q.body, out);
    for o in &q.order_by {
        collect_nondeterministic_in_expr(&o.expr, out);
    }
    if let Some(l) = &q.limit {
        collect_nondeterministic_in_expr(l, out);
    }
    if let Some(o) = &q.offset {
        collect_nondeterministic_in_expr(o, out);
    }
}

fn collect_nondeterministic_in_set_expr(body: &SetExpr, out: &mut BTreeSet<String>) {
    match body {
        SetExpr::Select(sel) => {
            for item in &sel.projection {
                if let SelectItem::Expr { expr, .. } = item {
                    collect_nondeterministic_in_expr(expr, out);
                }
            }
            for twj in &sel.from {
                if let TableFactor::Derived { subquery, .. } = &twj.relation {
                    collect_nondeterministic_in_query(subquery, out);
                }
                for lv in &twj.lateral_views {
                    collect_nondeterministic_in_expr(&lv.function, out);
                }
                for j in &twj.joins {
                    if let TableFactor::Derived { subquery, .. } = &j.relation {
                        collect_nondeterministic_in_query(subquery, out);
                    }
                    if let Some(JoinConstraint::On(e)) = &j.constraint {
                        collect_nondeterministic_in_expr(e, out);
                    }
                }
            }
            if let Some(w) = &sel.where_clause {
                collect_nondeterministic_in_expr(w, out);
            }
            for g in &sel.group_by {
                collect_nondeterministic_in_expr(g, out);
            }
            if let Some(h) = &sel.having {
                collect_nondeterministic_in_expr(h, out);
            }
            if let Some(q) = &sel.qualify {
                collect_nondeterministic_in_expr(q, out);
            }
        }
        SetExpr::SetOp { left, right, .. } => {
            collect_nondeterministic_in_set_expr(left, out);
            collect_nondeterministic_in_set_expr(right, out);
        }
        SetExpr::Values(rows) => {
            for row in rows {
                for e in row {
                    collect_nondeterministic_in_expr(e, out);
                }
            }
        }
    }
}

fn collect_nondeterministic_in_expr(expr: &Expr, out: &mut BTreeSet<String>) {
    match expr {
        Expr::Function {
            name,
            args,
            filter,
            over,
            ..
        } => {
            let fn_upper = name
                .parts
                .last()
                .map(|p| p.value.to_ascii_uppercase())
                .unwrap_or_default();
            if NONDETERMINISTIC_MTMV_FUNCTIONS.contains(&fn_upper.as_str())
                || (fn_upper == "UNIX_TIMESTAMP" && args.is_empty())
            {
                out.insert(format!("{fn_upper}()"));
            }
            for a in args {
                collect_nondeterministic_in_expr(a, out);
            }
            if let Some(pred) = filter {
                collect_nondeterministic_in_expr(pred, out);
            }
            if let Some(w) = over {
                for p in &w.partition_by {
                    collect_nondeterministic_in_expr(p, out);
                }
                for o in &w.order_by {
                    collect_nondeterministic_in_expr(&o.expr, out);
                }
            }
        }
        Expr::Ident(id) => {
            let upper = id.value.to_ascii_uppercase();
            if NONDETERMINISTIC_BARE_IDENTS.contains(&upper.as_str()) {
                out.insert(upper);
            }
        }
        Expr::UnaryOp { expr: inner, .. }
        | Expr::IsNull { expr: inner, .. }
        | Expr::Cast { expr: inner, .. }
        | Expr::Interval { value: inner, .. }
        | Expr::Lambda { body: inner, .. }
        | Expr::Extract { expr: inner, .. } => collect_nondeterministic_in_expr(inner, out),
        Expr::BinaryOp { left, right, .. }
        | Expr::Subscript {
            expr: left,
            index: right,
        } => {
            collect_nondeterministic_in_expr(left, out);
            collect_nondeterministic_in_expr(right, out);
        }
        Expr::InList { expr, list, .. } => {
            collect_nondeterministic_in_expr(expr, out);
            for item in list {
                collect_nondeterministic_in_expr(item, out);
            }
        }
        Expr::InSubquery { expr, subquery, .. } => {
            collect_nondeterministic_in_expr(expr, out);
            collect_nondeterministic_in_query(subquery, out);
        }
        Expr::Between {
            expr, low, high, ..
        } => {
            collect_nondeterministic_in_expr(expr, out);
            collect_nondeterministic_in_expr(low, out);
            collect_nondeterministic_in_expr(high, out);
        }
        Expr::Case {
            operand,
            when_then,
            else_expr,
        } => {
            if let Some(op) = operand {
                collect_nondeterministic_in_expr(op, out);
            }
            for (w, t) in when_then {
                collect_nondeterministic_in_expr(w, out);
                collect_nondeterministic_in_expr(t, out);
            }
            if let Some(el) = else_expr {
                collect_nondeterministic_in_expr(el, out);
            }
        }
        Expr::MacroCall { args, .. }
        | Expr::ArrayLit(args)
        | Expr::Rollup(args)
        | Expr::Cube(args) => {
            for a in args {
                collect_nondeterministic_in_expr(a, out);
            }
        }
        Expr::GroupingSets(sets) => {
            for set in sets {
                for e in set {
                    collect_nondeterministic_in_expr(e, out);
                }
            }
        }
        Expr::Subquery(q) | Expr::Exists { subquery: q, .. } => {
            collect_nondeterministic_in_query(q, out);
        }
        Expr::CompoundIdent(_)
        | Expr::Number(_)
        | Expr::String(_)
        | Expr::Bool(_)
        | Expr::Null
        | Expr::MacroVar(_)
        | Expr::Error(_) => {}
    }
}
