//! CTE-aware upstream table dependency extraction.

use std::collections::HashSet;

use karst_syntax::ast::{
    Expr, FileItem, Query, Select, SetExpr, Statement, TableFactor, TableRef, TableWithJoins,
};

#[must_use]
pub fn extract_file_dependencies(items: &[FileItem]) -> Vec<TableRef> {
    let mut seen_keys = HashSet::new();
    let mut deps = Vec::new();
    for item in items {
        let query = match item {
            FileItem::Model(m) => m.query.as_ref(),
            FileItem::Audit(a) => Some(&a.query),
            FileItem::Statement(Statement::Query(q)) => Some(q.as_ref()),
            FileItem::Statement(Statement::Insert(ins)) => Some(&ins.source),
            FileItem::Statement(Statement::CreateView(cv)) => Some(&cv.query),
            FileItem::Statement(Statement::CreateMaterializedView(mv)) => Some(&mv.query),
            FileItem::Statement(
                Statement::CreateTable(_)
                | Statement::RefreshMaterializedView(_)
                | Statement::AlterTableBranch(_)
                | Statement::AdminDdl { .. }
                | Statement::Error(_),
            )
            | FileItem::Macro(_)
            | FileItem::Error(_) => None,
        };
        if let Some(q) = query {
            for dep in extract_query_dependencies(q) {
                let key = dep.display_name().to_ascii_lowercase();
                if seen_keys.insert(key) {
                    deps.push(dep);
                }
            }
        }
    }
    deps
}

#[must_use]
pub fn extract_query_dependencies(query: &Query) -> Vec<TableRef> {
    let mut collector = DepCollector::default();
    let base_ctes = HashSet::new();
    collector.visit_query(query, &base_ctes);
    collector.deps
}

#[derive(Default)]
struct DepCollector {
    seen: HashSet<String>,
    deps: Vec<TableRef>,
}

impl DepCollector {
    fn push_table(&mut self, tr: &TableRef) {
        let key = tr.display_name().to_ascii_lowercase();
        if self.seen.insert(key) {
            self.deps.push(tr.clone());
        }
    }

    fn visit_query(&mut self, query: &Query, outer_ctes: &HashSet<String>) {
        let mut active_ctes = outer_ctes.clone();
        for cte in &query.with {
            // Prior CTEs are visible inside subsequent CTE definitions;
            // the CTE's own name is added afterwards (unless recursive self-ref,
            // which we also exclude once defined for non-recursive/recursive alike).
            let cte_name = cte.name.value.to_ascii_lowercase();
            let mut inner_ctes = active_ctes.clone();
            inner_ctes.insert(cte_name.clone());
            self.visit_query(&cte.query, &inner_ctes);
            active_ctes.insert(cte_name);
        }

        self.visit_set_expr(&query.body, &active_ctes);
        for ord in &query.order_by {
            self.visit_expr(&ord.expr, &active_ctes);
        }
        if let Some(lim) = &query.limit {
            self.visit_expr(lim, &active_ctes);
        }
        if let Some(off) = &query.offset {
            self.visit_expr(off, &active_ctes);
        }
    }

    fn visit_set_expr(&mut self, body: &SetExpr, ctes: &HashSet<String>) {
        match body {
            SetExpr::Select(sel) => self.visit_select(sel, ctes),
            SetExpr::SetOp { left, right, .. } => {
                self.visit_set_expr(left, ctes);
                self.visit_set_expr(right, ctes);
            }
            SetExpr::Values(rows) => {
                for row in rows {
                    for e in row {
                        self.visit_expr(e, ctes);
                    }
                }
            }
        }
    }

    fn visit_select(&mut self, sel: &Select, ctes: &HashSet<String>) {
        for item in &sel.projection {
            if let karst_syntax::ast::SelectItem::Expr { expr, .. } = item {
                self.visit_expr(expr, ctes);
            }
        }
        for twj in &sel.from {
            self.visit_table_with_joins(twj, ctes);
        }
        if let Some(w) = &sel.where_clause {
            self.visit_expr(w, ctes);
        }
        for g in &sel.group_by {
            self.visit_expr(g, ctes);
        }
        if let Some(h) = &sel.having {
            self.visit_expr(h, ctes);
        }
        if let Some(q) = &sel.qualify {
            self.visit_expr(q, ctes);
        }
    }

