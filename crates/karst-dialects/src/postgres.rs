//! PostgreSQL -> Apache Doris 4.x Nereids AST rewrite pass.

use karst_syntax::ast::{BinaryOperator, Expr, Ident, Query, TableRef};
use karst_syntax::Span;

use crate::dialect::{RewriteNote, RewritePass};
use crate::walk::visit_query_exprs_mut;

#[derive(Debug, Clone, Copy, Default)]
pub struct PostgresPass;

impl RewritePass for PostgresPass {
    fn name(&self) -> &'static str {
        "postgres_to_doris"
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
                        message: "rewrote `||` string concatenation -> CONCAT(...)".to_string(),
                    });
                }
                return;
            }

            // Rewrite `DATE_PART('field', ts)` -> `EXTRACT(FIELD FROM ts)`
            if let Expr::Function { name, args, .. } = expr {
                if name.parts.len() == 1
                    && name.parts[0].value.eq_ignore_ascii_case("DATE_PART")
                    && args.len() == 2
                {
                    if let Expr::String(field) = &args[0] {
                        let field_raw = field.clone();
                        let field_upper = field_raw.trim().to_ascii_uppercase();
                        let ts_expr = args[1].clone();
                        *expr = Expr::Extract {
                            field: field_upper.clone(),
                            expr: Box::new(ts_expr),
                        };
                        notes.push(RewriteNote {
                            rule: self.name().to_string(),
                            message: format!(
                                "rewrote DATE_PART('{field_raw}', ...) -> EXTRACT({field_upper} FROM ...)"
                            ),
                        });
                        return;
                    }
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
                            message: "reordered Postgres DATE_TRUNC('unit', ts) -> DATE_TRUNC(ts, 'unit')".to_string(),
                        });
                    }
                }
                "STRING_AGG" => {
                    name.parts[0] = Ident::new("GROUP_CONCAT", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote STRING_AGG -> GROUP_CONCAT".to_string(),
                    });
                }
                "TO_CHAR" if args.len() == 2 => {
                    name.parts[0] = Ident::new("DATE_FORMAT", false, Span::default());
                    if let Expr::String(fmt) = &mut args[1] {
                        let doris_fmt = translate_pg_date_format(fmt);
                        notes.push(RewriteNote {
                            rule: self.name().to_string(),
                            message: format!(
                                "rewrote TO_CHAR format `{fmt}` -> DATE_FORMAT(..., `{doris_fmt}`)"
                            ),
                        });
                        *fmt = doris_fmt;
                    } else {
                        notes.push(RewriteNote {
                            rule: self.name().to_string(),
                            message: "rewrote TO_CHAR -> DATE_FORMAT".to_string(),
                        });
                    }
                }
                "STRPOS" => {
                    name.parts[0] = Ident::new("INSTR", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote STRPOS -> INSTR".to_string(),
                    });
                }
                "BTRIM" if args.len() == 1 => {
                    name.parts[0] = Ident::new("TRIM", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote BTRIM -> TRIM".to_string(),
                    });
                }
                _ => {}
            }
        });
    }
}

pub fn push_concat_arg(out: &mut Vec<Expr>, expr: Expr) {
    if let Expr::Function {
        name,
        distinct: false,
        args,
        filter: None,
        over: None,
    } = &expr
    {
        if name.parts.len() == 1 && name.parts[0].value.eq_ignore_ascii_case("CONCAT") {
            out.extend(args.iter().cloned());
            return;
        }
    }
    out.push(expr);
}

#[must_use]
pub fn translate_pg_date_format(pg: &str) -> String {
    let mut out = String::with_capacity(pg.len());
    let mut rest = pg;
    const TOKENS: &[(&str, &str)] = &[
        ("YYYY", "%Y"),
        ("YY", "%y"),
        ("MM", "%m"),
        ("DD", "%d"),
        ("HH24", "%H"),
        ("HH12", "%I"),
        ("HH", "%H"),
        ("MI", "%i"),
        ("SS", "%s"),
    ];
    while !rest.is_empty() {
        let matched = TOKENS.iter().find(|(pat, _)| rest.starts_with(pat));
        if let Some((pat, doris_tok)) = matched {
            out.push_str(doris_tok);
            rest = &rest[pat.len()..];
        } else if let Some(ch) = rest.chars().next() {
            out.push(ch);
            rest = &rest[ch.len_utf8()..];
        }
    }
    out
}
