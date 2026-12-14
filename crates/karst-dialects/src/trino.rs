//! Trino / Presto -> Apache Doris 4.x Nereids AST rewrite pass.

use karst_syntax::ast::{BinaryOperator, Expr, Ident, Query, TableRef};
use karst_syntax::Span;

use crate::dialect::{RewriteNote, RewritePass};
use crate::postgres::push_concat_arg;
use crate::walk::visit_query_exprs_mut;

#[derive(Debug, Clone, Copy, Default)]
pub struct TrinoPass;

impl RewritePass for TrinoPass {
    fn name(&self) -> &'static str {
        "trino_to_doris"
    }

    fn rewrite_query(
        &self,
        query: &mut Query,
        notes: &mut Vec<RewriteNote>,
        _warnings: &mut Vec<String>,
    ) {
        visit_query_exprs_mut(query, &mut |expr| {
            // Rewrite `a || b` into flattened `CONCAT(a, b, ...)`
            if let Expr::BinaryOp {
                op: BinaryOperator::Concat,
                ..
            } = expr
            {
                let taken = std::mem::replace(expr, Expr::Null);
                if let Expr::BinaryOp { left, right, .. } = taken {
                    let mut concat_args = Vec::new();
                    push_concat_arg(&mut concat_args, *left);
                    push_concat_arg(&mut concat_args, *right);
                    *expr = Expr::Function {
                        name: TableRef {
                            parts: vec![Ident::new("CONCAT", false, Span::default())],
                            span: Span::default(),
                        },
                        distinct: false,
                        args: concat_args,
                        filter: None,
                        over: None,
                    };
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote `||` concatenation -> CONCAT(...)".to_string(),
                    });
                }
                return;
            }

            // Rewrite `REGEXP_LIKE(s, pat)` -> `s REGEXP pat`
            if let Expr::Function { name, args, .. } = expr {
                if name.parts.len() == 1
                    && name.parts[0].value.eq_ignore_ascii_case("REGEXP_LIKE")
                    && args.len() == 2
                {
                    let left = args[0].clone();
                    let right = args[1].clone();
                    *expr = Expr::BinaryOp {
                        left: Box::new(left),
                        op: BinaryOperator::Regexp,
                        right: Box::new(right),
                    };
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote REGEXP_LIKE(s, pat) -> s REGEXP pat".to_string(),
                    });
                    return;
                }
            }

            let Expr::Function { name, args, .. } = expr else {
                return;
            };
            if name.parts.len() != 1 {
                return;
            }
            let fn_upper = name.parts[0].value.to_ascii_uppercase();
            match fn_upper.as_str() {
                "DATE_TRUNC" if args.len() == 2 && matches!(args[0], Expr::String(_)) => {
                    if !matches!(args[1], Expr::String(_)) {
                        args.swap(0, 1);
                        notes.push(RewriteNote {
                            rule: self.name().to_string(),
                            message:
                                "reordered Trino DATE_TRUNC('unit', ts) -> DATE_TRUNC(ts, 'unit')"
                                    .to_string(),
                        });
                    }
                }
                "DATE_ADD" if args.len() == 3 => {
                    if let Expr::String(unit) = &args[0] {
                        let unit_raw = unit.clone();
                        let unit_upper = unit_raw.trim().to_ascii_uppercase();
                        let interval = Expr::Interval {
                            value: Box::new(args[1].clone()),
                            unit: unit_upper.clone(),
                        };
                        let ts = args[2].clone();
                        *args = vec![ts, interval];
                        notes.push(RewriteNote {
                            rule: self.name().to_string(),
                            message: format!(
                                "rewrote Trino DATE_ADD('{unit_raw}', n, ts) -> DATE_ADD(ts, INTERVAL n {unit_upper})"
                            ),
                        });
                    }
                }
                "DATE_DIFF" if args.len() == 3 => {
                    if let Expr::String(unit) = &args[0] {
                        if unit.eq_ignore_ascii_case("day") {
                            let start_dt = args[1].clone();
                            let end_dt = args[2].clone();
                            name.parts[0] = Ident::new("DATEDIFF", false, Span::default());
                            *args = vec![end_dt, start_dt];
                            notes.push(RewriteNote {
                                rule: self.name().to_string(),
                                message:
                                    "rewrote Trino DATE_DIFF('day', start, end) -> DATEDIFF(end, start)"
                                        .to_string(),
                            });
                        }
                    }
                }
                "CARDINALITY" => {
                    name.parts[0] = Ident::new("ARRAY_SIZE", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote CARDINALITY -> ARRAY_SIZE".to_string(),
                    });
                }
                "CONTAINS" if args.len() == 2 => {
                    name.parts[0] = Ident::new("ARRAY_CONTAINS", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote CONTAINS -> ARRAY_CONTAINS".to_string(),
                    });
                }
                "JSON_EXTRACT_SCALAR" => {
                    name.parts[0] = Ident::new("JSON_EXTRACT_STRING", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote JSON_EXTRACT_SCALAR -> JSON_EXTRACT_STRING".to_string(),
                    });
                }
                "ARBITRARY" => {
                    name.parts[0] = Ident::new("ANY_VALUE", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote ARBITRARY -> ANY_VALUE".to_string(),
                    });
                }
                "APPROX_DISTINCT" => {
                    name.parts[0] = Ident::new("APPROX_COUNT_DISTINCT", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote APPROX_DISTINCT -> APPROX_COUNT_DISTINCT".to_string(),
                    });
                }
                _ => {}
            }
        });
    }
}
