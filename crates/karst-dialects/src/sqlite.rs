//! SQLite -> Apache Doris 4.x Nereids AST rewrite pass.

use karst_syntax::ast::{BinaryOperator, Expr, Ident, Query, TableRef};
use karst_syntax::Span;

use crate::dialect::{RewriteNote, RewritePass};
use crate::postgres::push_concat_arg;
use crate::walk::visit_query_exprs_mut;

#[derive(Debug, Clone, Copy, Default)]
pub struct SqlitePass;

impl RewritePass for SqlitePass {
    fn name(&self) -> &'static str {
        "sqlite_to_doris"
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
                "IFNULL" if args.len() == 2 => {
                    name.parts[0] = Ident::new("COALESCE", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote IFNULL -> COALESCE".to_string(),
                    });
                }
                "IIF" if args.len() == 3 => {
                    name.parts[0] = Ident::new("IF", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote IIF -> IF".to_string(),
                    });
                }
                "TOTAL" if args.len() == 1 => {
                    let inner = args[0].clone();
                    let sum_call = Expr::Function {
                        name: TableRef {
                            parts: vec![Ident::new("SUM", false, Span::default())],
                            span: Span::default(),
                        },
                        distinct: false,
                        args: vec![inner],
                        filter: None,
                        over: None,
                    };
                    name.parts[0] = Ident::new("COALESCE", false, Span::default());
                    *args = vec![sum_call, Expr::Number("0".to_string())];
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote TOTAL(x) -> COALESCE(SUM(x), 0)".to_string(),
                    });
                }
                "RANDOM" if args.is_empty() => {
                    name.parts[0] = Ident::new("RAND", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote RANDOM() -> RAND()".to_string(),
                    });
                }
                "STRFTIME" if args.len() == 2 => {
                    args.swap(0, 1);
                    name.parts[0] = Ident::new("DATE_FORMAT", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote STRFTIME(fmt, ts) -> DATE_FORMAT(ts, fmt)".to_string(),
                    });
                }
                "UNIXEPOCH" if args.len() == 1 => {
                    name.parts[0] = Ident::new("UNIX_TIMESTAMP", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote UNIXEPOCH -> UNIX_TIMESTAMP".to_string(),
                    });
                }
                "DATETIME"
                    if args.len() == 1
                        && matches!(&args[0], Expr::String(s) if s.trim().eq_ignore_ascii_case("now")) =>
                {
                    name.parts[0] = Ident::new("NOW", false, Span::default());
                    args.clear();
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote DATETIME('now') -> NOW()".to_string(),
                    });
                }
                "DATE"
                    if args.len() == 1
                        && matches!(&args[0], Expr::String(s) if s.trim().eq_ignore_ascii_case("now")) =>
                {
                    name.parts[0] = Ident::new("CURRENT_DATE", false, Span::default());
                    args.clear();
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote DATE('now') -> CURRENT_DATE()".to_string(),
                    });
                }
                "JSON_EXTRACT" if args.len() == 2 => {
                    name.parts[0] = Ident::new("JSON_EXTRACT_STRING", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote JSON_EXTRACT -> JSON_EXTRACT_STRING".to_string(),
                    });
                }
                "PRINTF" if !args.is_empty() => {
                    name.parts[0] = Ident::new("FORMAT", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote PRINTF -> FORMAT".to_string(),
                    });
                }
                _ => {}
            }
        });
    }
}
