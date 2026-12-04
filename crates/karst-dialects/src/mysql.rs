//! MySQL -> Apache Doris 4.x Nereids AST rewrite pass.

use karst_syntax::ast::{BinaryOperator, Expr, Ident, Query};
use karst_syntax::Span;

use crate::dialect::{RewriteNote, RewritePass};
use crate::walk::visit_query_exprs_mut;

#[derive(Debug, Clone, Copy, Default)]
pub struct MySqlPass;

impl RewritePass for MySqlPass {
    fn name(&self) -> &'static str {
        "mysql_to_doris"
    }

    fn rewrite_query(
        &self,
        query: &mut Query,
        notes: &mut Vec<RewriteNote>,
        _warnings: &mut Vec<String>,
    ) {
        visit_query_exprs_mut(query, &mut |expr| {
            let Expr::Function { name, args, .. } = expr else {
                return;
            };
            if name.parts.len() != 1 {
                return;
            }
            let fn_upper = name.parts[0].value.to_ascii_uppercase();
            match fn_upper.as_str() {
                "JSON_UNQUOTE" if args.len() == 1 => {
                    if let Expr::Function {
                        name: inner_name,
                        args: inner_args,
                        ..
                    } = &args[0]
                    {
                        if inner_name.parts.len() == 1
                            && inner_name.parts[0]
                                .value
                                .eq_ignore_ascii_case("JSON_EXTRACT")
                            && inner_args.len() == 2
                        {
                            let doc = inner_args[0].clone();
                            let path = inner_args[1].clone();
                            name.parts[0] =
                                Ident::new("JSON_EXTRACT_STRING", false, Span::default());
                            *args = vec![doc, path];
                            notes.push(RewriteNote {
                                rule: self.name().to_string(),
                                message:
                                    "rewrote JSON_UNQUOTE(JSON_EXTRACT(...)) -> JSON_EXTRACT_STRING(...)"
                                        .to_string(),
                            });
                        }
                    }
                }
                "IFNULL" | "NVL" if args.len() == 2 => {
                    name.parts[0] = Ident::new("COALESCE", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: format!("rewrote {fn_upper} -> COALESCE"),
                    });
                }
                "ISNULL" if args.len() == 1 => {
                    let inner = args[0].clone();
                    *expr = Expr::IsNull {
                        expr: Box::new(inner),
                        negated: false,
                    };
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote ISNULL(x) -> x IS NULL".to_string(),
                    });
                }
                "REGEXP_LIKE" if args.len() == 2 => {
                    let left = args[0].clone();
                    let right = args[1].clone();
                    *expr = Expr::BinaryOp {
                        left: Box::new(left),
                        op: BinaryOperator::Regexp,
                        right: Box::new(right),
                    };
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote REGEXP_LIKE(s, pat) -> s REGEXP pat".to_string(),
                    });
                }
                "MID" if args.len() == 2 || args.len() == 3 => {
                    name.parts[0] = Ident::new("SUBSTR", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote MID -> SUBSTR".to_string(),
                    });
                }
                "LCASE" if args.len() == 1 => {
                    name.parts[0] = Ident::new("LOWER", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote LCASE -> LOWER".to_string(),
                    });
                }
                "UCASE" if args.len() == 1 => {
                    name.parts[0] = Ident::new("UPPER", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote UCASE -> UPPER".to_string(),
                    });
                }
                "CURDATE" if args.is_empty() => {
                    name.parts[0] = Ident::new("CURRENT_DATE", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote CURDATE() -> CURRENT_DATE()".to_string(),
                    });
                }
                "SYSDATE" if args.is_empty() => {
                    name.parts[0] = Ident::new("NOW", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote SYSDATE() -> NOW()".to_string(),
                    });
                }
                _ => {}
            }
        });
    }
}
