//! DuckDB -> Apache Doris 4.x Nereids AST rewrite pass.

use karst_syntax::ast::{BinaryOperator, Expr, Ident, Query, TableRef};
use karst_syntax::Span;

use crate::dialect::{RewriteNote, RewritePass};
use crate::postgres::push_concat_arg;
use crate::walk::visit_query_exprs_mut;

#[derive(Debug, Clone, Copy, Default)]
pub struct DuckDbPass;

fn extract_unit_arg(expr: &Expr) -> Option<String> {
    match expr {
        Expr::String(s) => Some(s.trim().to_ascii_uppercase()),
        Expr::Ident(id) => Some(id.value.trim().to_ascii_uppercase()),
        _ => None,
    }
}

impl RewritePass for DuckDbPass {
    fn name(&self) -> &'static str {
        "duckdb_to_doris"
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

            let Expr::Function { name, args, .. } = expr else {
                return;
            };
            if name.parts.len() != 1 {
                return;
            }
            let fn_upper = name.parts[0].value.to_ascii_uppercase();
            match fn_upper.as_str() {
                "STRING_AGG" | "LISTAGG" if args.len() == 1 || args.len() == 2 => {
                    name.parts[0] = Ident::new("GROUP_CONCAT", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: format!("rewrote {fn_upper} -> GROUP_CONCAT"),
                    });
                }
                "LIST" if args.len() == 1 => {
                    name.parts[0] = Ident::new("ARRAY_AGG", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote LIST -> ARRAY_AGG".to_string(),
                    });
                }
                "LIST_VALUE" => {
                    name.parts[0] = Ident::new("ARRAY", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote LIST_VALUE -> ARRAY".to_string(),
                    });
                }
                "STRFTIME" if args.len() == 2 => {
                    name.parts[0] = Ident::new("DATE_FORMAT", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote STRFTIME -> DATE_FORMAT".to_string(),
                    });
                }
                "STRPTIME" if args.len() == 2 => {
                    name.parts[0] = Ident::new("STR_TO_DATE", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote STRPTIME -> STR_TO_DATE".to_string(),
                    });
                }
                "EPOCH" if args.len() == 1 => {
                    name.parts[0] = Ident::new("UNIX_TIMESTAMP", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote EPOCH -> UNIX_TIMESTAMP".to_string(),
                    });
                }
                "TO_TIMESTAMP" if args.len() == 1 => {
                    name.parts[0] = Ident::new("FROM_UNIXTIME", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote TO_TIMESTAMP -> FROM_UNIXTIME".to_string(),
                    });
                }
                "DATE_TRUNC"
                    if args.len() == 2
                        && matches!(args[0], Expr::String(_))
                        && !matches!(args[1], Expr::String(_)) =>
                {
                    args.swap(0, 1);
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message:
                            "reordered DuckDB DATE_TRUNC('unit', ts) -> DATE_TRUNC(ts, 'unit')"
                                .to_string(),
                    });
                }
                "DATE_DIFF" if args.len() == 3 => {
                    if let Some(unit_upper) = extract_unit_arg(&args[0]) {
                        let start_dt = args[1].clone();
                        let end_dt = args[2].clone();
                        if unit_upper == "DAY" || unit_upper == "DAYS" {
                            name.parts[0] = Ident::new("DATEDIFF", false, Span::default());
                            *args = vec![end_dt, start_dt];
                            notes.push(RewriteNote {
                                rule: self.name().to_string(),
                                message:
                                    "rewrote DuckDB DATE_DIFF('day', start, end) -> DATEDIFF(end, start)"
                                        .to_string(),
                            });
                        } else {
                            name.parts[0] = Ident::new("TIMESTAMPDIFF", false, Span::default());
                            args[0] = Expr::Ident(Ident::new(&unit_upper, false, Span::default()));
                            notes.push(RewriteNote {
                                rule: self.name().to_string(),
                                message: format!(
                                    "rewrote DuckDB DATE_DIFF('{unit_upper}', ...) -> TIMESTAMPDIFF({unit_upper}, ...)"
                                ),
                            });
                        }
                    }
                }
                "REGEXP_MATCHES" if args.len() == 2 => {
                    let left = args[0].clone();
                    let right = args[1].clone();
                    *expr = Expr::BinaryOp {
                        left: Box::new(left),
                        op: BinaryOperator::Regexp,
                        right: Box::new(right),
                    };
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote REGEXP_MATCHES(s, pat) -> s REGEXP pat".to_string(),
                    });
                }
                "IFNULL" if args.len() == 2 => {
                    name.parts[0] = Ident::new("COALESCE", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote IFNULL -> COALESCE".to_string(),
                    });
                }
                "STRPOS" if args.len() == 2 => {
                    name.parts[0] = Ident::new("INSTR", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote STRPOS -> INSTR".to_string(),
                    });
                }
                "LEN" | "STRLEN" if args.len() == 1 => {
                    name.parts[0] = Ident::new("LENGTH", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: format!("rewrote {fn_upper} -> LENGTH"),
                    });
                }
                _ => {}
            }
        });
    }
}
