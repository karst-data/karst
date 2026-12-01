//! SparkSQL / HiveQL -> Apache Doris 4.x Nereids AST rewrite pass.

use karst_syntax::ast::{Expr, Ident, Query};
use karst_syntax::Span;

use crate::dialect::{RewriteNote, RewritePass};
use crate::walk::visit_query_exprs_mut;

#[derive(Debug, Clone, Copy, Default)]
pub struct SparkHivePass;

impl RewritePass for SparkHivePass {
    fn name(&self) -> &'static str {
        "spark_hive_to_doris"
    }

    fn rewrite_query(
        &self,
        query: &mut Query,
        notes: &mut Vec<RewriteNote>,
        _warnings: &mut Vec<String>,
    ) {
        visit_query_exprs_mut(query, &mut |expr| {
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
                "DATE_TRUNC" if args.len() == 2 && matches!(args[0], Expr::String(_)) => {
                    if !matches!(args[1], Expr::String(_)) {
                        args.swap(0, 1);
                        notes.push(RewriteNote {
                            rule: self.name().to_string(),
                            message:
                                "reordered Spark DATE_TRUNC('unit', ts) -> DATE_TRUNC(ts, 'unit')"
                                    .to_string(),
                        });
                    }
                }
                "NVL" => rename_fn(
                    &mut name.parts[0],
                    "COALESCE",
                    self.name(),
                    &fn_upper,
                    notes,
                ),
                "COLLECT_LIST" => {
                    rename_fn(
                        &mut name.parts[0],
                        "ARRAY_AGG",
                        self.name(),
                        &fn_upper,
                        notes,
                    );
                }
                "COLLECT_SET" => {
                    *distinct = true;
                    rename_fn(
                        &mut name.parts[0],
                        "ARRAY_AGG",
                        self.name(),
                        "COLLECT_SET -> ARRAY_AGG(DISTINCT ...)",
                        notes,
                    );
                }
                "GET_JSON_OBJECT" => rename_fn(
                    &mut name.parts[0],
                    "JSON_EXTRACT_STRING",
                    self.name(),
                    &fn_upper,
                    notes,
                ),
                "SIZE" => {
                    rename_fn(
                        &mut name.parts[0],
                        "ARRAY_SIZE",
                        self.name(),
                        &fn_upper,
                        notes,
                    );
                }
                "SORT_ARRAY" => {
                    rename_fn(
                        &mut name.parts[0],
                        "ARRAY_SORT",
                        self.name(),
                        &fn_upper,
                        notes,
                    );
                }
                "SPLIT" if args.len() == 2 => {
                    rename_fn(
                        &mut name.parts[0],
                        "SPLIT_BY_REGEXP",
                        self.name(),
                        &fn_upper,
                        notes,
                    );
                }
                "TO_UNIX_TIMESTAMP" => rename_fn(
                    &mut name.parts[0],
                    "UNIX_TIMESTAMP",
                    self.name(),
                    &fn_upper,
                    notes,
                ),
                _ => {}
            }
        });
    }
}

fn rename_fn(
    ident: &mut Ident,
    new_name: &str,
    rule: &str,
    orig: &str,
    notes: &mut Vec<RewriteNote>,
) {
    *ident = Ident::new(new_name, false, Span::default());
    notes.push(RewriteNote {
        rule: rule.to_string(),
        message: format!("rewrote {orig} -> {new_name}"),
    });
}