    fn visit_table_with_joins(&mut self, twj: &TableWithJoins, ctes: &HashSet<String>) {
        self.visit_table_factor(&twj.relation, ctes);
        for lv in &twj.lateral_views {
            self.visit_expr(&lv.function, ctes);
        }
        for j in &twj.joins {
            self.visit_table_factor(&j.relation, ctes);
            if let Some(karst_syntax::ast::JoinConstraint::On(e)) = &j.constraint {
                self.visit_expr(e, ctes);
            }
        }
    }

    fn visit_table_factor(&mut self, tf: &TableFactor, ctes: &HashSet<String>) {
        match tf {
            TableFactor::Table { name, .. } => {
                if name.parts.len() == 1 && ctes.contains(&name.parts[0].value.to_ascii_lowercase())
                {
                    return;
                }
                self.push_table(name);
            }
            TableFactor::Derived { subquery, .. } => {
                self.visit_query(subquery, ctes);
            }
        }
    }

    fn visit_expr(&mut self, expr: &Expr, ctes: &HashSet<String>) {
        match expr {
            Expr::UnaryOp { expr, .. }
            | Expr::IsNull { expr, .. }
            | Expr::Cast { expr, .. }
            | Expr::Interval { value: expr, .. } => self.visit_expr(expr, ctes),
            Expr::BinaryOp { left, right, .. }
            | Expr::Subscript {
                expr: left,
                index: right,
            } => {
                self.visit_expr(left, ctes);
                self.visit_expr(right, ctes);
            }
            Expr::InList { expr, list, .. } => {
                self.visit_expr(expr, ctes);
                for item in list {
                    self.visit_expr(item, ctes);
                }
            }
            Expr::InSubquery { expr, subquery, .. } => {
                self.visit_expr(expr, ctes);
                self.visit_query(subquery, ctes);
            }
            Expr::Between {
                expr, low, high, ..
            } => {
                self.visit_expr(expr, ctes);
                self.visit_expr(low, ctes);
                self.visit_expr(high, ctes);
            }
            Expr::Case {
                operand,
                when_then,
                else_expr,
            } => {
                if let Some(op) = operand {
                    self.visit_expr(op, ctes);
                }
                for (w, t) in when_then {
                    self.visit_expr(w, ctes);
                    self.visit_expr(t, ctes);
                }
                if let Some(el) = else_expr {
                    self.visit_expr(el, ctes);
                }
            }
            Expr::Function {
                args, filter, over, ..
            } => {
                for a in args {
                    self.visit_expr(a, ctes);
                }
                if let Some(pred) = filter {
                    self.visit_expr(pred, ctes);
                }
                if let Some(w) = over {
                    for p in &w.partition_by {
                        self.visit_expr(p, ctes);
                    }
                    for o in &w.order_by {
                        self.visit_expr(&o.expr, ctes);
                    }
                }
            }
            Expr::Lambda { body, .. } | Expr::Extract { expr: body, .. } => {
                self.visit_expr(body, ctes)
            }
            Expr::MacroCall { args, .. }
            | Expr::ArrayLit(args)
            | Expr::Rollup(args)
            | Expr::Cube(args) => {
                for a in args {
                    self.visit_expr(a, ctes);
                }
            }
            Expr::GroupingSets(sets) => {
                for set in sets {
                    for e in set {
                        self.visit_expr(e, ctes);
                    }
                }
            }
            Expr::Subquery(q) | Expr::Exists { subquery: q, .. } => {
                self.visit_query(q, ctes);
            }
            Expr::Ident(_)
            | Expr::CompoundIdent(_)
            | Expr::Number(_)
            | Expr::String(_)
            | Expr::Bool(_)
            | Expr::Null
            | Expr::MacroVar(_)
            | Expr::Error(_) => {}
        }
    }
}
