//! ClickHouse -> Apache Doris 4.x Nereids AST rewrite pass.

use karst_syntax::ast::{BinaryOperator, Expr, Ident, Query, TableRef};
use karst_syntax::Span;

use crate::dialect::{RewriteNote, RewritePass};
use crate::postgres::push_concat_arg;
use crate::walk::visit_query_exprs_mut;

#[derive(Debug, Clone, Copy, Default)]
pub struct ClickHousePass;

fn cast_as(expr: &mut Expr, inner: Expr, data_type: &str, notes: &mut Vec<RewriteNote>, msg: &str) {
    *expr = Expr::Cast {
        expr: Box::new(inner),
        data_type: data_type.to_string(),
        try_cast: false,
    };
    notes.push(RewriteNote {
        rule: "clickhouse_to_doris".to_string(),
        message: msg.to_string(),
    });
}

impl RewritePass for ClickHousePass {
    fn name(&self) -> &'static str {
        "clickhouse_to_doris"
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
                "MATCH" if args.len() == 2 => {
                    let left = args[0].clone();
                    let right = args[1].clone();
                    *expr = Expr::BinaryOp {
                        left: Box::new(left),
                        op: BinaryOperator::Regexp,
                        right: Box::new(right),
                    };
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote match(s, pat) -> s REGEXP pat".to_string(),
                    });
                }
                "IFNULL" if args.len() == 2 => {
                    name.parts[0] = Ident::new("COALESCE", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote ifNull -> COALESCE".to_string(),
                    });
                }
                "UNIQEXACT" if args.len() == 1 => {
                    name.parts[0] = Ident::new("COUNT", false, Span::default());
                    *distinct = true;
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote uniqExact(x) -> COUNT(DISTINCT x)".to_string(),
                    });
                }
                "UNIQ" | "UNIQHLL12" | "UNIQCOMBINED" if args.len() == 1 => {
                    name.parts[0] = Ident::new("APPROX_COUNT_DISTINCT", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: format!("rewrote {fn_upper} -> APPROX_COUNT_DISTINCT"),
                    });
                }
                "GROUPARRAY" if args.len() == 1 => {
                    name.parts[0] = Ident::new("ARRAY_AGG", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote groupArray -> ARRAY_AGG".to_string(),
                    });
                }
                "GROUPUNIQARRAY" if args.len() == 1 => {
                    name.parts[0] = Ident::new("ARRAY_AGG", false, Span::default());
                    *distinct = true;
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote groupUniqArray(x) -> ARRAY_AGG(DISTINCT x)".to_string(),
                    });
                }
                "TOSTARTOFDAY" | "TOSTARTOFHOUR" | "TOSTARTOFMONTH" | "TOSTARTOFYEAR"
                    if args.len() == 1 =>
                {
                    let unit = match fn_upper.as_str() {
                        "TOSTARTOFDAY" => "day",
                        "TOSTARTOFHOUR" => "hour",
                        "TOSTARTOFMONTH" => "month",
                        _ => "year",
                    };
                    name.parts[0] = Ident::new("DATE_TRUNC", false, Span::default());
                    args.push(Expr::String(unit.to_string()));
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: format!("rewrote {fn_upper}(ts) -> DATE_TRUNC(ts, '{unit}')"),
                    });
                }
                "TOSTRING" if args.len() == 1 => {
                    let inner = args[0].clone();
                    cast_as(
                        expr,
                        inner,
                        "STRING",
                        notes,
                        "rewrote toString -> CAST AS STRING",
                    );
                }
                "TOINT64" if args.len() == 1 => {
                    let inner = args[0].clone();
                    cast_as(
                        expr,
                        inner,
                        "BIGINT",
                        notes,
                        "rewrote toInt64 -> CAST AS BIGINT",
                    );
                }
                "TOINT32" if args.len() == 1 => {
                    let inner = args[0].clone();
                    cast_as(expr, inner, "INT", notes, "rewrote toInt32 -> CAST AS INT");
                }
                "TOFLOAT64" if args.len() == 1 => {
                    let inner = args[0].clone();
                    cast_as(
                        expr,
                        inner,
                        "DOUBLE",
                        notes,
                        "rewrote toFloat64 -> CAST AS DOUBLE",
                    );
                }
                "TODATE" if args.len() == 1 => {
                    let inner = args[0].clone();
                    cast_as(expr, inner, "DATE", notes, "rewrote toDate -> CAST AS DATE");
                }
                "TODATETIME" if args.len() == 1 => {
                    let inner = args[0].clone();
                    cast_as(
                        expr,
                        inner,
                        "DATETIME(6)",
                        notes,
                        "rewrote toDateTime -> CAST AS DATETIME(6)",
                    );
                }
                "POSITION" if args.len() == 2 => {
                    name.parts[0] = Ident::new("INSTR", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote position -> INSTR".to_string(),
                    });
                }
                "JSONEXTRACTSTRING" if args.len() == 2 => {
                    name.parts[0] = Ident::new("JSON_EXTRACT_STRING", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote JSONExtractString -> JSON_EXTRACT_STRING".to_string(),
                    });
                }
                "ARRAYELEMENT" if args.len() == 2 => {
                    name.parts[0] = Ident::new("ELEMENT_AT", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote arrayElement -> ELEMENT_AT".to_string(),
                    });
                }
                _ => {}
            }
        });
    }
}
