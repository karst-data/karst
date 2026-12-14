//! Google BigQuery Standard SQL -> Apache Doris 4.x Nereids AST rewrite pass.

use karst_syntax::ast::{BinaryOperator, Expr, Ident, Query, TableRef};
use karst_syntax::Span;

use crate::dialect::{RewriteNote, RewritePass};
use crate::postgres::push_concat_arg;
use crate::walk::visit_query_exprs_mut;

#[derive(Debug, Clone, Copy, Default)]
pub struct BigQueryPass;

impl RewritePass for BigQueryPass {
    fn name(&self) -> &'static str {
        "bigquery_to_doris"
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
                "REGEXP_CONTAINS" if args.len() == 2 => {
                    let left = args[0].clone();
                    let right = args[1].clone();
                    *expr = Expr::BinaryOp {
                        left: Box::new(left),
                        op: BinaryOperator::Regexp,
                        right: Box::new(right),
                    };
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote REGEXP_CONTAINS(s, pat) -> s REGEXP pat".to_string(),
                    });
                }
                "SAFE_DIVIDE" if args.len() == 2 => {
                    let num = args[0].clone();
                    let den = args[1].clone();
                    name.parts[0] = Ident::new("IF", false, Span::default());
                    *args = vec![
                        Expr::BinaryOp {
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
                        },
                        Expr::Null,
                        Expr::BinaryOp {
                            left: Box::new(num),
                            op: BinaryOperator::Divide,
                            right: Box::new(den),
                        },
                    ];
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote SAFE_DIVIDE(a, b) -> IF(b = 0 OR b IS NULL, NULL, a / b)"
                            .to_string(),
                    });
                }
                "IFNULL" if args.len() == 2 => {
                    name.parts[0] = Ident::new("COALESCE", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote IFNULL -> COALESCE".to_string(),
                    });
                }
                "ARRAY_LENGTH" if args.len() == 1 => {
                    name.parts[0] = Ident::new("ARRAY_SIZE", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote ARRAY_LENGTH -> ARRAY_SIZE".to_string(),
                    });
                }
                "STRING_AGG" if args.len() == 2 => {
                    name.parts[0] = Ident::new("GROUP_CONCAT", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote STRING_AGG -> GROUP_CONCAT".to_string(),
                    });
                }
                "JSON_VALUE" | "JSON_EXTRACT_SCALAR" if args.len() == 2 => {
                    name.parts[0] = Ident::new("JSON_EXTRACT_STRING", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: format!("rewrote {fn_upper} -> JSON_EXTRACT_STRING"),
                    });
                }
                "FORMAT_TIMESTAMP" | "FORMAT_DATE" if args.len() == 2 => {
                    args.swap(0, 1);
                    name.parts[0] = Ident::new("DATE_FORMAT", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: format!("rewrote {fn_upper}(fmt, ts) -> DATE_FORMAT(ts, fmt)"),
                    });
                }
                "PARSE_DATE" if args.len() == 2 => {
                    args.swap(0, 1);
                    name.parts[0] = Ident::new("STR_TO_DATE", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote PARSE_DATE(fmt, s) -> STR_TO_DATE(s, fmt)".to_string(),
                    });
                }
                "DATE_TRUNC" if args.len() == 2 => {
                    if let Expr::Ident(id) = &args[1] {
                        let orig = id.value.clone();
                        let unit = orig.to_ascii_lowercase();
                        args[1] = Expr::String(unit.clone());
                        notes.push(RewriteNote {
                            rule: self.name().to_string(),
                            message: format!(
                                "rewrote DATE_TRUNC(dt, {orig}) -> DATE_TRUNC(dt, '{unit}')"
                            ),
                        });
                    }
                }
                "TO_JSON_STRING" if args.len() == 1 => {
                    let inner = args[0].clone();
                    *expr = Expr::Cast {
                        expr: Box::new(inner),
                        data_type: "STRING".to_string(),
                        try_cast: false,
                    };
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote TO_JSON_STRING(x) -> CAST(x AS STRING)".to_string(),
                    });
                }
                _ => {}
            }
        });
    }
}
