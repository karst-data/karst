//! Databricks SQL -> Apache Doris 4.x Nereids AST rewrite pass.

use karst_syntax::ast::{BinaryOperator, Expr, Ident, Query, TableRef};
use karst_syntax::Span;

use crate::dialect::{RewriteNote, RewritePass};
use crate::postgres::push_concat_arg;
use crate::walk::visit_query_exprs_mut;

#[derive(Debug, Clone, Copy, Default)]
pub struct DatabricksPass;

fn extract_unit_arg(expr: &Expr) -> Option<String> {
    match expr {
        Expr::String(s) => Some(s.trim().to_ascii_uppercase()),
        Expr::Ident(id) => Some(id.value.trim().to_ascii_uppercase()),
        _ => None,
    }
}

impl RewritePass for DatabricksPass {
    fn name(&self) -> &'static str {
        "databricks_to_doris"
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

            let Expr::Function {
                name,
                distinct,
                args,
                ..
            } = expr
            else {
                return;
            };
            if name.parts.len() != 1 {
                return;
            }
            let fn_upper = name.parts[0].value.to_ascii_uppercase();
            match fn_upper.as_str() {
                "TRY_DIVIDE" if args.len() == 2 => {
                    let num = args[0].clone();
                    let den = args[1].clone();
                    let cond = Expr::BinaryOp {
                        left: Box::new(Expr::BinaryOp {
                            left: Box::new(den.clone()),
                            op: BinaryOperator::Eq,
                            right: Box::new(Expr::Number("0".to_string())),
                        }),
                        op: BinaryOperator::Or,
                        right: Box::new(Expr::IsNull {
                            expr: Box::new(den.clone()),
                            negated: false,
                        }),
                    };
                    name.parts[0] = Ident::new("IF", false, Span::default());
                    *args = vec![
                        cond,
                        Expr::Null,
                        Expr::BinaryOp {
                            left: Box::new(num),
                            op: BinaryOperator::Divide,
                            right: Box::new(den),
                        },
                    ];
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote TRY_DIVIDE(a, b) -> IF(b = 0 OR b IS NULL, NULL, a / b)"
                            .to_string(),
                    });
                }
                "NVL" | "IFNULL" if args.len() == 2 => {
                    name.parts[0] = Ident::new("COALESCE", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: format!("rewrote {fn_upper} -> COALESCE"),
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
                "CONTAINS" if args.len() == 2 => {
                    let instr = Expr::Function {
                        name: TableRef {
                            parts: vec![Ident::new("INSTR", false, Span::default())],
                            span: Span::default(),
                        },
                        distinct: false,
                        args: vec![args[0].clone(), args[1].clone()],
                        filter: None,
                        over: None,
                    };
                    *expr = Expr::BinaryOp {
                        left: Box::new(instr),
                        op: BinaryOperator::Gt,
                        right: Box::new(Expr::Number("0".to_string())),
                    };
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote CONTAINS(s, sub) -> INSTR(s, sub) > 0".to_string(),
                    });
                }
                "STARTSWITH" if args.len() == 2 => {
                    name.parts[0] = Ident::new("STARTS_WITH", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote STARTSWITH -> STARTS_WITH".to_string(),
                    });
                }
                "ENDSWITH" if args.len() == 2 => {
                    name.parts[0] = Ident::new("ENDS_WITH", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote ENDSWITH -> ENDS_WITH".to_string(),
                    });
                }
                "DATE_TRUNC" if args.len() == 2 && matches!(args[0], Expr::String(_)) => {
                    if !matches!(args[1], Expr::String(_)) {
                        args.swap(0, 1);
                        if let Expr::String(ref mut u) = args[1] {
                            *u = u.trim().to_ascii_lowercase();
                        }
                        notes.push(RewriteNote {
                            rule: self.name().to_string(),
                            message:
                                "reordered Databricks DATE_TRUNC('unit', ts) -> DATE_TRUNC(ts, 'unit')"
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
                                "rewrote Databricks DATEADD({unit_upper}, n, ts) -> DATE_ADD(ts, INTERVAL n {unit_upper})"
                            ),
                        });
                    }
                }
                "COLLECT_LIST" => {
                    name.parts[0] = Ident::new("ARRAY_AGG", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote COLLECT_LIST -> ARRAY_AGG".to_string(),
                    });
                }
                "COLLECT_SET" => {
                    *distinct = true;
                    name.parts[0] = Ident::new("ARRAY_AGG", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote COLLECT_SET -> ARRAY_AGG(DISTINCT ...)".to_string(),
                    });
                }
                "GET_JSON_OBJECT" => {
                    name.parts[0] = Ident::new("JSON_EXTRACT_STRING", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote GET_JSON_OBJECT -> JSON_EXTRACT_STRING".to_string(),
                    });
                }
                "TO_JSON" if args.len() == 1 => {
                    *expr = Expr::Cast {
                        expr: Box::new(args[0].clone()),
                        data_type: "STRING".to_string(),
                        try_cast: false,
                    };
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote TO_JSON(x) -> CAST(x AS STRING)".to_string(),
                    });
                }
                "SIZE" => {
                    name.parts[0] = Ident::new("ARRAY_SIZE", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote SIZE -> ARRAY_SIZE".to_string(),
                    });
                }
                "SORT_ARRAY" => {
                    name.parts[0] = Ident::new("ARRAY_SORT", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote SORT_ARRAY -> ARRAY_SORT".to_string(),
                    });
                }
                "SPLIT" if args.len() == 2 => {
                    name.parts[0] = Ident::new("SPLIT_BY_REGEXP", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote SPLIT -> SPLIT_BY_REGEXP".to_string(),
                    });
                }
                "TO_UNIX_TIMESTAMP" => {
                    name.parts[0] = Ident::new("UNIX_TIMESTAMP", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote TO_UNIX_TIMESTAMP -> UNIX_TIMESTAMP".to_string(),
                    });
                }
                "REGEXP_LIKE" | "RLIKE" if args.len() == 2 => {
                    *expr = Expr::BinaryOp {
                        left: Box::new(args[0].clone()),
                        op: BinaryOperator::Regexp,
                        right: Box::new(args[1].clone()),
                    };
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: format!("rewrote {fn_upper}(s, pat) -> s REGEXP pat"),
                    });
                }
                _ => {}
            }
        });
    }
}
