//! Built-in and custom `AUDIT (...)` SQL compiler and runner.

use karst_adapter_doris::SqlExecutor;
use karst_syntax::ast::{
    AuditDef, Expr, FileItem, Query, Select, SetExpr, Statement, TableFactor, TableRef,
};
use karst_syntax::format_file;
use karst_syntax::parse_query;
use karst_syntax::token::TriviaStore;
use karst_syntax::Span;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditOutcome {
    pub audit_expr: String,
    pub sql: String,
    pub passed: bool,
    pub failing_rows: usize,
    pub sample_rows: Vec<Vec<Option<String>>>,
}

/// Compile a built-in or custom `AUDIT` invocation into a SELECT query that returns
/// violating rows (0 rows = audit passed).
pub fn compile_audit_sql(
    physical_table: &str,
    audit_expr: &str,
    custom_audits: &[AuditDef],
) -> Result<String, String> {
    let (name, args) = parse_audit_call(audit_expr)?;
    let lower = name.to_ascii_lowercase();

    match lower.as_str() {
        "not_null" => {
            if args.is_empty() {
                return Err("audit `not_null` requires at least 1 column argument".to_string());
            }
            let preds: Vec<String> = args.iter().map(|c| format!("{c} IS NULL")).collect();
            Ok(format!(
                "SELECT * FROM {physical_table} WHERE {} LIMIT 10;",
                preds.join(" OR ")
            ))
        }
        "unique_values" => {
            if args.is_empty() {
                return Err(
                    "audit `unique_values` requires at least 1 column argument".to_string(),
                );
            }
            let cols = args.join(", ");
            Ok(format!(
                "SELECT {cols}, COUNT(*) AS _cnt FROM {physical_table} GROUP BY {cols} HAVING COUNT(*) > 1 LIMIT 10;"
            ))
        }
        "accepted_values" => {
            if args.len() < 2 {
                return Err(
                    "audit `accepted_values` requires `(column, val1, ...)`".to_string(),
                );
            }
            let col = &args[0];
            let allowed = args[1..].join(", ");
            Ok(format!(
                "SELECT * FROM {physical_table} WHERE {col} IS NOT NULL AND {col} NOT IN ({allowed}) LIMIT 10;"
            ))
        }
        "positive_values" => {
            if args.len() != 1 {
                return Err("audit `positive_values` requires `(column)`".to_string());
            }
            let col = &args[0];
            Ok(format!(
                "SELECT * FROM {physical_table} WHERE {col} <= 0 LIMIT 10;"
            ))
        }
        "non_negative_values" => {
            if args.len() != 1 {
                return Err("audit `non_negative_values` requires `(column)`".to_string());
            }
            let col = &args[0];
            Ok(format!(
                "SELECT * FROM {physical_table} WHERE {col} < 0 LIMIT 10;"
            ))
        }
        "not_empty" => Ok(format!(
            "SELECT 1 AS _empty_violation FROM (SELECT COUNT(*) AS _c FROM {physical_table}) _t WHERE _c = 0;"
        )),
        _ => {
            let def = custom_audits
                .iter()
                .find(|a| a.name.value.eq_ignore_ascii_case(&name))
                .ok_or_else(|| format!("unknown audit `{audit_expr}`"))?;

            compile_custom_audit_query(def, physical_table, &args)
        }
    }
}

/// Compile and execute an audit against `physical_table` using `exec`.
pub fn run_audit(
    exec: &mut dyn SqlExecutor,
    physical_table: &str,
    audit_expr: &str,
    custom_audits: &[AuditDef],
    comment_prefix: &str,
) -> Result<AuditOutcome, String> {
    let sql = compile_audit_sql(physical_table, audit_expr, custom_audits)?;
    let full_sql = if comment_prefix.is_empty() {
        sql.clone()
    } else {
        format!("{comment_prefix}\n{sql}")
    };
    let res = exec.execute(&full_sql)?;
    let failing_rows = res.rows.len();
    let sample_rows = res.rows.into_iter().take(10).collect();
    Ok(AuditOutcome {
        audit_expr: audit_expr.to_string(),
        sql,
        passed: failing_rows == 0,
        failing_rows,
        sample_rows,
    })
}

