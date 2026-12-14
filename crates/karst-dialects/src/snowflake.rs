//! Snowflake -> Apache Doris 4.x Nereids AST rewrite pass.

use karst_syntax::ast::{BinaryOperator, Expr, Ident, Query, TableRef};
use karst_syntax::Span;

use crate::dialect::{RewriteNote, RewritePass};
use crate::postgres::push_concat_arg;
use crate::walk::visit_query_exprs_mut;

#[derive(Debug, Clone, Copy, Default)]
pub struct SnowflakePass;

fn extract_unit_arg(expr: &Expr) -> Option<String> {
    match expr {
        Expr::String(s) => Some(s.trim().to_ascii_uppercase()),
        Expr::Ident(id) => Some(id.value.trim().to_ascii_uppercase()),
        _ => None,
    }
}

impl RewritePass for SnowflakePass {
    fn name(&self) -> &'static str {
        "snowflake_to_doris"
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
                "EQUAL_NULL" if args.len() == 2 => {
                    let left = args[0].clone();
                    let right = args[1].clone();
                    *expr = Expr::BinaryOp {
                        left: Box::new(left),
                        op: BinaryOperator::NullSafeEq,
                        right: Box::new(right),
                    };
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote EQUAL_NULL(a, b) -> (a <=> b)".to_string(),
                    });
                }
                "IFF" if args.len() == 3 => {
                    name.parts[0] = Ident::new("IF", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote IFF -> IF".to_string(),
                    });
                }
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
                "ZEROIFNULL" if args.len() == 1 => {
                    name.parts[0] = Ident::new("COALESCE", false, Span::default());
                    args.push(Expr::Number("0".to_string()));
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote ZEROIFNULL(x) -> COALESCE(x, 0)".to_string(),
                    });
                }
                "DATE_TRUNC" if args.len() == 2 && matches!(args[0], Expr::String(_)) => {
                    if !matches!(args[1], Expr::String(_)) {
                        args.swap(0, 1);
                        notes.push(RewriteNote {
                            rule: self.name().to_string(),
                            message:
                                "reordered Snowflake DATE_TRUNC('unit', ts) -> DATE_TRUNC(ts, 'unit')"
                                    .to_string(),
                        });
                    }
                }
                "DATEADD" if args.len() == 3 => {
                    if let Some(unit_upper) = extract_unit_arg(&args[0]) {
                        let interval = Expr::Interval {
                            value: Box::new(args[1].clone()),
                            unit: unit_upper.clone(),
                        };
                        let ts = args[2].clone();
                        name.parts[0] = Ident::new("DATE_ADD", false, Span::default());
                        *args = vec![ts, interval];
                        notes.push(RewriteNote {
                            rule: self.name().to_string(),
                            message: format!(
                                "rewrote Snowflake DATEADD({unit_upper}, n, ts) -> DATE_ADD(ts, INTERVAL n {unit_upper})"
                            ),
                        });
                    }
                }
                "DATEDIFF" if args.len() == 3 => {
                    if let Some(unit_upper) = extract_unit_arg(&args[0]) {
                        if unit_upper == "DAY" {
                            let start_dt = args[1].clone();
                            let end_dt = args[2].clone();
                            *args = vec![end_dt, start_dt];
                            notes.push(RewriteNote {
                                rule: self.name().to_string(),
                                message:
                                    "rewrote Snowflake DATEDIFF(day, start, end) -> DATEDIFF(end, start)"
                                        .to_string(),
                            });
                        }
                    }
                }
                "PARSE_JSON" if args.len() == 1 => {
                    name.parts[0] = Ident::new("JSON_PARSE", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote PARSE_JSON -> JSON_PARSE".to_string(),
                    });
                }
                "TO_VARCHAR" if args.len() == 1 => {
                    let inner = args[0].clone();
                    *expr = Expr::Cast {
                        expr: Box::new(inner),
                        data_type: "STRING".to_string(),
                        try_cast: false,
                    };
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote TO_VARCHAR(x) -> CAST(x AS STRING)".to_string(),
                    });
                }
                "LISTAGG" if args.len() == 2 => {
                    name.parts[0] = Ident::new("GROUP_CONCAT", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote LISTAGG -> GROUP_CONCAT".to_string(),
                    });
                }
                _ => {}
            }
        });
    }
}
