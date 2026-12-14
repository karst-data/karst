//! Rewrites ANSI SQL `agg(...) FILTER (WHERE cond)` into Doris-compatible `agg(CASE WHEN cond THEN ... END)`.

use karst_syntax::ast::{Expr, Query};

use crate::dialect::{RewriteNote, RewritePass};
use crate::walk::visit_query_exprs_mut;

#[derive(Debug, Clone, Copy, Default)]
pub struct FilterClausePass;

impl RewritePass for FilterClausePass {
    fn name(&self) -> &'static str {
        "filter_clause_to_doris"
    }

    fn rewrite_query(
        &self,
        query: &mut Query,
        notes: &mut Vec<RewriteNote>,
        _warnings: &mut Vec<String>,
    ) {
        visit_query_exprs_mut(query, &mut |expr| {
            let Expr::Function {
                name, args, filter, ..
            } = expr
            else {
                return;
            };
            let Some(cond) = filter.take() else {
                return;
            };

            let fn_upper = name
                .parts
                .last()
                .map(|p| p.value.to_ascii_uppercase())
                .unwrap_or_default();
            if fn_upper == "COUNT"
                && (args.is_empty()
                    || (args.len() == 1 && matches!(&args[0], Expr::Ident(id) if id.value == "*")))
            {
                *args = vec![Expr::Case {
                    operand: None,
                    when_then: vec![(*cond, Expr::Number("1".to_string()))],
                    else_expr: None,
                }];
                notes.push(RewriteNote {
                    rule: self.name().to_string(),
                    message:
                        "rewrote COUNT(*) FILTER (WHERE ...) -> COUNT(CASE WHEN ... THEN 1 END)"
                            .to_string(),
                });
            } else if !args.is_empty() {
                let first = args[0].clone();
                args[0] = Expr::Case {
                    operand: None,
                    when_then: vec![(*cond, first)],
                    else_expr: None,
                };
                notes.push(RewriteNote {
                    rule: self.name().to_string(),
                    message: format!(
                        "rewrote {fn_upper}(...) FILTER (WHERE ...) -> {fn_upper}(CASE WHEN ... END)"
                    ),
                });
            }
        });
    }
}
