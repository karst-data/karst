//! Tier-1 AST-to-AST `@macro` evaluator.

use std::collections::{BTreeMap, BTreeSet};

use karst_syntax::ast::{
    BinaryOperator, Cte, Expr, FileItem, Join, JoinConstraint, LateralView, MacroDef, OrderByExpr,
    Query, Select, SelectItem, SetExpr, Statement, TableFactor, TableWithJoins, TimeTravel,
    UnaryOperator, WindowSpec,
};
use karst_syntax::token::TriviaStore;
use karst_syntax::{format_file, parse_query, Severity, Span};

const MAX_MACRO_DEPTH: usize = 16;

/// Host hook allowing Tier-2 plugins (e.g. `karst-wasm`) to evaluate `@macro(...)` calls.
pub trait ExternalMacroEvaluator {
    /// Evaluate an external/plugin `@macro(...)`.
    /// Returns `Ok(Some((sql_fragment, plugin_sha256)))` if handled, `Ok(None)` if unknown.
    fn eval_macro(
        &self,
        macro_name: &str,
        args: &[String],
        env: &str,
    ) -> Result<Option<(String, String)>, String>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacroContext {
    pub env: String,
    pub this_model: String,
    pub start_ts: String,
    pub end_ts: String,
    pub start_ds: String,
    pub end_ds: String,
}

impl MacroContext {
    #[must_use]
    pub fn default_for_env(env: &str, this_model: &str) -> Self {
        Self {
            env: env.to_string(),
            this_model: this_model.to_string(),
            start_ts: "2026-11-30 00:00:00".to_string(),
            end_ts: "2026-12-01 00:00:00".to_string(),
            start_ds: "2026-11-30".to_string(),
            end_ds: "2026-12-01".to_string(),
        }
    }

