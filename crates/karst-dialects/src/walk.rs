//! Bottom-up mutable AST expression walker for `Query` trees.

use karst_syntax::ast::{Expr, JoinConstraint, Query, Select, SelectItem, SetExpr, TableFactor};

/// Traverse all expressions in `query` bottom-up, invoking `f` after visiting children.
pub fn visit_query_exprs_mut<F>(query: &mut Query, f: &mut F)
where
    F: FnMut(&mut Expr),
{
    for cte in &mut query.with {
        visit_query_exprs_mut(&mut cte.query, f);
    }
    visit_set_expr_mut(&mut query.body, f);
    for ob in &mut query.order_by {
        visit_expr_mut(&mut ob.expr, f);
    }
    if let Some(lim) = &mut query.limit {
        visit_expr_mut(lim, f);
    }
    if let Some(off) = &mut query.offset {
        visit_expr_mut(off, f);
    }
}

fn visit_set_expr_mut<F>(set_expr: &mut SetExpr, f: &mut F)
where
    F: FnMut(&mut Expr),
{
    match set_expr {
        SetExpr::Select(sel) => visit_select_mut(sel, f),
        SetExpr::SetOp { left, right, .. } => {
            visit_set_expr_mut(left, f);
            visit_set_expr_mut(right, f);
        }
        SetExpr::Values(rows) => {
            for row in rows {
                for e in row {
                    visit_expr_mut(e, f);
                }
            }
        }
    }
}

fn visit_select_mut<F>(sel: &mut Select, f: &mut F)
where
    F: FnMut(&mut Expr),
{
    for item in &mut sel.projection {
        if let SelectItem::Expr { expr, .. } = item {
            visit_expr_mut(expr, f);
        }
    }
    for twj in &mut sel.from {
        visit_table_factor_mut(&mut twj.relation, f);
        for lv in &mut twj.lateral_views {
            visit_expr_mut(&mut lv.function, f);
        }
        for j in &mut twj.joins {
            visit_table_factor_mut(&mut j.relation, f);
            if let Some(JoinConstraint::On(e)) = &mut j.constraint {
                visit_expr_mut(e, f);
            }
        }
    }
    if let Some(w) = &mut sel.where_clause {
        visit_expr_mut(w, f);
    }
    for g in &mut sel.group_by {
        visit_expr_mut(g, f);
    }
    if let Some(h) = &mut sel.having {
        visit_expr_mut(h, f);
    }
    if let Some(q) = &mut sel.qualify {
        visit_expr_mut(q, f);
    }
}

fn visit_table_factor_mut<F>(factor: &mut TableFactor, f: &mut F)
where
    F: FnMut(&mut Expr),
{
    if let TableFactor::Derived { subquery, .. } = factor {
        visit_query_exprs_mut(subquery, f);
    }
}

pub fn visit_expr_mut<F>(expr: &mut Expr, f: &mut F)
where
    F: FnMut(&mut Expr),
{
    match expr {
        Expr::Interval { value, .. } => visit_expr_mut(value, f),
        Expr::UnaryOp { expr: inner, .. }
        | Expr::IsNull { expr: inner, .. }
        | Expr::Cast { expr: inner, .. }
        | Expr::Extract { expr: inner, .. } => visit_expr_mut(inner, f),
        Expr::BinaryOp { left, right, .. } => {
            visit_expr_mut(left, f);
            visit_expr_mut(right, f);
        }
        Expr::InList {
            expr: inner, list, ..
        } => {
            visit_expr_mut(inner, f);
            for item in list {
                visit_expr_mut(item, f);
            }
        }
        Expr::InSubquery {
            expr: inner,
            subquery,
            ..
        } => {
            visit_expr_mut(inner, f);
            visit_query_exprs_mut(subquery, f);
        }
        Expr::Between {
            expr: inner,
            low,
            high,
            ..
        } => {
            visit_expr_mut(inner, f);
            visit_expr_mut(low, f);
            visit_expr_mut(high, f);
        }
        Expr::Case {
            operand,
            when_then,
            else_expr,
        } => {
            if let Some(op) = operand {
                visit_expr_mut(op, f);
            }
            for (w, t) in when_then {
                visit_expr_mut(w, f);
                visit_expr_mut(t, f);
            }
            if let Some(el) = else_expr {
                visit_expr_mut(el, f);
            }
        }
        Expr::Function {
            args, filter, over, ..
        } => {
            for a in args {
                visit_expr_mut(a, f);
            }
            if let Some(pred) = filter {
                visit_expr_mut(pred, f);
            }
            if let Some(w) = over {
                for p in &mut w.partition_by {
                    visit_expr_mut(p, f);
                }
                for ob in &mut w.order_by {
                    visit_expr_mut(&mut ob.expr, f);
                }
            }
        }
        Expr::MacroCall { args, .. }
        | Expr::ArrayLit(args)
        | Expr::Rollup(args)
        | Expr::Cube(args) => {
            for a in args {
                visit_expr_mut(a, f);
            }
        }
        Expr::GroupingSets(sets) => {
            for set in sets {
                for a in set {
                    visit_expr_mut(a, f);
                }
            }
        }
        Expr::Lambda { body, .. } => visit_expr_mut(body, f),
        Expr::Subscript { expr: inner, index } => {
            visit_expr_mut(inner, f);
            visit_expr_mut(index, f);
        }
        Expr::Subquery(sub) | Expr::Exists { subquery: sub, .. } => {
            visit_query_exprs_mut(sub, f);
        }
        _ => {}
    }

    f(expr);
}
