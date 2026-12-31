//! Semantic binder: resolves scopes, expands `SELECT *`, infers `DataType`s,
//! and tracks column-level origins through CTEs, joins, and subqueries.

use std::collections::{BTreeMap, BTreeSet};

use karst_syntax::ast::{
    BinaryOperator, Expr, Ident, Query, Select, SelectItem, SetExpr, TableFactor, TableRef,
    TableWithJoins, UnaryOperator,
};
use karst_syntax::Span;

use crate::catalog::{CanonicalTableRef, CatalogProvider};
use crate::types::{parse_data_type, DataType, TimestampTz};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct ColumnOrigin {
    pub table: CanonicalTableRef,
    pub column: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransformKind {
    Direct,
    Expression,
    Aggregate,
    Window,
    Literal,
}

impl TransformKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Expression => "expression",
            Self::Aggregate => "aggregate",
            Self::Window => "window",
            Self::Literal => "literal",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundColumn {
    pub name: String,
    pub data_type: Option<DataType>,
    pub nullable: bool,
    pub origins: Vec<ColumnOrigin>,
    pub transform: TransformKind,
}

#[derive(Debug, Clone)]
pub struct BoundQuery {
    pub columns: Vec<BoundColumn>,
    pub expanded_query: Query,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct BindContext {
    pub default_metalake: Option<String>,
    pub default_catalog: Option<String>,
    pub default_schema: Option<String>,
}

#[derive(Debug, Clone)]
struct RelationScope {
    qualifier: Option<String>,
    columns: Vec<BoundColumn>,
}

/// Bind `query` against `catalog`, expanding `SELECT *` when schemas are known
/// and inferring output columns, `DataType`s, and column origins.
#[must_use]
pub fn bind_query(query: &Query, catalog: &dyn CatalogProvider, ctx: &BindContext) -> BoundQuery {
    let mut binder = Binder {
        catalog,
        ctx,
        warnings: Vec::new(),
    };
    let outer_ctes = BTreeMap::new();
    let (columns, expanded_query) = binder.bind_query_inner(query, &outer_ctes);
    BoundQuery {
        columns,
        expanded_query,
        warnings: binder.warnings,
    }
}

struct Binder<'a> {
    catalog: &'a dyn CatalogProvider,
    ctx: &'a BindContext,
    warnings: Vec<String>,
}

impl Binder<'_> {
    fn bind_query_inner(
        &mut self,
        query: &Query,
        outer_ctes: &BTreeMap<String, Vec<BoundColumn>>,
    ) -> (Vec<BoundColumn>, Query) {
        let mut ctes = outer_ctes.clone();
        let mut expanded_with = Vec::with_capacity(query.with.len());

        for cte in &query.with {
            let (mut cte_cols, expanded_cte_q) = self.bind_query_inner(&cte.query, &ctes);
            if !cte.columns.is_empty() {
                for (col, alias) in cte_cols.iter_mut().zip(cte.columns.iter()) {
                    col.name = alias.value.clone();
                }
            }
            ctes.insert(cte.name.value.to_ascii_lowercase(), cte_cols);
            expanded_with.push(karst_syntax::ast::Cte {
                name: cte.name.clone(),
                columns: cte.columns.clone(),
                query: expanded_cte_q,
            });
        }

        let (columns, expanded_body) = self.bind_set_expr(&query.body, &ctes);
        let expanded_query = Query {
            with: expanded_with,
            body: expanded_body,
            order_by: query.order_by.clone(),
            limit: query.limit.clone(),
            offset: query.offset.clone(),
            span: query.span,
        };
        (columns, expanded_query)
    }

    fn bind_set_expr(
        &mut self,
        body: &SetExpr,
        ctes: &BTreeMap<String, Vec<BoundColumn>>,
    ) -> (Vec<BoundColumn>, SetExpr) {
        match body {
            SetExpr::Select(sel) => {
                let (cols, expanded) = self.bind_select(sel, ctes);
                (cols, SetExpr::Select(Box::new(expanded)))
            }
            SetExpr::SetOp {
                op,
                all,
                left,
                right,
            } => {
                let (mut left_cols, left_exp) = self.bind_set_expr(left, ctes);
                let (right_cols, right_exp) = self.bind_set_expr(right, ctes);
                for (l_col, r_col) in left_cols.iter_mut().zip(right_cols.iter()) {
                    let mut merged: BTreeSet<ColumnOrigin> =
                        l_col.origins.iter().cloned().collect();
                    merged.extend(r_col.origins.iter().cloned());
                    l_col.origins = merged.into_iter().collect();
                    l_col.nullable |= r_col.nullable;
                }
                (
                    left_cols,
                    SetExpr::SetOp {
                        op: *op,
                        all: *all,
                        left: Box::new(left_exp),
                        right: Box::new(right_exp),
                    },
                )
            }
            SetExpr::Values(rows) => {
                let cols = rows
                    .first()
                    .map(|row| {
                        row.iter()
                            .enumerate()
                            .map(|(i, e)| {
                                let info = self.infer_expr(e, &[], ctes);
                                BoundColumn {
                                    name: format!("col_{i}"),
                                    data_type: info.data_type,
                                    nullable: info.nullable,
                                    origins: Vec::new(),
                                    transform: TransformKind::Literal,
                                }
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                (cols, SetExpr::Values(rows.clone()))
            }
        }
    }

    fn bind_select(
        &mut self,
        sel: &Select,
        ctes: &BTreeMap<String, Vec<BoundColumn>>,
    ) -> (Vec<BoundColumn>, Select) {
        let mut scopes = Vec::new();
        let mut expanded_from = Vec::with_capacity(sel.from.len());
        for twj in &sel.from {
            let (twj_scopes, exp_twj) = self.bind_table_with_joins(twj, ctes);
            scopes.extend(twj_scopes);
            expanded_from.push(exp_twj);
        }

        let mut bound_cols = Vec::new();
        let mut expanded_proj = Vec::new();

        for (idx, item) in sel.projection.iter().enumerate() {
            match item {
                SelectItem::Wildcard => {
                    let all_known =
                        !scopes.is_empty() && scopes.iter().all(|s| !s.columns.is_empty());
                    if all_known {
                        let multi_scope = scopes.len() > 1;
                        for scope in &scopes {
                            for col in &scope.columns {
                                bound_cols.push(col.clone());
                                let expr = match (&scope.qualifier, multi_scope) {
                                    (Some(q), true) => Expr::CompoundIdent(vec![
                                        Ident::new(q, false, Span::default()),
                                        Ident::new(&col.name, false, Span::default()),
                                    ]),
                                    _ => Expr::Ident(Ident::new(&col.name, false, Span::default())),
                                };
                                expanded_proj.push(SelectItem::Expr { expr, alias: None });
                            }
                        }
                    } else {
                        self.warnings.push(
                            "cannot expand `SELECT *`: one or more FROM relations have unknown schema"
                                .to_string(),
                        );
                        expanded_proj.push(SelectItem::Wildcard);
                    }
                }
                SelectItem::QualifiedWildcard(tr) => {
                    let qual = tr
                        .parts
                        .last()
                        .map(|p| p.value.to_ascii_lowercase())
                        .unwrap_or_default();
                    if let Some(scope) = scopes
                        .iter()
                        .find(|s| s.qualifier.as_deref() == Some(qual.as_str()))
                        .filter(|s| !s.columns.is_empty())
                    {
                        for col in &scope.columns {
                            bound_cols.push(col.clone());
                            let expr = Expr::CompoundIdent(vec![
                                Ident::new(&qual, false, Span::default()),
                                Ident::new(&col.name, false, Span::default()),
                            ]);
                            expanded_proj.push(SelectItem::Expr { expr, alias: None });
                        }
                    } else {
                        self.warnings.push(format!(
                            "cannot expand `{}.*`: relation schema not found in scope",
                            tr.display_name()
                        ));
                        expanded_proj.push(SelectItem::QualifiedWildcard(tr.clone()));
                    }
                }
                SelectItem::Expr { expr, alias } => {
                    let info = self.infer_expr(expr, &scopes, ctes);
                    let name = alias
                        .as_ref()
                        .map(|a| a.value.clone())
                        .unwrap_or_else(|| infer_expr_name(expr, idx));
                    bound_cols.push(BoundColumn {
                        name,
                        data_type: info.data_type,
                        nullable: info.nullable,
                        origins: info.origins,
                        transform: info.transform,
                    });
                    expanded_proj.push(SelectItem::Expr {
                        expr: expr.clone(),
                        alias: alias.clone(),
                    });
                }
            }
        }

        let expanded_select = Select {
            hints: sel.hints.clone(),
            distinct: sel.distinct,
            projection: expanded_proj,
            from: expanded_from,
            where_clause: sel.where_clause.clone(),
            group_by: sel.group_by.clone(),
            having: sel.having.clone(),
            qualify: sel.qualify.clone(),
        };

        (bound_cols, expanded_select)
    }

    fn bind_table_with_joins(
        &mut self,
        twj: &TableWithJoins,
        ctes: &BTreeMap<String, Vec<BoundColumn>>,
    ) -> (Vec<RelationScope>, TableWithJoins) {
        let mut scopes = Vec::new();
        let (rel_scope, exp_rel) = self.bind_table_factor(&twj.relation, ctes);
        scopes.push(rel_scope);

        for lv in &twj.lateral_views {
            let fn_info = self.infer_expr(&lv.function, &scopes, ctes);
            let cols: Vec<BoundColumn> = lv
                .column_aliases
                .iter()
                .map(|alias| BoundColumn {
                    name: alias.value.clone(),
                    data_type: None,
                    nullable: true,
                    origins: fn_info.origins.clone(),
                    transform: TransformKind::Expression,
                })
                .collect();
            scopes.push(RelationScope {
                qualifier: lv
                    .table_alias
                    .as_ref()
                    .map(|a| a.value.to_ascii_lowercase()),
                columns: cols,
            });
        }

        let mut exp_joins = Vec::with_capacity(twj.joins.len());
        for j in &twj.joins {
            let (j_scope, exp_j_rel) = self.bind_table_factor(&j.relation, ctes);
            scopes.push(j_scope);
            exp_joins.push(karst_syntax::ast::Join {
                hints: j.hints.clone(),
                kind: j.kind,
                relation: exp_j_rel,
                constraint: j.constraint.clone(),
            });
        }

        (
            scopes,
            TableWithJoins {
                relation: exp_rel,
                lateral_views: twj.lateral_views.clone(),
                joins: exp_joins,
            },
        )
    }

    fn bind_table_factor(
        &mut self,
        tf: &TableFactor,
        ctes: &BTreeMap<String, Vec<BoundColumn>>,
    ) -> (RelationScope, TableFactor) {
        match tf {
            TableFactor::Table {
                name,
                branch,
                time_travel,
                alias,
            } => {
                let qualifier = alias
                    .as_ref()
                    .map(|a| a.value.to_ascii_lowercase())
                    .or_else(|| name.parts.last().map(|p| p.value.to_ascii_lowercase()));

                let columns = if name.parts.len() == 1 {
                    let key = name.parts[0].value.to_ascii_lowercase();
                    if let Some(cte_cols) = ctes.get(&key) {
                        cte_cols.clone()
                    } else {
                        self.lookup_catalog_columns(name)
                    }
                } else {
                    self.lookup_catalog_columns(name)
                };

                (
                    RelationScope { qualifier, columns },
                    TableFactor::Table {
                        name: name.clone(),
                        branch: branch.clone(),
                        time_travel: time_travel.clone(),
                        alias: alias.clone(),
                    },
                )
            }
            TableFactor::Derived { subquery, alias } => {
                let (cols, exp_q) = self.bind_query_inner(subquery, ctes);
                let qualifier = alias.as_ref().map(|a| a.value.to_ascii_lowercase());
                (
                    RelationScope {
                        qualifier,
                        columns: cols,
                    },
                    TableFactor::Derived {
                        subquery: Box::new(exp_q),
                        alias: alias.clone(),
                    },
                )
            }
        }
    }

    fn lookup_catalog_columns(&self, name: &TableRef) -> Vec<BoundColumn> {
        let Some(canonical) = CanonicalTableRef::resolve(
            name,
            self.ctx.default_metalake.as_deref(),
            self.ctx.default_catalog.as_deref(),
            self.ctx.default_schema.as_deref(),
        ) else {
            return Vec::new();
        };
        let Some(meta) = self.catalog.get_table(&canonical) else {
            return Vec::new();
        };
        meta.columns
            .iter()
            .map(|c| BoundColumn {
                name: c.name.clone(),
                data_type: Some(c.data_type.clone()),
                nullable: c.nullable,
                origins: vec![ColumnOrigin {
                    table: canonical.clone(),
                    column: c.name.clone(),
                }],
                transform: TransformKind::Direct,
            })
            .collect()
    }

    fn infer_expr(
        &mut self,
        expr: &Expr,
        scopes: &[RelationScope],
        ctes: &BTreeMap<String, Vec<BoundColumn>>,
    ) -> ExprInfo {
        match expr {
            Expr::Ident(id) => resolve_column_in_scopes(None, &id.value, scopes),
            Expr::CompoundIdent(parts) => {
                let col_name = parts.last().map(|p| p.value.as_str()).unwrap_or_default();
                let qual = if parts.len() >= 2 {
                    Some(parts[parts.len() - 2].value.as_str())
                } else {
                    None
                };
                resolve_column_in_scopes(qual, col_name, scopes)
            }
            Expr::Number(n) => ExprInfo {
                data_type: Some(if n.contains('.') || n.contains('e') || n.contains('E') {
                    DataType::Double
                } else {
                    DataType::BigInt
                }),
                nullable: false,
                origins: Vec::new(),
                transform: TransformKind::Literal,
            },
            Expr::String(_) => ExprInfo {
                data_type: Some(DataType::String),
                nullable: false,
                origins: Vec::new(),
                transform: TransformKind::Literal,
            },
            Expr::Bool(_) => ExprInfo {
                data_type: Some(DataType::Boolean),
                nullable: false,
                origins: Vec::new(),
                transform: TransformKind::Literal,
            },
            Expr::Null => ExprInfo {
                data_type: None,
                nullable: true,
                origins: Vec::new(),
                transform: TransformKind::Literal,
            },
            Expr::Interval { .. } => ExprInfo {
                data_type: None,
                nullable: false,
                origins: Vec::new(),
                transform: TransformKind::Literal,
            },
            Expr::UnaryOp { op, expr: inner } => {
                let mut info = self.infer_expr(inner, scopes, ctes);
                if *op == UnaryOperator::Not {
                    info.data_type = Some(DataType::Boolean);
                }
                info.transform = promote_transform(info.transform, TransformKind::Expression);
                info
            }
            Expr::BinaryOp { left, op, right } => {
                let l = self.infer_expr(left, scopes, ctes);
                let r = self.infer_expr(right, scopes, ctes);
                let origins = merge_origins(&[&l.origins, &r.origins]);
                let data_type =
                    infer_binary_op_type(*op, l.data_type.as_ref(), r.data_type.as_ref());
                ExprInfo {
                    data_type,
                    nullable: l.nullable || r.nullable,
                    origins,
                    transform: TransformKind::Expression,
                }
            }
            Expr::IsNull { expr: inner, .. } => {
                let info = self.infer_expr(inner, scopes, ctes);
                ExprInfo {
                    data_type: Some(DataType::Boolean),
                    nullable: false,
                    origins: info.origins,
                    transform: TransformKind::Expression,
                }
            }
            Expr::InList {
                expr: inner, list, ..
            } => {
                let mut sets = vec![self.infer_expr(inner, scopes, ctes).origins];
                for item in list {
                    sets.push(self.infer_expr(item, scopes, ctes).origins);
                }
                let refs: Vec<&[ColumnOrigin]> = sets.iter().map(Vec::as_slice).collect();
                ExprInfo {
                    data_type: Some(DataType::Boolean),
                    nullable: true,
                    origins: merge_origins(&refs),
                    transform: TransformKind::Expression,
                }
            }
            Expr::InSubquery {
                expr: inner,
                subquery,
                ..
            } => {
                let lhs = self.infer_expr(inner, scopes, ctes);
                let (sub_cols, _) = self.bind_query_inner(subquery, ctes);
                let mut origins = lhs.origins;
                for c in sub_cols {
                    origins.extend(c.origins);
                }
                ExprInfo {
                    data_type: Some(DataType::Boolean),
                    nullable: true,
                    origins: dedup_origins(origins),
                    transform: TransformKind::Expression,
                }
            }
            Expr::Between {
                expr: inner,
                low,
                high,
                ..
            } => {
                let a = self.infer_expr(inner, scopes, ctes);
                let b = self.infer_expr(low, scopes, ctes);
                let c = self.infer_expr(high, scopes, ctes);
                ExprInfo {
                    data_type: Some(DataType::Boolean),
                    nullable: a.nullable || b.nullable || c.nullable,
                    origins: merge_origins(&[&a.origins, &b.origins, &c.origins]),
                    transform: TransformKind::Expression,
                }
            }
            Expr::Case {
                operand,
                when_then,
                else_expr,
            } => {
                let mut all_origins = Vec::new();
                let mut inferred_type = None;
                let mut nullable = else_expr.is_none();

                if let Some(op) = operand {
                    all_origins.extend(self.infer_expr(op, scopes, ctes).origins);
                }
                for (w, t) in when_then {
                    all_origins.extend(self.infer_expr(w, scopes, ctes).origins);
                    let res = self.infer_expr(t, scopes, ctes);
                    all_origins.extend(res.origins);
                    nullable |= res.nullable;
                    if inferred_type.is_none() {
                        inferred_type = res.data_type;
                    }
                }
                if let Some(el) = else_expr {
                    let res = self.infer_expr(el, scopes, ctes);
                    all_origins.extend(res.origins);
                    nullable |= res.nullable;
                    if inferred_type.is_none() {
                        inferred_type = res.data_type;
                    }
                }
                ExprInfo {
                    data_type: inferred_type,
                    nullable,
                    origins: dedup_origins(all_origins),
                    transform: TransformKind::Expression,
                }
            }
            Expr::Cast {
                expr: inner,
                data_type,
                try_cast,
            } => {
                let info = self.infer_expr(inner, scopes, ctes);
                ExprInfo {
                    data_type: parse_data_type(data_type),
                    nullable: info.nullable || *try_cast,
                    origins: info.origins,
                    transform: TransformKind::Expression,
                }
            }
            Expr::Function {
                name,
                args,
                filter,
                over,
                ..
            } => {
                let mut all_origins = Vec::new();
                let mut arg_types = Vec::new();
                for a in args {
                    let info = self.infer_expr(a, scopes, ctes);
                    all_origins.extend(info.origins);
                    arg_types.push(info.data_type);
                }
                if let Some(pred) = filter {
                    all_origins.extend(self.infer_expr(pred, scopes, ctes).origins);
                }
                if let Some(w) = over {
                    for p in &w.partition_by {
                        all_origins.extend(self.infer_expr(p, scopes, ctes).origins);
                    }
                    for o in &w.order_by {
                        all_origins.extend(self.infer_expr(&o.expr, scopes, ctes).origins);
                    }
                }
                let fn_name = name
                    .parts
                    .last()
                    .map(|p| p.value.to_ascii_uppercase())
                    .unwrap_or_default();
                let (data_type, mut transform, nullable) = infer_function_sig(&fn_name, &arg_types);
                if over.is_some() {
                    transform = TransformKind::Window;
                }
                ExprInfo {
                    data_type,
                    nullable,
                    origins: dedup_origins(all_origins),
                    transform,
                }
            }
            Expr::Lambda { body, .. } => self.infer_expr(body, scopes, ctes),
            Expr::Subscript { expr: inner, index } => {
                let a = self.infer_expr(inner, scopes, ctes);
                let b = self.infer_expr(index, scopes, ctes);
                let elem_type = match a.data_type {
                    Some(DataType::Array(inner_ty)) => Some(*inner_ty),
                    Some(DataType::Map(_, val_ty)) => Some(*val_ty),
                    Some(DataType::Variant) => Some(DataType::Variant),
                    _ => None,
                };
                ExprInfo {
                    data_type: elem_type,
                    nullable: true,
                    origins: merge_origins(&[&a.origins, &b.origins]),
                    transform: TransformKind::Expression,
                }
            }
            Expr::ArrayLit(elems) => {
                let mut all_origins = Vec::new();
                let mut first_ty = None;
                for e in elems {
                    let info = self.infer_expr(e, scopes, ctes);
                    all_origins.extend(info.origins);
                    if first_ty.is_none() {
                        first_ty = info.data_type;
                    }
                }
                ExprInfo {
                    data_type: first_ty.map(|t| DataType::Array(Box::new(t))),
                    nullable: false,
                    origins: dedup_origins(all_origins),
                    transform: TransformKind::Expression,
                }
            }
            Expr::Subquery(q) => {
                let (cols, _) = self.bind_query_inner(q, ctes);
                let first = cols.into_iter().next();
                ExprInfo {
                    data_type: first.as_ref().and_then(|c| c.data_type.clone()),
                    nullable: first.as_ref().is_none_or(|c| c.nullable),
                    origins: first.map(|c| c.origins).unwrap_or_default(),
                    transform: TransformKind::Expression,
                }
            }
            Expr::Exists { subquery, .. } => {
                let (cols, _) = self.bind_query_inner(subquery, ctes);
                let origins = dedup_origins(cols.into_iter().flat_map(|c| c.origins).collect());
                ExprInfo {
                    data_type: Some(DataType::Boolean),
                    nullable: false,
                    origins,
                    transform: TransformKind::Expression,
                }
            }
            Expr::Extract { expr: inner, .. } => {
                let info = self.infer_expr(inner, scopes, ctes);
                ExprInfo {
                    data_type: Some(DataType::Int),
                    nullable: info.nullable,
                    origins: info.origins,
                    transform: TransformKind::Expression,
                }
            }
            Expr::Rollup(exprs) | Expr::Cube(exprs) => {
                let mut origins = Vec::new();
                for e in exprs {
                    origins.extend(self.infer_expr(e, scopes, ctes).origins);
                }
                ExprInfo {
                    data_type: None,
                    nullable: true,
                    origins: dedup_origins(origins),
                    transform: TransformKind::Expression,
                }
            }
            Expr::GroupingSets(sets) => {
                let mut origins = Vec::new();
                for set in sets {
                    for e in set {
                        origins.extend(self.infer_expr(e, scopes, ctes).origins);
                    }
                }
                ExprInfo {
                    data_type: None,
                    nullable: true,
                    origins: dedup_origins(origins),
                    transform: TransformKind::Expression,
                }
            }
            Expr::MacroVar(_) | Expr::MacroCall { .. } | Expr::Error(_) => ExprInfo {
                data_type: None,
                nullable: true,
                origins: Vec::new(),
                transform: TransformKind::Expression,
            },
        }
    }
}

struct ExprInfo {
    data_type: Option<DataType>,
    nullable: bool,
    origins: Vec<ColumnOrigin>,
    transform: TransformKind,
}

fn resolve_column_in_scopes(
    qualifier: Option<&str>,
    col_name: &str,
    scopes: &[RelationScope],
) -> ExprInfo {
    let target_col = col_name.to_ascii_lowercase();
    let target_qual = qualifier.map(str::to_ascii_lowercase);

    for scope in scopes {
        if let Some(q) = &target_qual {
            if scope.qualifier.as_deref() != Some(q.as_str()) {
                continue;
            }
        }
        if let Some(col) = scope
            .columns
            .iter()
            .find(|c| c.name.to_ascii_lowercase() == target_col)
        {
            return ExprInfo {
                data_type: col.data_type.clone(),
                nullable: col.nullable,
                origins: col.origins.clone(),
                transform: TransformKind::Direct,
            };
        }
    }

    if let Some(meta_ty) = hidden_lakehouse_metadata_type(&target_col) {
        let has_matching_scope = match &target_qual {
            Some(q) => scopes
                .iter()
                .any(|s| s.qualifier.as_deref() == Some(q.as_str())),
            None => !scopes.is_empty(),
        };
        if has_matching_scope {
            return ExprInfo {
                data_type: Some(meta_ty),
                nullable: false,
                origins: Vec::new(),
                transform: TransformKind::Direct,
            };
        }
    }

    ExprInfo {
        data_type: None,
        nullable: true,
        origins: Vec::new(),
        transform: TransformKind::Direct,
    }
}

fn hidden_lakehouse_metadata_type(col_name: &str) -> Option<DataType> {
    match col_name {
        "__iceberg_file_path" | "__paimon_file_path" => Some(DataType::String),
        "__paimon_row_index" => Some(DataType::BigInt),
        _ => None,
    }
}

fn infer_binary_op_type(
    op: BinaryOperator,
    left: Option<&DataType>,
    right: Option<&DataType>,
) -> Option<DataType> {
    match op {
        BinaryOperator::Eq
        | BinaryOperator::NullSafeEq
        | BinaryOperator::Neq
        | BinaryOperator::Lt
        | BinaryOperator::Lte
        | BinaryOperator::Gt
        | BinaryOperator::Gte
        | BinaryOperator::And
        | BinaryOperator::Or
        | BinaryOperator::Like
        | BinaryOperator::NotLike
        | BinaryOperator::Ilike
        | BinaryOperator::NotIlike
        | BinaryOperator::Regexp
        | BinaryOperator::NotRegexp
        | BinaryOperator::MatchAny
        | BinaryOperator::MatchAll
        | BinaryOperator::MatchPhrase
        | BinaryOperator::MatchPhrasePrefix
        | BinaryOperator::MatchRegexp => Some(DataType::Boolean),
        BinaryOperator::Concat => Some(DataType::String),
        BinaryOperator::Divide => match (left, right) {
            (Some(DataType::Decimal { .. }), _) | (_, Some(DataType::Decimal { .. })) => {
                Some(DataType::Double)
            }
            _ => Some(DataType::Double),
        },
        BinaryOperator::IntDivide => Some(DataType::BigInt),
        BinaryOperator::Plus
        | BinaryOperator::Minus
        | BinaryOperator::Multiply
        | BinaryOperator::Modulo => widen_numeric(left, right),
    }
}

fn widen_numeric(left: Option<&DataType>, right: Option<&DataType>) -> Option<DataType> {
    match (left, right) {
        (Some(DataType::LargeInt), _) | (_, Some(DataType::LargeInt)) => Some(DataType::LargeInt),
        (
            Some(DataType::Decimal {
                precision: p1,
                scale: s1,
            }),
            Some(DataType::Decimal {
                precision: p2,
                scale: s2,
            }),
        ) => Some(DataType::Decimal {
            precision: (*p1).max(*p2),
            scale: (*s1).max(*s2),
        }),
        (Some(d @ DataType::Decimal { .. }), _) | (_, Some(d @ DataType::Decimal { .. })) => {
            Some(d.clone())
        }
        (Some(DataType::Double), _) | (_, Some(DataType::Double)) => Some(DataType::Double),
        (Some(DataType::Float), _) | (_, Some(DataType::Float)) => Some(DataType::Float),
        (Some(DataType::BigInt), _) | (_, Some(DataType::BigInt)) => Some(DataType::BigInt),
        (Some(DataType::Int), _) | (_, Some(DataType::Int)) => Some(DataType::Int),
        (Some(DataType::SmallInt), _) | (_, Some(DataType::SmallInt)) => Some(DataType::SmallInt),
        (Some(DataType::TinyInt), _) | (_, Some(DataType::TinyInt)) => Some(DataType::TinyInt),
        (Some(l), None) => Some(l.clone()),
        (None, Some(r)) => Some(r.clone()),
        _ => None,
    }
}

fn infer_function_sig(
    fn_name: &str,
    args: &[Option<DataType>],
) -> (Option<DataType>, TransformKind, bool) {
    let first = args.first().and_then(Option::as_ref).cloned();
    match fn_name {
        // Aggregates
        "COUNT" => (Some(DataType::BigInt), TransformKind::Aggregate, false),
        "SUM" => {
            let sum_ty = match first {
                Some(DataType::TinyInt | DataType::SmallInt | DataType::Int) => {
                    Some(DataType::BigInt)
                }
                other => other,
            };
            (sum_ty, TransformKind::Aggregate, true)
        }
        "AVG" | "STDDEV" | "STDDEV_SAMP" | "STDDEV_POP" | "VARIANCE" | "VAR_SAMP" | "VAR_POP"
        | "PERCENTILE" | "PERCENTILE_APPROX" | "CORR" | "COVAR_SAMP" | "COVAR_POP" => {
            (Some(DataType::Double), TransformKind::Aggregate, true)
        }
        "MIN" | "MAX" | "MAX_BY" | "MIN_BY" | "ANY_VALUE" => {
            (first, TransformKind::Aggregate, true)
        }
        "GROUP_CONCAT" => (Some(DataType::String), TransformKind::Aggregate, true),
        "ARRAY_AGG" | "COLLECT_LIST" | "COLLECT_SET" => (
            first.map(|t| DataType::Array(Box::new(t))),
            TransformKind::Aggregate,
            true,
        ),
        "BITMAP_UNION" | "TO_BITMAP" | "BITMAP_EMPTY" => {
            (Some(DataType::Bitmap), TransformKind::Aggregate, false)
        }
        "HLL_UNION" | "HLL_HASH" | "HLL_EMPTY" => {
            (Some(DataType::Hll), TransformKind::Aggregate, false)
        }
        "QUANTILE_UNION" | "TO_QUANTILE_STATE" => (
            Some(DataType::QuantileState),
            TransformKind::Aggregate,
            false,
        ),

        // Window functions
        "ROW_NUMBER" | "RANK" | "DENSE_RANK" | "NTILE" => {
            (Some(DataType::BigInt), TransformKind::Window, false)
        }
        "LAG" | "LEAD" | "FIRST_VALUE" | "LAST_VALUE" => (first, TransformKind::Window, true),
        "PERCENT_RANK" | "CUME_DIST" => (Some(DataType::Double), TransformKind::Window, false),

        // Date / time functions
        "TO_DATE" | "CURRENT_DATE" | "CURDATE" | "UTC_DATE" => {
            (Some(DataType::Date), TransformKind::Expression, false)
        }
        "DATE" => (Some(DataType::Date), TransformKind::Expression, true),
        "NOW" | "CURRENT_TIMESTAMP" | "LOCALTIME" | "LOCALTIMESTAMP" | "UTC_TIMESTAMP"
        | "SYSDATE" => (
            Some(DataType::Timestamp {
                precision: 6,
                tz: TimestampTz::Ntz,
            }),
            TransformKind::Expression,
            false,
        ),
        "DATE_TRUNC" => (
            Some(DataType::Timestamp {
                precision: 6,
                tz: TimestampTz::Ntz,
            }),
            TransformKind::Expression,
            true,
        ),
        "DATEDIFF" | "YEAR" | "MONTH" | "DAY" | "DAYOFMONTH" | "DAYOFWEEK" | "DAYOFYEAR"
        | "WEEK" | "WEEKOFYEAR" | "QUARTER" | "HOUR" | "MINUTE" | "SECOND" => {
            (Some(DataType::Int), TransformKind::Expression, true)
        }
        "TIMESTAMPDIFF" | "SECONDS_DIFF" | "MINUTES_DIFF" | "HOURS_DIFF" | "DAYS_DIFF"
        | "WEEKS_DIFF" | "MONTHS_DIFF" | "YEARS_DIFF" | "UNIX_TIMESTAMP" => {
            (Some(DataType::BigInt), TransformKind::Expression, true)
        }
        "DATE_ADD" | "DATE_SUB" | "ADDDATE" | "SUBDATE" | "DAYS_ADD" | "DAYS_SUB" | "WEEKS_ADD"
        | "WEEKS_SUB" | "MONTHS_ADD" | "MONTHS_SUB" | "YEARS_ADD" | "YEARS_SUB" | "HOURS_ADD"
        | "HOURS_SUB" | "MINUTES_ADD" | "MINUTES_SUB" | "SECONDS_ADD" | "SECONDS_SUB" => (
            first.or(Some(DataType::Timestamp {
                precision: 6,
                tz: TimestampTz::Ntz,
            })),
            TransformKind::Expression,
            true,
        ),
        "DATE_FORMAT" | "FROM_UNIXTIME" => {
            (Some(DataType::String), TransformKind::Expression, true)
        }

        // Collection / Array / Map functions
        "ARRAY_FLATTEN" => {
            let flat = match first {
                Some(DataType::Array(inner)) => Some(*inner),
                other => other,
            };
            (flat, TransformKind::Expression, true)
        }
        "ARRAY_COMPACT" | "ARRAY_DISTINCT" | "ARRAY_SORT" | "ARRAY_REVERSE" | "ARRAY_SLICE" => {
            (first, TransformKind::Expression, true)
        }
        "ARRAY_CONCAT" | "ARRAY_UNION" | "ARRAY_INTERSECT" | "ARRAY_EXCEPT" => (
            args.iter().find_map(|a| a.clone()),
            TransformKind::Expression,
            true,
        ),
        "ARRAY" => (
            args.iter()
                .find_map(|a| a.clone())
                .map(|t| DataType::Array(Box::new(t))),
            TransformKind::Expression,
            false,
        ),
        "ARRAY_SIZE" | "CARDINALITY" | "SIZE" | "MAP_SIZE" => {
            (Some(DataType::BigInt), TransformKind::Expression, true)
        }
        "ARRAY_JOIN" => (Some(DataType::String), TransformKind::Expression, true),
        "SPLIT_BY_STRING" | "SPLIT_BY_CHAR" => (
            Some(DataType::Array(Box::new(DataType::String))),
            TransformKind::Expression,
            true,
        ),
        "ELEMENT_AT" => {
            let ty = match first {
                Some(DataType::Array(inner)) => Some(*inner),
                Some(DataType::Map(_, v)) => Some(*v),
                _ => None,
            };
            (ty, TransformKind::Expression, true)
        }
        "MAP_KEYS" => {
            let ty = match first {
                Some(DataType::Map(k, _)) => Some(DataType::Array(k)),
                _ => None,
            };
            (ty, TransformKind::Expression, true)
        }
        "MAP_VALUES" => {
            let ty = match first {
                Some(DataType::Map(_, v)) => Some(DataType::Array(v)),
                _ => None,
            };
            (ty, TransformKind::Expression, true)
        }

        // Boolean predicates
        "ISNULL" => (Some(DataType::Boolean), TransformKind::Expression, false),
        "ARRAY_CONTAINS" | "ARRAY_OVERLAP" | "ARRAYS_OVERLAP" | "MAP_CONTAINS_KEY"
        | "MAP_CONTAINS_VALUE" | "STARTS_WITH" | "ENDS_WITH" | "REGEXP_LIKE" => {
            (Some(DataType::Boolean), TransformKind::Expression, true)
        }

        // Conditionals & multi-arg
        "IF" => (
            args.get(1)
                .and_then(Option::as_ref)
                .or_else(|| args.get(2).and_then(Option::as_ref))
                .cloned(),
            TransformKind::Expression,
            true,
        ),
        "NULLIF" => (first, TransformKind::Expression, true),
        "COALESCE" | "IFNULL" | "GREATEST" | "LEAST" => {
            let ty = args.iter().find_map(|a| a.clone());
            (ty, TransformKind::Expression, true)
        }

        // Strings & lengths
        "LENGTH" | "CHAR_LENGTH" | "CHARACTER_LENGTH" | "OCTET_LENGTH" | "BIT_LENGTH" | "INSTR"
        | "LOCATE" | "STRPOS" => (Some(DataType::Int), TransformKind::Expression, true),
        "CONCAT" | "CONCAT_WS" | "LOWER" | "UPPER" | "SUBSTR" | "SUBSTRING" | "TRIM" | "LTRIM"
        | "RTRIM" | "REPLACE" | "REGEXP_REPLACE" | "REGEXP_EXTRACT" | "SPLIT_PART" | "LPAD"
        | "RPAD" | "LEFT" | "RIGHT" | "REVERSE" | "MD5" | "SHA2" | "HEX" | "TO_BASE64"
        | "FROM_BASE64" => (Some(DataType::String), TransformKind::Expression, true),

        // Numeric / math
        "POWER" | "POW" | "SQRT" | "EXP" | "LN" | "LOG" | "LOG2" | "LOG10" | "SIN" | "COS"
        | "TAN" => (Some(DataType::Double), TransformKind::Expression, true),
        "CEIL" | "CEILING" | "FLOOR" => (Some(DataType::BigInt), TransformKind::Expression, true),
        "ROUND" | "TRUNCATE" | "ABS" => (
            first.or(Some(DataType::Double)),
            TransformKind::Expression,
            true,
        ),

        // Identifiers
        "UUID_V4" | "UUID_V7" => (Some(DataType::Uuid), TransformKind::Expression, false),

        _ => (first, TransformKind::Expression, true),
    }
}

fn infer_expr_name(expr: &Expr, idx: usize) -> String {
    match expr {
        Expr::Ident(id) => id.value.clone(),
        Expr::CompoundIdent(parts) => parts
            .last()
            .map(|p| p.value.clone())
            .unwrap_or_else(|| format!("col_{idx}")),
        Expr::Function { name, .. } => name
            .parts
            .last()
            .map(|p| p.value.to_ascii_lowercase())
            .unwrap_or_else(|| format!("col_{idx}")),
        _ => format!("col_{idx}"),
    }
}

const fn promote_transform(current: TransformKind, target: TransformKind) -> TransformKind {
    match current {
        TransformKind::Aggregate | TransformKind::Window => current,
        _ => target,
    }
}

fn merge_origins(slices: &[&[ColumnOrigin]]) -> Vec<ColumnOrigin> {
    let mut set = BTreeSet::new();
    for s in slices {
        for item in *s {
            set.insert(item.clone());
        }
    }
    set.into_iter().collect()
}

fn dedup_origins(origins: Vec<ColumnOrigin>) -> Vec<ColumnOrigin> {
    let set: BTreeSet<ColumnOrigin> = origins.into_iter().collect();
    set.into_iter().collect()
}
