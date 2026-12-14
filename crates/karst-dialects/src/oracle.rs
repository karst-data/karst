//! Oracle SQL / PL/SQL -> Apache Doris 4.x Nereids AST rewrite pass.

use karst_syntax::ast::{BinaryOperator, Expr, Ident, Query, TableRef};
use karst_syntax::Span;

use crate::dialect::{RewriteNote, RewritePass};
use crate::postgres::push_concat_arg;
use crate::walk::visit_query_exprs_mut;

#[derive(Debug, Clone, Copy, Default)]
pub struct OraclePass;

impl RewritePass for OraclePass {
    fn name(&self) -> &'static str {
        "oracle_to_doris"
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
                "NVL" if args.len() == 2 => {
                    name.parts[0] = Ident::new("COALESCE", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote NVL -> COALESCE".to_string(),
                    });
                }
                "NVL2" if args.len() == 3 => {
                    let probe = args[0].clone();
                    let not_null_val = args[1].clone();
                    let null_val = args[2].clone();
                    name.parts[0] = Ident::new("IF", false, Span::default());
                    *args = vec![
                        Expr::IsNull {
                            expr: Box::new(probe),
                            negated: true,
                        },
                        not_null_val,
                        null_val,
                    ];
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote NVL2(x, a, b) -> IF(x IS NOT NULL, a, b)".to_string(),
                    });
                }
                "DECODE" if args.len() >= 3 => {
                    let target = args[0].clone();
                    let rest = &args[1..];
                    let (pairs, rem) = rest.as_chunks::<2>();
                    let when_then = pairs
                        .iter()
                        .map(|[k, v]| {
                            (
                                Expr::BinaryOp {
                                    left: Box::new(target.clone()),
                                    op: BinaryOperator::NullSafeEq,
                                    right: Box::new(k.clone()),
                                },
                                v.clone(),
                            )
                        })
                        .collect();
                    let else_expr = rem.first().cloned().map(Box::new);
                    *expr = Expr::Case {
                        operand: None,
                        when_then,
                        else_expr,
                    };
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote DECODE(...) -> CASE WHEN ... <=> ... THEN ... END"
                            .to_string(),
                    });
                }
                "SYSDATE" | "SYSTIMESTAMP" if args.is_empty() => {
                    name.parts[0] = Ident::new("NOW", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: format!("rewrote {fn_upper}() -> NOW()"),
                    });
                }
                "SYS_GUID" if args.is_empty() => {
                    name.parts[0] = Ident::new("UUID", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote SYS_GUID() -> UUID()".to_string(),
                    });
                }
                "TO_CHAR" if args.len() == 2 => {
                    name.parts[0] = Ident::new("DATE_FORMAT", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote TO_CHAR(ts, fmt) -> DATE_FORMAT(ts, fmt)".to_string(),
                    });
                }
                "TO_CHAR" if args.len() == 1 => {
                    *expr = Expr::Cast {
                        expr: Box::new(args[0].clone()),
                        data_type: "STRING".to_string(),
                        try_cast: false,
                    };
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote TO_CHAR(x) -> CAST(x AS STRING)".to_string(),
                    });
                }
                "TO_NUMBER" if args.len() == 1 => {
                    *expr = Expr::Cast {
                        expr: Box::new(args[0].clone()),
                        data_type: "DOUBLE".to_string(),
                        try_cast: false,
                    };
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote TO_NUMBER(x) -> CAST(x AS DOUBLE)".to_string(),
                    });
                }
                "TO_DATE" | "TO_TIMESTAMP" if args.len() == 2 => {
                    name.parts[0] = Ident::new("STR_TO_DATE", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: format!("rewrote {fn_upper}(s, fmt) -> STR_TO_DATE(s, fmt)"),
                    });
                }
                "LISTAGG" if args.len() == 1 || args.len() == 2 => {
                    name.parts[0] = Ident::new("GROUP_CONCAT", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote LISTAGG -> GROUP_CONCAT".to_string(),
                    });
                }
                "REGEXP_LIKE" if args.len() == 2 => {
                    *expr = Expr::BinaryOp {
                        left: Box::new(args[0].clone()),
                        op: BinaryOperator::Regexp,
                        right: Box::new(args[1].clone()),
                    };
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote REGEXP_LIKE(s, pat) -> s REGEXP pat".to_string(),
                    });
                }
                "ADD_MONTHS" if args.len() == 2 => {
                    let ts = args[0].clone();
                    let interval = Expr::Interval {
                        value: Box::new(args[1].clone()),
                        unit: "MONTH".to_string(),
                    };
                    name.parts[0] = Ident::new("DATE_ADD", false, Span::default());
                    *args = vec![ts, interval];
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote ADD_MONTHS(d, n) -> DATE_ADD(d, INTERVAL n MONTH)"
                            .to_string(),
                    });
                }
                "TRUNC" if args.len() == 2 => {
                    if let Expr::String(unit) = &args[1] {
                        let unit_lower = unit.trim().to_ascii_lowercase();
                        name.parts[0] = Ident::new("DATE_TRUNC", false, Span::default());
                        args[1] = Expr::String(unit_lower.clone());
                        notes.push(RewriteNote {
                            rule: self.name().to_string(),
                            message: format!(
                                "rewrote Oracle TRUNC(ts, unit) -> DATE_TRUNC(ts, '{unit_lower}')"
                            ),
                        });
                    }
                }
                _ => {}
            }
        });
    }
}