    /// Canonical window-invariant context used for `data_hash` / `snapshot_id` fingerprinting
    /// so incremental models do not churn physical tables on every scheduled time window.
    #[must_use]
    pub fn for_fingerprint(env: &str, this_model: &str) -> Self {
        Self {
            env: env.to_string(),
            this_model: this_model.to_string(),
            start_ts: "@start_ts".to_string(),
            end_ts: "@end_ts".to_string(),
            start_ds: "@start_ds".to_string(),
            end_ds: "@end_ds".to_string(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct MacroRegistry {
    macros: BTreeMap<String, MacroDef>,
}

impl MacroRegistry {
    pub fn insert(&mut self, def: MacroDef) -> Result<(), String> {
        let key = def.name.value.to_ascii_lowercase();
        if self.macros.contains_key(&key) {
            return Err(format!("duplicate macro definition `{}`", def.name.value));
        }
        self.macros.insert(key, def);
        Ok(())
    }

    #[must_use]
    pub fn get(&self, name: &str) -> Option<&MacroDef> {
        self.macros.get(&name.to_ascii_lowercase())
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.macros.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.macros.is_empty()
    }

    pub fn iter(&self) -> impl Iterator<Item = (&String, &MacroDef)> {
        self.macros.iter()
    }
}

/// Expand all `@var` and `@macro(...)` nodes inside `query`.
///
/// Returns the expanded `Query` and the sorted list of user-defined macro names
/// invoked during expansion (for content-addressed `data_hash` tracking).
pub fn expand_query(
    query: &Query,
    registry: &MacroRegistry,
    ctx: &MacroContext,
) -> Result<(Query, Vec<String>), Vec<String>> {
    let (q, used, _) = expand_query_with_plugins(query, registry, ctx, None)?;
    Ok((q, used))
}

/// Result tuple of `expand_query_with_plugins`: expanded AST, invoked user macro names, and plugin hashes.
pub type PluginMacroExpansion = (Query, Vec<String>, BTreeMap<String, String>);

/// Expand all `@var`, Tier-1 `@macro(...)`, and Tier-2 plugin `@macro(...)` nodes inside `query`.
pub fn expand_query_with_plugins(
    query: &Query,
    registry: &MacroRegistry,
    ctx: &MacroContext,
    plugin_eval: Option<&dyn ExternalMacroEvaluator>,
) -> Result<PluginMacroExpansion, Vec<String>> {
    let mut expander = Expander {
        registry,
        ctx,
        plugin_eval,
        used_macros: BTreeSet::new(),
        used_plugin_hashes: BTreeMap::new(),
        errors: Vec::new(),
    };
    let bindings = BTreeMap::new();
    let expanded = expander.expand_query_inner(query, &bindings, 0);
    if expander.errors.is_empty() {
        Ok((
            expanded,
            expander.used_macros.into_iter().collect(),
            expander.used_plugin_hashes,
        ))
    } else {
        Err(expander.errors)
    }
}

struct Expander<'a> {
    registry: &'a MacroRegistry,
    ctx: &'a MacroContext,
    plugin_eval: Option<&'a dyn ExternalMacroEvaluator>,
    used_macros: BTreeSet<String>,
    used_plugin_hashes: BTreeMap<String, String>,
    errors: Vec<String>,
}

impl Expander<'_> {
    fn expand_query_inner(
        &mut self,
        q: &Query,
        bindings: &BTreeMap<String, Expr>,
        depth: usize,
    ) -> Query {
        let with = q
            .with
            .iter()
            .map(|cte| Cte {
                name: cte.name.clone(),
                columns: cte.columns.clone(),
                query: self.expand_query_inner(&cte.query, bindings, depth),
            })
            .collect();
        let body = self.expand_set_expr(&q.body, bindings, depth);
        let order_by = q
            .order_by
            .iter()
            .map(|o| OrderByExpr {
                expr: self.expand_expr(&o.expr, bindings, depth),
                asc: o.asc,
                nulls_first: o.nulls_first,
            })
            .collect();
        let limit = q
            .limit
            .as_ref()
            .map(|e| self.expand_expr(e, bindings, depth));
        let offset = q
            .offset
            .as_ref()
            .map(|e| self.expand_expr(e, bindings, depth));

        Query {
            with,
            body,
            order_by,
            limit,
            offset,
            span: q.span,
        }
    }

    fn expand_set_expr(
        &mut self,
        body: &SetExpr,
        bindings: &BTreeMap<String, Expr>,
        depth: usize,
    ) -> SetExpr {
        match body {
            SetExpr::Select(s) => SetExpr::Select(Box::new(self.expand_select(s, bindings, depth))),
            SetExpr::SetOp {
                op,
                all,
                left,
                right,
            } => SetExpr::SetOp {
                op: *op,
                all: *all,
                left: Box::new(self.expand_set_expr(left, bindings, depth)),
                right: Box::new(self.expand_set_expr(right, bindings, depth)),
            },
            SetExpr::Values(rows) => SetExpr::Values(
                rows.iter()
                    .map(|row| {
                        row.iter()
                            .map(|e| self.expand_expr(e, bindings, depth))
                            .collect()
                    })
                    .collect(),
            ),
        }
    }

    fn expand_select(
        &mut self,
        s: &Select,
        bindings: &BTreeMap<String, Expr>,
        depth: usize,
    ) -> Select {
        let projection = s
            .projection
            .iter()
            .map(|item| match item {
                SelectItem::Wildcard => SelectItem::Wildcard,
                SelectItem::QualifiedWildcard(t) => SelectItem::QualifiedWildcard(t.clone()),
                SelectItem::Expr { expr, alias } => SelectItem::Expr {
                    expr: self.expand_expr(expr, bindings, depth),
                    alias: alias.clone(),
                },
            })
            .collect();
        let from = s
            .from
            .iter()
            .map(|twj| self.expand_table_with_joins(twj, bindings, depth))
            .collect();
        let where_clause = s
            .where_clause
            .as_ref()
            .map(|e| self.expand_expr(e, bindings, depth));
        let group_by = s
            .group_by
            .iter()
            .map(|e| self.expand_expr(e, bindings, depth))
            .collect();
        let having = s
            .having
            .as_ref()
            .map(|e| self.expand_expr(e, bindings, depth));
        let qualify = s
            .qualify
            .as_ref()
            .map(|e| self.expand_expr(e, bindings, depth));

        Select {
            hints: s.hints.clone(),
            distinct: s.distinct,
            projection,
            from,
            where_clause,
            group_by,
            having,
            qualify,
        }
    }

    fn expand_table_with_joins(
        &mut self,
        twj: &TableWithJoins,
        bindings: &BTreeMap<String, Expr>,
        depth: usize,
    ) -> TableWithJoins {
        let relation = self.expand_table_factor(&twj.relation, bindings, depth);
        let lateral_views = twj
            .lateral_views
            .iter()
            .map(|lv| LateralView {
                function: self.expand_expr(&lv.function, bindings, depth),
                table_alias: lv.table_alias.clone(),
                column_aliases: lv.column_aliases.clone(),
            })
            .collect();
        let joins = twj
            .joins
            .iter()
            .map(|j| Join {
                hints: j.hints.clone(),
                kind: j.kind,
                relation: self.expand_table_factor(&j.relation, bindings, depth),
                constraint: j.constraint.as_ref().map(|c| match c {
                    JoinConstraint::On(e) => {
                        JoinConstraint::On(self.expand_expr(e, bindings, depth))
                    }
                    JoinConstraint::Using(cols) => JoinConstraint::Using(cols.clone()),
                }),
            })
            .collect();

        TableWithJoins {
            relation,
            lateral_views,
            joins,
        }
    }

    fn expand_table_factor(
        &mut self,
        tf: &TableFactor,
        bindings: &BTreeMap<String, Expr>,
        depth: usize,
    ) -> TableFactor {
        match tf {
            TableFactor::Table {
                name,
                branch,
                time_travel,
                alias,
            } => TableFactor::Table {
                name: name.clone(),
                branch: branch.clone(),
                time_travel: time_travel.as_ref().map(|tt| {
                    Box::new(match tt.as_ref() {
                        TimeTravel::Version(e) => {
                            TimeTravel::Version(self.expand_expr(e, bindings, depth))
                        }
                        TimeTravel::Timestamp(e) => {
                            TimeTravel::Timestamp(self.expand_expr(e, bindings, depth))
                        }
                    })
                }),
                alias: alias.clone(),
            },
            TableFactor::Derived { subquery, alias } => TableFactor::Derived {
                subquery: Box::new(self.expand_query_inner(subquery, bindings, depth)),
                alias: alias.clone(),
            },
        }
    }

    fn expand_expr(
        &mut self,
        expr: &Expr,
        bindings: &BTreeMap<String, Expr>,
        depth: usize,
    ) -> Expr {
        match expr {
            Expr::MacroVar(id) => {
                let key = id.value.to_ascii_lowercase();
                if let Some(bound) = bindings.get(&key) {
                    return bound.clone();
                }
                match key.as_str() {
                    "start_ts" => Expr::String(self.ctx.start_ts.clone()),
                    "end_ts" => Expr::String(self.ctx.end_ts.clone()),
                    "start_ds" => Expr::String(self.ctx.start_ds.clone()),
                    "end_ds" => Expr::String(self.ctx.end_ds.clone()),
                    "env" => Expr::String(self.ctx.env.clone()),
                    "this_model" => Expr::String(self.ctx.this_model.clone()),
                    _ => {
                        self.errors
                            .push(format!("unknown macro variable `@{}`", id.value));
                        expr.clone()
                    }
                }
            }
            Expr::MacroCall { name, args } => {
                if depth >= MAX_MACRO_DEPTH {
                    self.errors.push(format!(
                        "macro expansion exceeded maximum recursion depth ({MAX_MACRO_DEPTH}) at `@{}`",
                        name.value
                    ));
                    return expr.clone();
                }

                let macro_key = name.value.to_ascii_lowercase();
                if macro_key == "if" {
                    return self.expand_builtin_if(args, bindings, depth);
                }

                let Some(def) = self.registry.get(&macro_key) else {
                    if let Some(eval) = self.plugin_eval {
                        let expanded_args: Vec<String> = args
                            .iter()
                            .map(|a| format_expr_str(&self.expand_expr(a, bindings, depth + 1)))
                            .collect();
                        match eval.eval_macro(&name.value, &expanded_args, &self.ctx.env) {
                            Ok(Some((sql_fragment, plugin_sha))) => {
                                let parsed = parse_query(&format!("SELECT {sql_fragment}"));
                                let has_err = parsed
                                    .diagnostics
                                    .iter()
                                    .any(|d| d.severity == Severity::Error);
                                if !has_err {
                                    if let Some(q) = parsed.value {
                                        if let SetExpr::Select(sel) = q.body {
                                            if let Some(SelectItem::Expr {
                                                expr: parsed_expr,
                                                ..
                                            }) = sel.projection.into_iter().next()
                                            {
                                                self.used_plugin_hashes
                                                    .insert(macro_key, plugin_sha);
                                                return parsed_expr;
                                            }
                                        }
                                    }
                                }
                                self.errors.push(format!(
                                    "plugin macro `@{}` produced invalid SQL fragment `{sql_fragment}`",
                                    name.value
                                ));
                                return expr.clone();
                            }
                            Ok(None) => {}
                            Err(err) => {
                                self.errors
                                    .push(format!("plugin macro `@{}` failed: {err}", name.value));
                                return expr.clone();
                            }
                        }
                    }
                    self.errors
                        .push(format!("undefined macro `@{}(...)`", name.value));
                    return expr.clone();
                };

                if def.params.len() != args.len() {
                    self.errors.push(format!(
                        "macro `@{}` expects {} argument(s), got {}",
                        def.name.value,
                        def.params.len(),
                        args.len()
                    ));
                    return expr.clone();
                }

                self.used_macros.insert(macro_key);
                let mut child_bindings = BTreeMap::new();
                for (param, arg) in def.params.iter().zip(args.iter()) {
                    let expanded_arg = self.expand_expr(arg, bindings, depth + 1);
                    child_bindings.insert(param.value.to_ascii_lowercase(), expanded_arg);
                }
                self.expand_expr(&def.body, &child_bindings, depth + 1)
            }
            Expr::UnaryOp { op, expr: inner } => Expr::UnaryOp {
                op: *op,
                expr: Box::new(self.expand_expr(inner, bindings, depth)),
            },
            Expr::BinaryOp { left, op, right } => Expr::BinaryOp {
                left: Box::new(self.expand_expr(left, bindings, depth)),
                op: *op,
                right: Box::new(self.expand_expr(right, bindings, depth)),
            },
            Expr::IsNull {
                expr: inner,
                negated,
            } => Expr::IsNull {
                expr: Box::new(self.expand_expr(inner, bindings, depth)),
                negated: *negated,
            },
            Expr::InList {
                expr: inner,
                list,
                negated,
            } => Expr::InList {
                expr: Box::new(self.expand_expr(inner, bindings, depth)),
                list: list
                    .iter()
                    .map(|e| self.expand_expr(e, bindings, depth))
                    .collect(),
                negated: *negated,
            },
            Expr::InSubquery {
                expr: inner,
                subquery,
                negated,
            } => Expr::InSubquery {
                expr: Box::new(self.expand_expr(inner, bindings, depth)),
                subquery: Box::new(self.expand_query_inner(subquery, bindings, depth)),
                negated: *negated,
            },
            Expr::Between {
                expr: inner,
                low,
                high,
                negated,
            } => Expr::Between {
                expr: Box::new(self.expand_expr(inner, bindings, depth)),
                low: Box::new(self.expand_expr(low, bindings, depth)),
                high: Box::new(self.expand_expr(high, bindings, depth)),
                negated: *negated,
            },
            Expr::Case {
                operand,
                when_then,
                else_expr,
            } => Expr::Case {
                operand: operand
                    .as_ref()
                    .map(|op| Box::new(self.expand_expr(op, bindings, depth))),
                when_then: when_then
                    .iter()
                    .map(|(w, t)| {
                        (
                            self.expand_expr(w, bindings, depth),
                            self.expand_expr(t, bindings, depth),
                        )
                    })
                    .collect(),
                else_expr: else_expr
                    .as_ref()
                    .map(|el| Box::new(self.expand_expr(el, bindings, depth))),
            },
            Expr::Cast {
                expr: inner,
                data_type,
                try_cast,
            } => Expr::Cast {
                expr: Box::new(self.expand_expr(inner, bindings, depth)),
                data_type: data_type.clone(),
                try_cast: *try_cast,
            },
            Expr::Function {
                name,
                distinct,
                args,
                filter,
                over,
            } => Expr::Function {
                name: name.clone(),
                distinct: *distinct,
                args: args
                    .iter()
                    .map(|a| self.expand_expr(a, bindings, depth))
                    .collect(),
                filter: filter
                    .as_ref()
                    .map(|pred| Box::new(self.expand_expr(pred, bindings, depth))),
                over: over.as_ref().map(|w| WindowSpec {
                    partition_by: w
                        .partition_by
                        .iter()
                        .map(|p| self.expand_expr(p, bindings, depth))
                        .collect(),
                    order_by: w
                        .order_by
                        .iter()
                        .map(|o| OrderByExpr {
                            expr: self.expand_expr(&o.expr, bindings, depth),
                            asc: o.asc,
                            nulls_first: o.nulls_first,
                        })
                        .collect(),
                    frame: w.frame.clone(),
                }),
            },
            Expr::Lambda { params, body } => Expr::Lambda {
                params: params.clone(),
                body: Box::new(self.expand_expr(body, bindings, depth)),
            },
            Expr::Subscript { expr: inner, index } => Expr::Subscript {
                expr: Box::new(self.expand_expr(inner, bindings, depth)),
                index: Box::new(self.expand_expr(index, bindings, depth)),
            },
            Expr::ArrayLit(elems) => Expr::ArrayLit(
                elems
                    .iter()
                    .map(|e| self.expand_expr(e, bindings, depth))
                    .collect(),
            ),
            Expr::Interval { value, unit } => Expr::Interval {
                value: Box::new(self.expand_expr(value, bindings, depth)),
                unit: unit.clone(),
            },
            Expr::Subquery(q) => {
                Expr::Subquery(Box::new(self.expand_query_inner(q, bindings, depth)))
            }
            Expr::Exists { subquery, negated } => Expr::Exists {
                subquery: Box::new(self.expand_query_inner(subquery, bindings, depth)),
                negated: *negated,
            },
            Expr::Extract { field, expr: inner } => Expr::Extract {
                field: field.clone(),
                expr: Box::new(self.expand_expr(inner, bindings, depth)),
            },
            Expr::Rollup(exprs) => Expr::Rollup(
                exprs
                    .iter()
                    .map(|e| self.expand_expr(e, bindings, depth))
                    .collect(),
            ),
            Expr::Cube(exprs) => Expr::Cube(
                exprs
                    .iter()
                    .map(|e| self.expand_expr(e, bindings, depth))
                    .collect(),
            ),
            Expr::GroupingSets(sets) => Expr::GroupingSets(
                sets.iter()
                    .map(|set| {
                        set.iter()
                            .map(|e| self.expand_expr(e, bindings, depth))
                            .collect()
                    })
                    .collect(),
            ),
            Expr::Ident(_)
            | Expr::CompoundIdent(_)
            | Expr::Number(_)
            | Expr::String(_)
            | Expr::Bool(_)
            | Expr::Null
            | Expr::Error(_) => expr.clone(),
        }
    }

    fn expand_builtin_if(
        &mut self,
        args: &[Expr],
        bindings: &BTreeMap<String, Expr>,
        depth: usize,
    ) -> Expr {
        if args.len() != 3 {
            self.errors.push(format!(
                "built-in `@if` expects 3 arguments (cond, then, else), got {}",
                args.len()
            ));
            return Expr::Null;
        }
        let cond = self.expand_expr(&args[0], bindings, depth + 1);
        match eval_const_bool(&cond) {
            Some(true) => self.expand_expr(&args[1], bindings, depth + 1),
            Some(false) => self.expand_expr(&args[2], bindings, depth + 1),
            None => {
                self.errors.push(
                    "`@if` condition must evaluate to a compile-time constant boolean".to_string(),
                );
                Expr::Null
            }
        }
    }
}

fn eval_const_bool(expr: &Expr) -> Option<bool> {
    match expr {
        Expr::Bool(b) => Some(*b),
        Expr::UnaryOp {
            op: UnaryOperator::Not,
            expr,
        } => eval_const_bool(expr).map(|b| !b),
        Expr::BinaryOp { left, op, right } => match op {
            BinaryOperator::And => Some(eval_const_bool(left)? && eval_const_bool(right)?),
            BinaryOperator::Or => Some(eval_const_bool(left)? || eval_const_bool(right)?),
            BinaryOperator::Eq => eval_const_eq(left, right),
            BinaryOperator::Neq => eval_const_eq(left, right).map(|b| !b),
            _ => None,
        },
        _ => None,
    }
}

fn eval_const_eq(left: &Expr, right: &Expr) -> Option<bool> {
    match (left, right) {
        (Expr::String(a), Expr::String(b)) => Some(a == b),
        (Expr::Number(a), Expr::Number(b)) => Some(a == b),
        (Expr::Bool(a), Expr::Bool(b)) => Some(a == b),
        (Expr::Null, Expr::Null) => Some(true),
        _ => None,
    }
}

fn format_expr_str(expr: &Expr) -> String {
    let dummy_select = Select {
        hints: Vec::new(),
        distinct: false,
        projection: vec![SelectItem::Expr {
            expr: expr.clone(),
            alias: None,
        }],
        from: Vec::new(),
        where_clause: None,
        group_by: Vec::new(),
        having: None,
        qualify: None,
    };
    let dummy_q = Query {
        with: Vec::new(),
        body: SetExpr::Select(Box::new(dummy_select)),
        order_by: Vec::new(),
        limit: None,
        offset: None,
        span: Span::default(),
    };
    let rendered = format_file(
        &[FileItem::Statement(Statement::Query(Box::new(dummy_q)))],
        &TriviaStore::default(),
    );
    rendered
        .strip_prefix("SELECT\n  ")
        .unwrap_or(&rendered)
        .trim()
        .trim_end_matches(';')
        .to_string()
}