fn compile_custom_audit_query(
    def: &AuditDef,
    physical_table: &str,
    args: &[String],
) -> Result<String, String> {
    if !def.args.is_empty() && def.args.len() != args.len() {
        return Err(format!(
            "audit `{}` expected {} argument(s), got {}",
            def.name.value,
            def.args.len(),
            args.len()
        ));
    }

    let mut arg_exprs = Vec::with_capacity(def.args.len());
    for (param, raw_val) in def.args.iter().zip(args.iter()) {
        let parsed = parse_query(&format!("SELECT {raw_val}"));
        if !parsed.diagnostics.is_empty() {
            return Err(format!(
                "invalid audit argument `{raw_val}` for `{}`",
                def.name.value
            ));
        }
        let query = parsed
            .value
            .ok_or_else(|| format!("empty audit argument `{raw_val}`"))?;
        let expr = match query.body {
            SetExpr::Select(sel) => match sel.projection.into_iter().next() {
                Some(karst_syntax::ast::SelectItem::Expr { expr, .. }) => expr,
                _ => return Err(format!("empty audit argument `{raw_val}`")),
            },
            _ => return Err(format!("invalid audit argument `{raw_val}`")),
        };
        arg_exprs.push((param.value.to_ascii_lowercase(), expr));
    }

    let target_ref = split_table_ref(physical_table);
    let mut query = def.query.clone();
    rewrite_audit_query(&mut query, &target_ref, &arg_exprs);

    let formatted = format_file(
        &[FileItem::Statement(Statement::Query(Box::new(query)))],
        &TriviaStore::default(),
    );
    Ok(formatted.trim().to_string())
}

fn split_table_ref(fqn: &str) -> TableRef {
    let parts: Vec<karst_syntax::ast::Ident> = fqn
        .split('.')
        .map(|s| karst_syntax::ast::Ident::new(s.trim(), false, Span::default()))
        .collect();
    TableRef {
        parts,
        span: Span::default(),
    }
}

fn rewrite_audit_query(query: &mut Query, target_ref: &TableRef, arg_exprs: &[(String, Expr)]) {
    for cte in &mut query.with {
        rewrite_audit_query(&mut cte.query, target_ref, arg_exprs);
    }
    rewrite_audit_set_expr(&mut query.body, target_ref, arg_exprs);
}

fn rewrite_audit_set_expr(
    set_expr: &mut SetExpr,
    target_ref: &TableRef,
    arg_exprs: &[(String, Expr)],
) {
    match set_expr {
        SetExpr::Select(sel) => rewrite_audit_select(sel, target_ref, arg_exprs),
        SetExpr::SetOp { left, right, .. } => {
            rewrite_audit_set_expr(left, target_ref, arg_exprs);
            rewrite_audit_set_expr(right, target_ref, arg_exprs);
        }
        SetExpr::Values(rows) => {
            for row in rows {
                for e in row {
                    rewrite_audit_expr(e, target_ref, arg_exprs);
                }
            }
        }
    }
}

fn rewrite_audit_select(sel: &mut Select, target_ref: &TableRef, arg_exprs: &[(String, Expr)]) {
    for item in &mut sel.projection {
        if let karst_syntax::ast::SelectItem::Expr { expr, .. } = item {
            rewrite_audit_expr(expr, target_ref, arg_exprs);
        }
    }
    for twj in &mut sel.from {
        rewrite_audit_factor(&mut twj.relation, target_ref, arg_exprs);
        for j in &mut twj.joins {
            rewrite_audit_factor(&mut j.relation, target_ref, arg_exprs);
            if let Some(karst_syntax::ast::JoinConstraint::On(e)) = &mut j.constraint {
                rewrite_audit_expr(e, target_ref, arg_exprs);
            }
        }
    }
    if let Some(w) = &mut sel.where_clause {
        rewrite_audit_expr(w, target_ref, arg_exprs);
    }
    if let Some(h) = &mut sel.having {
        rewrite_audit_expr(h, target_ref, arg_exprs);
    }
    if let Some(q) = &mut sel.qualify {
        rewrite_audit_expr(q, target_ref, arg_exprs);
    }
}

fn rewrite_audit_factor(
    factor: &mut TableFactor,
    target_ref: &TableRef,
    arg_exprs: &[(String, Expr)],
) {
    match factor {
        TableFactor::Table {
            name,
            branch,
            time_travel,
            ..
        } => {
            if name.display_name().eq_ignore_ascii_case("@this_model") {
                *name = target_ref.clone();
                *branch = None;
                *time_travel = None;
            }
        }
        TableFactor::Derived { subquery, .. } => {
            rewrite_audit_query(subquery, target_ref, arg_exprs);
        }
    }
}

