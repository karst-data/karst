//! SQLMesh-style CTE-injected model unit tests (`karst test`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use karst_adapter_doris::SqlExecutor;
use karst_core::{expand_query, LoadedProject, MacroContext};
use karst_semantics::CanonicalTableRef;
use karst_syntax::ast::{
    BinaryOperator, Cte, Expr, FileItem, Ident, JoinConstraint, Query, Select, SelectItem, SetExpr,
    SetOperator, Statement, TableFactor, TableRef,
};
use karst_syntax::token::TriviaStore;
use karst_syntax::{format_file, interpolate_template_vars, parse_query, Span};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MockInputColumn {
    pub name: String,
    pub data_type: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MockInputTable {
    pub columns: Vec<MockInputColumn>,
    pub rows: Vec<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ExpectedOutput {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
    pub ordered: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelTestSpec {
    pub name: String,
    pub model: String,
    pub env: String,
    pub start_ts: String,
    pub end_ts: String,
    pub inputs: BTreeMap<String, MockInputTable>,
    pub expected: ExpectedOutput,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TestOutcome {
    pub name: String,
    pub model: String,
    pub passed: bool,
    pub rendered_sql: String,
    pub actual_rows: Vec<Vec<Option<String>>>,
    pub expected_rows: Vec<Vec<Option<String>>>,
    pub diff_message: Option<String>,
}

/// Load all `.toml` test specs from `<root>/tests`, without template variable substitution.
pub fn load_project_tests(root: &Path) -> Result<Vec<ModelTestSpec>, Vec<String>> {
    load_project_tests_with_vars(root, &BTreeMap::new())
}

/// Load all `.toml` test specs from `<root>/tests`, interpolating `${VAR}` placeholders with `vars`.
pub fn load_project_tests_with_vars(
    root: &Path,
    vars: &BTreeMap<String, String>,
) -> Result<Vec<ModelTestSpec>, Vec<String>> {
    let tests_dir = root.join("tests");
    if !tests_dir.exists() {
        return Ok(Vec::new());
    }
    let mut files = Vec::new();
    let mut errors = Vec::new();
    collect_toml_files(&tests_dir, &mut files, &mut errors);
    files.sort();

    let mut specs = Vec::new();
    for path in files {
        let Ok(raw) = fs::read_to_string(&path) else {
            errors.push(format!("failed to read `{}`", path.display()));
            continue;
        };
        let rendered = interpolate_template_vars(&raw, vars);
        match parse_test_toml(&rendered) {
            Ok(mut parsed) => specs.append(&mut parsed),
            Err(e) => errors.push(format!("{}: {e}", path.display())),
        }
    }

    if errors.is_empty() {
        Ok(specs)
    } else {
        Err(errors)
    }
}

/// Parse one or more `[[test]]` blocks with `[test.inputs."tbl"]` and `[test.expected]` sections.
pub fn parse_test_toml(source: &str) -> Result<Vec<ModelTestSpec>, String> {
    let entries = collect_toml_entries(source)?;
    let mut specs = Vec::new();
    let mut current: Option<RawTestBuilder> = None;
    let mut section = Section::Root;

    for (line_num, key, val) in entries {
        if key == "__SECTION__" {
            if val == "[[test]]" {
                if let Some(b) = current.take() {
                    specs.push(b.finish()?);
                }
                current = Some(RawTestBuilder::default());
                section = Section::Test;
                continue;
            }
            if val == "[test.expected]" {
                section = Section::Expected;
                continue;
            }
            if let Some(rest) = val
                .strip_prefix("[test.inputs.")
                .and_then(|s| s.strip_suffix(']'))
            {
                let tbl = unquote_toml_str(rest.trim());
                if tbl.is_empty() {
                    return Err(format!("line {line_num}: empty input table name"));
                }
                if let Some(b) = current.as_mut() {
                    b.inputs.entry(tbl.clone()).or_insert_with(|| RawInput {
                        columns: Vec::new(),
                        rows: Vec::new(),
                    });
                }
                section = Section::Input(tbl);
                continue;
            }
            return Err(format!(
                "line {line_num}: unsupported test TOML section `{val}`"
            ));
        }

        let Some(b) = current.as_mut() else {
            return Err(format!("line {line_num}: key `{key}` before `[[test]]`"));
        };

        match &section {
            Section::Test => {
                let s = unquote_toml_str(val.trim());
                match key.as_str() {
                    "name" => b.name = Some(s),
                    "model" => b.model = Some(s),
                    "env" => b.env = Some(s),
                    "start_ts" => b.start_ts = Some(s),
                    "end_ts" => b.end_ts = Some(s),
                    _ => {}
                }
            }
            Section::Input(tbl) => {
                let inp = b
                    .inputs
                    .get_mut(tbl)
                    .ok_or_else(|| format!("missing input `{tbl}`"))?;
                match key.as_str() {
                    "columns" => {
                        let s = unquote_toml_str(val.trim());
                        for spec in split_outside(&s) {
                            if spec.is_empty() {
                                continue;
                            }
                            let (c_name, c_ty) = spec.split_once(':').ok_or_else(|| {
                                format!(
                                    "line {line_num}: input column `{spec}` must be `name:TYPE`"
                                )
                            })?;
                            inp.columns.push(MockInputColumn {
                                name: c_name.trim().to_string(),
                                data_type: c_ty.trim().to_string(),
                            });
                        }
                    }
                    "rows" => {
                        for row_str in parse_toml_string_array(&val)? {
                            let cells: Vec<String> = split_outside(&row_str)
                                .into_iter()
                                .map(|c| c.trim().to_string())
                                .collect();
                            inp.rows.push(cells);
                        }
                    }
                    _ => {}
                }
            }
            Section::Expected => match key.as_str() {
                "columns" => {
                    let s = unquote_toml_str(val.trim());
                    b.expected.columns = split_outside(&s)
                        .into_iter()
                        .filter(|c| !c.is_empty())
                        .collect();
                }
                "ordered" => {
                    let v = unquote_toml_str(val.trim());
                    b.expected.ordered = v.eq_ignore_ascii_case("true");
                }
                "rows" => {
                    for row_str in parse_toml_string_array(&val)? {
                        let cells = split_outside(&row_str)
                            .into_iter()
                            .map(|c| parse_expected_cell(&c))
                            .collect();
                        b.expected.rows.push(cells);
                    }
                }
                _ => {}
            },
            Section::Root => {}
        }
    }

    if let Some(b) = current.take() {
        specs.push(b.finish()?);
    }

    Ok(specs)
}

/// Inject mock input CTEs into `query` and rewrite all matching source table references.
pub fn rewrite_query_with_mock_ctes(
    query: &Query,
    inputs: &BTreeMap<String, MockInputTable>,
    default_metalake: Option<&str>,
    default_catalog: Option<&str>,
    default_schema: Option<&str>,
) -> Result<Query, String> {
    let mut mock_ctes = Vec::with_capacity(inputs.len());
    let mut replacements: BTreeMap<String, String> = BTreeMap::new();

    for (raw_name, mock) in inputs {
        let cte_name = sanitize_cte_name(raw_name);
        let cte_query = build_mock_cte_query(mock)?;
        mock_ctes.push(Cte {
            name: Ident::new(&cte_name, false, Span::default()),
            columns: Vec::new(),
            query: cte_query,
        });

        let raw_lower = raw_name.trim().to_ascii_lowercase();
        replacements.insert(raw_lower.clone(), cte_name.clone());

        let parts: Vec<Ident> = raw_name
            .split('.')
            .map(|p| Ident::new(p.trim(), false, Span::default()))
            .collect();
        let tref = TableRef {
            parts,
            span: Span::default(),
        };
        if let Some(canon) =
            CanonicalTableRef::resolve(&tref, default_metalake, default_catalog, default_schema)
        {
            replacements.insert(canon.display_fqn(), cte_name.clone());
        }
    }

    let user_cte_names: BTreeSet<String> = query
        .with
        .iter()
        .map(|c| c.name.value.to_ascii_lowercase())
        .collect();

    let mut rewritten = query.clone();
    rewrite_query_refs(
        &mut rewritten,
        &replacements,
        &user_cte_names,
        default_metalake,
        default_catalog,
        default_schema,
    );

    mock_ctes.extend(rewritten.with);
    rewritten.with = mock_ctes;

    Ok(rewritten)
}

/// Macro-expand a model's SQL and rewrite upstream tables into mock CTEs.
pub fn render_model_test_sql(
    project: &LoadedProject,
    spec: &ModelTestSpec,
) -> Result<String, String> {
    let q_lower = spec.model.trim().to_ascii_lowercase();
    let spec_ref = TableRef {
        parts: spec
            .model
            .split('.')
            .map(|p| Ident::new(p.trim(), false, Span::default()))
            .collect(),
        span: Span::default(),
    };
    let resolved_spec = CanonicalTableRef::resolve(
        &spec_ref,
        project.config.default_metalake.as_deref(),
        project.config.default_catalog.as_deref(),
        project.config.default_schema.as_deref(),
    );

    let model = project
        .models
        .iter()
        .find(|m| {
            m.canonical_name.display_fqn() == q_lower
                || resolved_spec
                    .as_ref()
                    .is_some_and(|r| r == &m.canonical_name)
                || m.canonical_name.table == q_lower
        })
        .ok_or_else(|| format!("test `{}`: model `{}` not found", spec.name, spec.model))?;

    let query = model
        .def
        .query
        .as_ref()
        .ok_or_else(|| format!("model `{}` has no query to test", spec.model))?;

    let mut ctx = MacroContext::default_for_env(&spec.env, &model.canonical_name.display_fqn());
    if !spec.start_ts.is_empty() {
        ctx.start_ts = spec.start_ts.clone();
        ctx.start_ds = spec.start_ts.chars().take(10).collect();
    }
    if !spec.end_ts.is_empty() {
        ctx.end_ts = spec.end_ts.clone();
        ctx.end_ds = spec.end_ts.chars().take(10).collect();
    }

    let (expanded, _) =
        expand_query(query, &project.macros, &ctx).map_err(|errs| errs.join("; "))?;

    let rewritten = rewrite_query_with_mock_ctes(
        &expanded,
        &spec.inputs,
        project.config.default_metalake.as_deref(),
        project.config.default_catalog.as_deref(),
        project.config.default_schema.as_deref(),
    )?;

    let sql = format_file(
        &[FileItem::Statement(Statement::Query(Box::new(rewritten)))],
        &TriviaStore::default(),
    );
    Ok(sql.trim().to_string())
}

/// Render and execute a CTE-injected model unit test via `exec`.
pub fn run_model_test(
    exec: &mut dyn SqlExecutor,
    project: &LoadedProject,
    spec: &ModelTestSpec,
) -> Result<TestOutcome, String> {
    let rendered_sql = render_model_test_sql(project, spec)?;
    let res = exec.execute(&rendered_sql)?;
    let actual_rows = res.rows;
    let expected_rows = spec.expected.rows.clone();

    let (passed, diff_message) = compare_rows(&actual_rows, &expected_rows, spec.expected.ordered);

    Ok(TestOutcome {
        name: spec.name.clone(),
        model: spec.model.clone(),
        passed,
        rendered_sql,
        actual_rows,
        expected_rows,
        diff_message,
    })
}

fn compare_rows(
    actual: &[Vec<Option<String>>],
    expected: &[Vec<Option<String>>],
    ordered: bool,
) -> (bool, Option<String>) {
    if ordered {
        if actual == expected {
            return (true, None);
        }
    } else {
        let mut a = actual.to_vec();
        let mut e = expected.to_vec();
        a.sort();
        e.sort();
        if a == e {
            return (true, None);
        }
    }
    (
        false,
        Some(format!(
            "row mismatch: expected {} row(s) {:?}, got {} row(s) {:?}",
            expected.len(),
            expected,
            actual.len(),
            actual
        )),
    )
}

fn build_mock_cte_query(mock: &MockInputTable) -> Result<Query, String> {
    if mock.columns.is_empty() {
        return Err("mock input table must declare at least 1 column".to_string());
    }

    if mock.rows.is_empty() {
        let mut projection = Vec::with_capacity(mock.columns.len());
        for col in &mock.columns {
            projection.push(SelectItem::Expr {
                expr: Expr::Cast {
                    expr: Box::new(Expr::Null),
                    data_type: col.data_type.clone(),
                    try_cast: false,
                },
                alias: Some(Ident::new(&col.name, false, Span::default())),
            });
        }
        let sel = Select {
            hints: Vec::new(),
            distinct: false,
            projection,
            from: Vec::new(),
            where_clause: Some(Expr::BinaryOp {
                left: Box::new(Expr::Number("1".to_string())),
                op: BinaryOperator::Eq,
                right: Box::new(Expr::Number("0".to_string())),
            }),
            group_by: Vec::new(),
            having: None,
            qualify: None,
        };
        return Ok(Query {
            with: Vec::new(),
            body: SetExpr::Select(Box::new(sel)),
            order_by: Vec::new(),
            limit: None,
            offset: None,
            span: Span::default(),
        });
    }

    let mut row_selects = Vec::with_capacity(mock.rows.len());
    for (row_idx, row) in mock.rows.iter().enumerate() {
        if row.len() != mock.columns.len() {
            return Err(format!(
                "mock input row {row_idx} has {} cell(s), expected {}",
                row.len(),
                mock.columns.len()
            ));
        }
        let mut projection = Vec::with_capacity(mock.columns.len());
        for (col, cell) in mock.columns.iter().zip(row.iter()) {
            let parsed = parse_query(&format!("SELECT {cell}"));
            if !parsed.diagnostics.is_empty() {
                return Err(format!(
                    "invalid mock cell expression `{cell}` for column `{}`",
                    col.name
                ));
            }
            let parsed_q = parsed
                .value
                .ok_or_else(|| format!("empty mock cell `{cell}`"))?;
            let cell_expr = match parsed_q.body {
                SetExpr::Select(sel) => match sel.projection.into_iter().next() {
                    Some(SelectItem::Expr { expr, .. }) => expr,
                    _ => return Err(format!("empty mock cell expression `{cell}`")),
                },
                _ => return Err(format!("invalid mock cell `{cell}`")),
            };
            projection.push(SelectItem::Expr {
                expr: Expr::Cast {
                    expr: Box::new(cell_expr),
                    data_type: col.data_type.clone(),
                    try_cast: false,
                },
                alias: Some(Ident::new(&col.name, false, Span::default())),
            });
        }
        row_selects.push(SetExpr::Select(Box::new(Select {
            hints: Vec::new(),
            distinct: false,
            projection,
            from: Vec::new(),
            where_clause: None,
            group_by: Vec::new(),
            having: None,
            qualify: None,
        })));
    }

    let mut iter = row_selects.into_iter();
    let mut body = iter.next().unwrap();
    for next_sel in iter {
        body = SetExpr::SetOp {
            op: SetOperator::Union,
            all: true,
            left: Box::new(body),
            right: Box::new(next_sel),
        };
    }

    Ok(Query {
        with: Vec::new(),
        body,
        order_by: Vec::new(),
        limit: None,
        offset: None,
        span: Span::default(),
    })
}

fn rewrite_query_refs(
    query: &mut Query,
    replacements: &BTreeMap<String, String>,
    user_ctes: &BTreeSet<String>,
    default_metalake: Option<&str>,
    default_catalog: Option<&str>,
    default_schema: Option<&str>,
) {
    for cte in &mut query.with {
        rewrite_query_refs(
            &mut cte.query,
            replacements,
            user_ctes,
            default_metalake,
            default_catalog,
            default_schema,
        );
    }
    rewrite_set_expr_refs(
        &mut query.body,
        replacements,
        user_ctes,
        default_metalake,
        default_catalog,
        default_schema,
    );
}

fn rewrite_set_expr_refs(
    set_expr: &mut SetExpr,
    replacements: &BTreeMap<String, String>,
    user_ctes: &BTreeSet<String>,
    default_metalake: Option<&str>,
    default_catalog: Option<&str>,
    default_schema: Option<&str>,
) {
    match set_expr {
        SetExpr::Select(sel) => rewrite_select_refs(
            sel,
            replacements,
            user_ctes,
            default_metalake,
            default_catalog,
            default_schema,
        ),
        SetExpr::SetOp { left, right, .. } => {
            rewrite_set_expr_refs(
                left,
                replacements,
                user_ctes,
                default_metalake,
                default_catalog,
                default_schema,
            );
            rewrite_set_expr_refs(
                right,
                replacements,
                user_ctes,
                default_metalake,
                default_catalog,
                default_schema,
            );
        }
        SetExpr::Values(rows) => {
            for row in rows {
                for e in row {
                    rewrite_expr_refs(
                        e,
                        replacements,
                        user_ctes,
                        default_metalake,
                        default_catalog,
                        default_schema,
                    );
                }
            }
        }
    }
}

fn rewrite_select_refs(
    sel: &mut Select,
    replacements: &BTreeMap<String, String>,
    user_ctes: &BTreeSet<String>,
    default_metalake: Option<&str>,
    default_catalog: Option<&str>,
    default_schema: Option<&str>,
) {
    for item in &mut sel.projection {
        if let SelectItem::Expr { expr, .. } = item {
            rewrite_expr_refs(
                expr,
                replacements,
                user_ctes,
                default_metalake,
                default_catalog,
                default_schema,
            );
        }
    }
    for twj in &mut sel.from {
        rewrite_factor_ref(
            &mut twj.relation,
            replacements,
            user_ctes,
            default_metalake,
            default_catalog,
            default_schema,
        );
        for j in &mut twj.joins {
            rewrite_factor_ref(
                &mut j.relation,
                replacements,
                user_ctes,
                default_metalake,
                default_catalog,
                default_schema,
            );
            if let Some(JoinConstraint::On(e)) = &mut j.constraint {
                rewrite_expr_refs(
                    e,
                    replacements,
                    user_ctes,
                    default_metalake,
                    default_catalog,
                    default_schema,
                );
            }
        }
    }
    if let Some(w) = &mut sel.where_clause {
        rewrite_expr_refs(
            w,
            replacements,
            user_ctes,
            default_metalake,
            default_catalog,
            default_schema,
        );
    }
    if let Some(h) = &mut sel.having {
        rewrite_expr_refs(
            h,
            replacements,
            user_ctes,
            default_metalake,
            default_catalog,
            default_schema,
        );
    }
    if let Some(q) = &mut sel.qualify {
        rewrite_expr_refs(
            q,
            replacements,
            user_ctes,
            default_metalake,
            default_catalog,
            default_schema,
        );
    }
}

fn rewrite_factor_ref(
    factor: &mut TableFactor,
    replacements: &BTreeMap<String, String>,
    user_ctes: &BTreeSet<String>,
    default_metalake: Option<&str>,
    default_catalog: Option<&str>,
    default_schema: Option<&str>,
) {
    match factor {
        TableFactor::Table {
            name,
            branch,
            time_travel,
            ..
        } => {
            let raw_lower = name.display_name().to_ascii_lowercase();
            if name.parts.len() == 1 && user_ctes.contains(&raw_lower) {
                return;
            }
            let target_cte = replacements.get(&raw_lower).or_else(|| {
                CanonicalTableRef::resolve(name, default_metalake, default_catalog, default_schema)
                    .and_then(|c| replacements.get(&c.display_fqn()))
            });
            if let Some(cte_name) = target_cte {
                name.parts = vec![Ident::new(cte_name, false, name.span)];
                *branch = None;
                *time_travel = None;
            }
        }
        TableFactor::Derived { subquery, .. } => {
            rewrite_query_refs(
                subquery,
                replacements,
                user_ctes,
                default_metalake,
                default_catalog,
                default_schema,
            );
        }
    }
}

fn rewrite_expr_refs(
    expr: &mut Expr,
    replacements: &BTreeMap<String, String>,
    user_ctes: &BTreeSet<String>,
    default_metalake: Option<&str>,
    default_catalog: Option<&str>,
    default_schema: Option<&str>,
) {
    match expr {
        Expr::Subquery(sub) | Expr::Exists { subquery: sub, .. } => {
            rewrite_query_refs(
                sub,
                replacements,
                user_ctes,
                default_metalake,
                default_catalog,
                default_schema,
            );
        }
        Expr::InSubquery {
            expr: inner,
            subquery,
            ..
        } => {
            rewrite_expr_refs(
                inner,
                replacements,
                user_ctes,
                default_metalake,
                default_catalog,
                default_schema,
            );
            rewrite_query_refs(
                subquery,
                replacements,
                user_ctes,
                default_metalake,
                default_catalog,
                default_schema,
            );
        }
        Expr::UnaryOp { expr: inner, .. }
        | Expr::IsNull { expr: inner, .. }
        | Expr::Cast { expr: inner, .. }
        | Expr::Extract { expr: inner, .. } => {
            rewrite_expr_refs(
                inner,
                replacements,
                user_ctes,
                default_metalake,
                default_catalog,
                default_schema,
            );
        }
        Expr::BinaryOp { left, right, .. } => {
            rewrite_expr_refs(
                left,
                replacements,
                user_ctes,
                default_metalake,
                default_catalog,
                default_schema,
            );
            rewrite_expr_refs(
                right,
                replacements,
                user_ctes,
                default_metalake,
                default_catalog,
                default_schema,
            );
        }
        Expr::InList {
            expr: inner, list, ..
        } => {
            rewrite_expr_refs(
                inner,
                replacements,
                user_ctes,
                default_metalake,
                default_catalog,
                default_schema,
            );
            for i in list {
                rewrite_expr_refs(
                    i,
                    replacements,
                    user_ctes,
                    default_metalake,
                    default_catalog,
                    default_schema,
                );
            }
        }
        Expr::Between {
            expr: inner,
            low,
            high,
            ..
        } => {
            rewrite_expr_refs(
                inner,
                replacements,
                user_ctes,
                default_metalake,
                default_catalog,
                default_schema,
            );
            rewrite_expr_refs(
                low,
                replacements,
                user_ctes,
                default_metalake,
                default_catalog,
                default_schema,
            );
            rewrite_expr_refs(
                high,
                replacements,
                user_ctes,
                default_metalake,
                default_catalog,
                default_schema,
            );
        }
        Expr::Case {
            operand,
            when_then,
            else_expr,
        } => {
            if let Some(op) = operand {
                rewrite_expr_refs(
                    op,
                    replacements,
                    user_ctes,
                    default_metalake,
                    default_catalog,
                    default_schema,
                );
            }
            for (w, t) in when_then {
                rewrite_expr_refs(
                    w,
                    replacements,
                    user_ctes,
                    default_metalake,
                    default_catalog,
                    default_schema,
                );
                rewrite_expr_refs(
                    t,
                    replacements,
                    user_ctes,
                    default_metalake,
                    default_catalog,
                    default_schema,
                );
            }
            if let Some(el) = else_expr {
                rewrite_expr_refs(
                    el,
                    replacements,
                    user_ctes,
                    default_metalake,
                    default_catalog,
                    default_schema,
                );
            }
        }
        Expr::Function { args, filter, .. } => {
            for a in args {
                rewrite_expr_refs(
                    a,
                    replacements,
                    user_ctes,
                    default_metalake,
                    default_catalog,
                    default_schema,
                );
            }
            if let Some(pred) = filter {
                rewrite_expr_refs(
                    pred,
                    replacements,
                    user_ctes,
                    default_metalake,
                    default_catalog,
                    default_schema,
                );
            }
        }
        Expr::MacroCall { args, .. } | Expr::ArrayLit(args) => {
            for a in args {
                rewrite_expr_refs(
                    a,
                    replacements,
                    user_ctes,
                    default_metalake,
                    default_catalog,
                    default_schema,
                );
            }
        }
        _ => {}
    }
}

fn sanitize_cte_name(raw: &str) -> String {
    let body: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    format!("__karst_mock_{body}")
}

enum Section {
    Root,
    Test,
    Input(String),
    Expected,
}

struct RawInput {
    columns: Vec<MockInputColumn>,
    rows: Vec<Vec<String>>,
}

#[derive(Default)]
struct RawTestBuilder {
    name: Option<String>,
    model: Option<String>,
    env: Option<String>,
    start_ts: Option<String>,
    end_ts: Option<String>,
    inputs: BTreeMap<String, RawInput>,
    expected: ExpectedOutput,
}

impl RawTestBuilder {
    fn finish(self) -> Result<ModelTestSpec, String> {
        let name = self
            .name
            .ok_or_else(|| "test TOML: `[[test]]` is missing `name`".to_string())?;
        let model = self
            .model
            .ok_or_else(|| format!("test TOML `{name}` is missing `model`"))?;
        let mut inputs = BTreeMap::new();
        for (k, raw) in self.inputs {
            inputs.insert(
                k,
                MockInputTable {
                    columns: raw.columns,
                    rows: raw.rows,
                },
            );
        }
        Ok(ModelTestSpec {
            name,
            model,
            env: self.env.unwrap_or_else(|| "dev".to_string()),
            start_ts: self
                .start_ts
                .unwrap_or_else(|| "2026-10-30 00:00:00".to_string()),
            end_ts: self
                .end_ts
                .unwrap_or_else(|| "2026-10-31 00:00:00".to_string()),
            inputs,
            expected: ExpectedOutput {
                columns: self.expected.columns,
                rows: self.expected.rows,
                ordered: self.expected.ordered,
            },
        })
    }
}

fn collect_toml_entries(source: &str) -> Result<Vec<(usize, String, String)>, String> {
    let mut out = Vec::new();
    let lines: Vec<&str> = source.lines().collect();
    let mut i = 0usize;

    while i < lines.len() {
        let line_num = i + 1;
        let line = strip_toml_comment(lines[i]).trim();
        i += 1;
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            out.push((line_num, "__SECTION__".to_string(), line.to_string()));
            continue;
        }
        let Some((k, raw_v)) = line.split_once('=') else {
            return Err(format!("line {line_num}: expected `key = value`"));
        };
        let key = k.trim().to_string();
        let mut val = raw_v.trim().to_string();

        if val.starts_with('[') && !brackets_balanced(&val) {
            while i < lines.len() && !brackets_balanced(&val) {
                let next_clean = strip_toml_comment(lines[i]).trim();
                i += 1;
                if !next_clean.is_empty() {
                    val.push(' ');
                    val.push_str(next_clean);
                }
            }
        }
        out.push((line_num, key, val));
    }

    Ok(out)
}

fn brackets_balanced(s: &str) -> bool {
    let mut in_single = false;
    let mut in_double = false;
    let mut depth = 0i32;
    let mut prev_bs = false;
    for ch in s.chars() {
        if prev_bs {
            prev_bs = false;
            continue;
        }
        match ch {
            '\\' if in_double => prev_bs = true,
            '"' if !in_single => in_double = !in_double,
            '\'' if !in_double => in_single = !in_single,
            '[' if !in_single && !in_double => depth += 1,
            ']' if !in_single && !in_double => depth -= 1,
            _ => {}
        }
    }
    depth <= 0
}

fn parse_toml_string_array(raw: &str) -> Result<Vec<String>, String> {
    let trimmed = raw.trim();
    let inner = trimmed
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
        .ok_or_else(|| format!("expected TOML array `[...]`, got `{raw}`"))?
        .trim();
    if inner.is_empty() {
        return Ok(Vec::new());
    }

    let mut out = Vec::new();
    let mut chars = inner.char_indices().peekable();
    while let Some((_, ch)) = chars.peek().copied() {
        if ch.is_ascii_whitespace() || ch == ',' {
            chars.next();
            continue;
        }
        if ch == '"' || ch == '\'' {
            let quote = ch;
            chars.next();
            let mut item = String::new();
            let mut closed = false;
            while let Some((_, c)) = chars.next() {
                if c == '\\' && quote == '"' {
                    if let Some((_, esc)) = chars.next() {
                        item.push(esc);
                    }
                } else if c == quote {
                    closed = true;
                    break;
                } else {
                    item.push(c);
                }
            }
            if !closed {
                return Err(format!("unterminated string in TOML array `{raw}`"));
            }
            out.push(item);
        } else {
            return Err(format!("expected quoted string in TOML array `{raw}`"));
        }
    }
    Ok(out)
}

fn parse_expected_cell(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.eq_ignore_ascii_case("null") {
        None
    } else if t.len() >= 2
        && ((t.starts_with('\'') && t.ends_with('\'')) || (t.starts_with('"') && t.ends_with('"')))
    {
        Some(t[1..t.len() - 1].to_string())
    } else {
        Some(t.to_string())
    }
}

fn split_outside(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut paren = 0usize;
    let mut start = 0usize;

    for (idx, ch) in s.char_indices() {
        match ch {
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            '(' if !in_single && !in_double => paren += 1,
            ')' if !in_single && !in_double => paren = paren.saturating_sub(1),
            ',' if !in_single && !in_double && paren == 0 => {
                out.push(s[start..idx].trim().to_string());
                start = idx + 1;
            }
            _ => {}
        }
    }
    let tail = s[start..].trim();
    if !tail.is_empty() {
        out.push(tail.to_string());
    }
    out
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'"' if !in_single => in_double = !in_double,
            b'\'' if !in_double => in_single = !in_single,
            b'#' if !in_single && !in_double => return &line[..i],
            _ => {}
        }
        i += 1;
    }
    line
}

fn unquote_toml_str(s: &str) -> String {
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        s[1..s.len() - 1].to_string()
    } else {
        s.to_string()
    }
}

fn collect_toml_files(dir: &Path, out: &mut Vec<PathBuf>, errors: &mut Vec<String>) {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(e) => {
            errors.push(format!("failed to read `{}`: {e}", dir.display()));
            return;
        }
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_toml_files(&path, out, errors);
        } else if path.extension().is_some_and(|e| e == "toml") {
            out.push(path);
        }
    }
}
