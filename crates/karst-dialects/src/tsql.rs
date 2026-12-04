//! T-SQL (SQL Server) -> Apache Doris 4.x Nereids AST rewrite pass.

use karst_syntax::ast::{Expr, Ident, Query};
use karst_syntax::Span;

use crate::dialect::{RewriteNote, RewritePass};
use crate::walk::visit_query_exprs_mut;

#[derive(Debug, Clone, Copy, Default)]
pub struct TSqlPass;

fn extract_unit_arg(expr: &Expr) -> Option<String> {
    match expr {
        Expr::String(s) => Some(s.trim().to_ascii_uppercase()),
        Expr::Ident(id) => Some(id.value.trim().to_ascii_uppercase()),
        _ => None,
    }
}

impl RewritePass for TSqlPass {
    fn name(&self) -> &'static str {
        "tsql_to_doris"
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
                "ISNULL" if args.len() == 2 => {
                    name.parts[0] = Ident::new("COALESCE", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote ISNULL -> COALESCE".to_string(),
                    });
                }
                "IIF" if args.len() == 3 => {
                    name.parts[0] = Ident::new("IF", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote IIF -> IF".to_string(),
                    });
                }
                "GETDATE" | "SYSDATETIME" if args.is_empty() => {
                    name.parts[0] = Ident::new("NOW", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: format!("rewrote {fn_upper}() -> NOW()"),
                    });
                }
                "GETUTCDATE" if args.is_empty() => {
                    name.parts[0] = Ident::new("UTC_TIMESTAMP", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote GETUTCDATE() -> UTC_TIMESTAMP()".to_string(),
                    });
                }
                "LEN" | "DATALENGTH" if args.len() == 1 => {
                    name.parts[0] = Ident::new("LENGTH", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: format!("rewrote {fn_upper} -> LENGTH"),
                    });
                }
                "CHARINDEX" if args.len() == 2 => {
                    name.parts[0] = Ident::new("LOCATE", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote CHARINDEX -> LOCATE".to_string(),
                    });
                }
                "STRING_AGG" if args.len() == 2 => {
                    name.parts[0] = Ident::new("GROUP_CONCAT", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote STRING_AGG -> GROUP_CONCAT".to_string(),
                    });
                }
                "SUBSTRING" if args.len() == 3 => {
                    name.parts[0] = Ident::new("SUBSTR", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote SUBSTRING -> SUBSTR".to_string(),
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
                                "rewrote T-SQL DATEADD({unit_upper}, n, ts) -> DATE_ADD(ts, INTERVAL n {unit_upper})"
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
                                    "rewrote T-SQL DATEDIFF(day, start, end) -> DATEDIFF(end, start)"
                                        .to_string(),
                            });
                        } else {
                            name.parts[0] = Ident::new("TIMESTAMPDIFF", false, Span::default());
                            args[0] = Expr::Ident(Ident::new(&unit_upper, false, Span::default()));
                            notes.push(RewriteNote {
                                rule: self.name().to_string(),
                                message: format!(
                                    "rewrote T-SQL DATEDIFF({unit_upper}, ...) -> TIMESTAMPDIFF({unit_upper}, ...)"
                                ),
                            });
                        }
                    }
                }
                "DATETRUNC" if args.len() == 2 => {
                    if let Some(unit_upper) = extract_unit_arg(&args[0]) {
                        let unit_lower = unit_upper.to_ascii_lowercase();
                        let ts = args[1].clone();
                        name.parts[0] = Ident::new("DATE_TRUNC", false, Span::default());
                        *args = vec![ts, Expr::String(unit_lower.clone())];
                        notes.push(RewriteNote {
                            rule: self.name().to_string(),
                            message: format!(
                                "rewrote DATETRUNC({unit_upper}, ts) -> DATE_TRUNC(ts, '{unit_lower}')"
                            ),
                        });
                    }
                }
                "JSON_VALUE" if args.len() == 2 => {
                    name.parts[0] = Ident::new("JSON_EXTRACT_STRING", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote JSON_VALUE -> JSON_EXTRACT_STRING".to_string(),
                    });
                }
                "NEWID" if args.is_empty() => {
                    name.parts[0] = Ident::new("UUID", false, Span::default());
                    notes.push(RewriteNote {
                        rule: self.name().to_string(),
                        message: "rewrote NEWID() -> UUID()".to_string(),
                    });
                }
                _ => {}
            }
        });
    }
}
