//! Amazon Redshift -> Apache Doris 4.x Nereids AST rewrite pass.

use karst_syntax::ast::{BinaryOperator, Expr, Ident, Query, TableRef};
use karst_syntax::Span;

use crate::dialect::{RewriteNote, RewritePass};
use crate::postgres::push_concat_arg;
use crate::walk::visit_query_exprs_mut;

#[derive(Debug, Clone, Copy, Default)]
pub struct RedshiftPass;

fn extract_unit_arg(expr: &Expr) -> Option<String> {
    match expr {
        Expr::String(s) => Some(s.trim().to_ascii_uppercase()),
        Expr::Ident(id) => Some(id.value.trim().to_ascii_uppercase()),
        _ => None,
    }
}

impl RewritePass for RedshiftPass {
    fn name(&self) -> &'static str {
        "redshift_to_doris"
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
                "GETDATE" if args.is_empty() => {
                    name.parts[0] = Ident::new("NOW", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote GETDATE() -> NOW()".to_string(),
                    });
                }
                "LEN" if args.len() == 1 => {
                    name.parts[0] = Ident::new("LENGTH", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote LEN -> LENGTH".to_string(),
                    });
                }
                "CHARINDEX" if args.len() == 2 => {
                    name.parts[0] = Ident::new("LOCATE", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote CHARINDEX -> LOCATE".to_string(),
                    });
                }
                "LISTAGG" if args.len() == 1 || args.len() == 2 => {
                    name.parts[0] = Ident::new("GROUP_CONCAT", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote LISTAGG -> GROUP_CONCAT".to_string(),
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
                            "reordered Redshift DATE_TRUNC('unit', ts) -> DATE_TRUNC(ts, 'unit')"
                                .to_string(),
                    });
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
                                "rewrote Redshift DATEADD({unit_upper}, n, ts) -> DATE_ADD(ts, INTERVAL n {unit_upper})"
                            ),
                        });
                    }
                }
                "DATEDIFF" if args.len() == 3 => {
                    if let Some(unit_upper) = extract_unit_arg(&args[0]) {
                        let start_dt = args[1].clone();
                        let end_dt = args[2].clone();
                        if unit_upper == "DAY" || unit_upper == "DAYS" {
                            *args = vec![end_dt, start_dt];
                            notes.push(RewriteNote {
                                rule: self.name().to_string(),
                                message:
                                    "rewrote Redshift DATEDIFF(day, start, end) -> DATEDIFF(end, start)"
                                        .to_string(),
                            });
                        } else {
                            name.parts[0] = Ident::new("TIMESTAMPDIFF", false, Span::default());
                            args[0] = Expr::Ident(Ident::new(&unit_upper, false, Span::default()));
                            notes.push(RewriteNote {
                                rule: self.name().to_string(),
                                message: format!(
                                    "rewrote Redshift DATEDIFF({unit_upper}, ...) -> TIMESTAMPDIFF({unit_upper}, ...)"
                                ),
                            });
                        }
                    }
                }
                "JSON_EXTRACT_PATH_TEXT"
                    if args.len() >= 2
                        && args[1..].iter().all(|a| matches!(a, Expr::String(_))) =>
                {
                    let keys: Vec<&str> = args[1..]
                        .iter()
                        .filter_map(|a| match a {
                            Expr::String(s) => Some(s.as_str()),
                            _ => None,
                        })
                        .collect();
                    let json_path = format!("$.{}", keys.join("."));
                    let doc = args[0].clone();
                    name.parts[0] = Ident::new("JSON_EXTRACT_STRING", false, Span::default());
                    *args = vec![doc, Expr::String(json_path.clone())];
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: format!(
                            "rewrote JSON_EXTRACT_PATH_TEXT -> JSON_EXTRACT_STRING(..., '{json_path}')"
                        ),
                    });
                }
                _ => {}
            }
        });
    }
}
