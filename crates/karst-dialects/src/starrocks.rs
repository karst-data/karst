//! StarRocks -> Apache Doris 4.x Nereids AST rewrite pass.

use karst_syntax::ast::{BinaryOperator, Expr, Ident, Query, TableRef};
use karst_syntax::Span;

use crate::dialect::{RewriteNote, RewritePass};
use crate::postgres::push_concat_arg;
use crate::walk::visit_query_exprs_mut;

#[derive(Debug, Clone, Copy, Default)]
pub struct StarRocksPass;

impl RewritePass for StarRocksPass {
    fn name(&self) -> &'static str {
        "starrocks_to_doris"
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
                "ARRAY_LENGTH" if args.len() == 1 => {
                    name.parts[0] = Ident::new("ARRAY_SIZE", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote ARRAY_LENGTH -> ARRAY_SIZE".to_string(),
                    });
                }
                "PARSE_JSON" if args.len() == 1 => {
                    name.parts[0] = Ident::new("JSON_PARSE", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote PARSE_JSON -> JSON_PARSE".to_string(),
                    });
                }
                "GET_JSON_STRING" if args.len() == 2 => {
                    name.parts[0] = Ident::new("JSON_EXTRACT_STRING", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote GET_JSON_STRING -> JSON_EXTRACT_STRING".to_string(),
                    });
                }
                "GET_JSON_INT" if args.len() == 2 => {
                    name.parts[0] = Ident::new("JSON_EXTRACT_INT", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote GET_JSON_INT -> JSON_EXTRACT_INT".to_string(),
                    });
                }
                "GET_JSON_DOUBLE" if args.len() == 2 => {
                    name.parts[0] = Ident::new("JSON_EXTRACT_DOUBLE", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote GET_JSON_DOUBLE -> JSON_EXTRACT_DOUBLE".to_string(),
                    });
                }
                "GET_JSON_BOOL" if args.len() == 2 => {
                    name.parts[0] = Ident::new("JSON_EXTRACT_BOOL", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote GET_JSON_BOOL -> JSON_EXTRACT_BOOL".to_string(),
                    });
                }
                "JSON_QUERY" if args.len() == 2 => {
                    name.parts[0] = Ident::new("JSON_EXTRACT", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote JSON_QUERY -> JSON_EXTRACT".to_string(),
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
                                "reordered StarRocks DATE_TRUNC('unit', ts) -> DATE_TRUNC(ts, 'unit')"
                                    .to_string(),
                        });
                    }
                }
                "DAYS_ADD" if args.len() == 2 => {
                    let ts = args[0].clone();
                    let interval = Expr::Interval {
                        value: Box::new(args[1].clone()),
                        unit: "DAY".to_string(),
                    };
                    name.parts[0] = Ident::new("DATE_ADD", false, Span::default());
                    *args = vec![ts, interval];
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote DAYS_ADD(ts, n) -> DATE_ADD(ts, INTERVAL n DAY)"
                            .to_string(),
                    });
                }
                "DAYS_SUB" if args.len() == 2 => {
                    let ts = args[0].clone();
                    let interval = Expr::Interval {
                        value: Box::new(args[1].clone()),
                        unit: "DAY".to_string(),
                    };
                    name.parts[0] = Ident::new("DATE_SUB", false, Span::default());
                    *args = vec![ts, interval];
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote DAYS_SUB(ts, n) -> DATE_SUB(ts, INTERVAL n DAY)"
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
                "TO_DATE" if args.len() == 1 => {
                    *expr = Expr::Cast {
                        expr: Box::new(args[0].clone()),
                        data_type: "DATE".to_string(),
                        try_cast: false,
                    };
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote TO_DATE(x) -> CAST(x AS DATE)".to_string(),
                    });
                }
                "TO_DATETIME" if args.len() == 1 => {
                    *expr = Expr::Cast {
                        expr: Box::new(args[0].clone()),
                        data_type: "DATETIME".to_string(),
                        try_cast: false,
                    };
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote TO_DATETIME(x) -> CAST(x AS DATETIME)".to_string(),
                    });
                }
                "CURRENT_TIMESTAMP" if args.is_empty() => {
                    name.parts[0] = Ident::new("NOW", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote CURRENT_TIMESTAMP() -> NOW()".to_string(),
                    });
                }
                _ => {}
            }
        });
    }
}