fn rewrite_audit_expr(expr: &mut Expr, target_ref: &TableRef, arg_exprs: &[(String, Expr)]) {
    match expr {
        Expr::MacroVar(id) => {
            let key = id.value.to_ascii_lowercase();
            if let Some((_, repl)) = arg_exprs.iter().find(|(k, _)| *k == key) {
                *expr = repl.clone();
            }
        }
        Expr::UnaryOp { expr: inner, .. } | Expr::IsNull { expr: inner, .. } => {
            rewrite_audit_expr(inner, target_ref, arg_exprs);
        }
        Expr::BinaryOp { left, right, .. } => {
            rewrite_audit_expr(left, target_ref, arg_exprs);
            rewrite_audit_expr(right, target_ref, arg_exprs);
        }
        Expr::InList {
            expr: inner, list, ..
        } => {
            rewrite_audit_expr(inner, target_ref, arg_exprs);
            for item in list {
                rewrite_audit_expr(item, target_ref, arg_exprs);
            }
        }
        Expr::InSubquery {
            expr: inner,
            subquery,
            ..
        } => {
            rewrite_audit_expr(inner, target_ref, arg_exprs);
            rewrite_audit_query(subquery, target_ref, arg_exprs);
        }
        Expr::Between {
            expr: inner,
            low,
            high,
            ..
        } => {
            rewrite_audit_expr(inner, target_ref, arg_exprs);
            rewrite_audit_expr(low, target_ref, arg_exprs);
            rewrite_audit_expr(high, target_ref, arg_exprs);
        }
        Expr::Case {
            operand,
            when_then,
            else_expr,
        } => {
            if let Some(op) = operand {
                rewrite_audit_expr(op, target_ref, arg_exprs);
            }
            for (w, t) in when_then {
                rewrite_audit_expr(w, target_ref, arg_exprs);
                rewrite_audit_expr(t, target_ref, arg_exprs);
            }
            if let Some(el) = else_expr {
                rewrite_audit_expr(el, target_ref, arg_exprs);
            }
        }
        Expr::Cast { expr: inner, .. } | Expr::Extract { expr: inner, .. } => {
            rewrite_audit_expr(inner, target_ref, arg_exprs);
        }
        Expr::Function { args, filter, .. } => {
            for a in args {
                rewrite_audit_expr(a, target_ref, arg_exprs);
            }
            if let Some(pred) = filter {
                rewrite_audit_expr(pred, target_ref, arg_exprs);
            }
        }
        Expr::MacroCall { args, .. } | Expr::ArrayLit(args) => {
            for a in args {
                rewrite_audit_expr(a, target_ref, arg_exprs);
            }
        }
        Expr::Subquery(sub) | Expr::Exists { subquery: sub, .. } => {
            rewrite_audit_query(sub, target_ref, arg_exprs);
        }
        _ => {}
    }
}

fn parse_audit_call(raw: &str) -> Result<(String, Vec<String>), String> {
    let trimmed = raw.trim();
    if let Some(open) = trimmed.find('(') {
        if !trimmed.ends_with(')') {
            return Err(format!("malformed audit expression `{raw}`"));
        }
        let name = trimmed[..open].trim().to_string();
        let inner = &trimmed[open + 1..trimmed.len() - 1];
        let args = split_args_outside_quotes(inner);
        Ok((name, args))
    } else if !trimmed.is_empty() {
        Ok((trimmed.to_string(), Vec::new()))
    } else {
        Err("empty audit expression".to_string())
    }
}

fn split_args_outside_quotes(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut paren = 0usize;
    let mut start = 0usize;

    for (idx, ch) in input.char_indices() {
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '(' if !in_single && !in_double => paren += 1,
            ')' if !in_single && !in_double => paren = paren.saturating_sub(1),
            ',' if !in_single && !in_double && paren == 0 => {
                let part = input[start..idx].trim();
                if !part.is_empty() {
                    out.push(part.to_string());
                }
                start = idx + 1;
            }
            _ => {}
        }
    }
    let tail = input[start..].trim();
    if !tail.is_empty() {
        out.push(tail.to_string());
    }
    out
}
