//! Language analysis backing diagnostics, formatting, hover, go-to-definition, and completion.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use karst_catalog_gravitino::JsonValue;
use karst_core::{
    build_dag, build_project_lineage, expand_query, load_project, validate_project, LoadedModel,
    LoadedProject, MacroContext, ProjectLineage,
};
use karst_semantics::{extract_file_dependencies, CanonicalTableRef, StorageKind};
use karst_syntax::ast::{
    Expr, FileItem, MacroDef, ModelDef, ModelKind, Query, SelectItem, SetExpr, Statement,
    TableFactor,
};
use karst_syntax::lexer::tokenize;
use karst_syntax::token::{Keyword, TokenKind, TriviaKind, TriviaStore};
use karst_syntax::{
    format_file, format_sql, interpolate_template_vars, parse_file, Severity, Span,
};

use crate::protocol::{
    full_document_range, json_arr, json_bool, json_int, json_obj, json_str, lsp_pos_to_offset,
    offset_to_lsp_pos, path_to_uri, span_to_lsp_range, uri_to_path,
};

const BUILTIN_MACROS: &[(&str, &str, &str)] = &[
    (
        "@start_ts",
        "Interval start UTC timestamp",
        "Injected batch window inclusive lower bound (`YYYY-MM-DD HH:MM:SS`).",
    ),
    (
        "@end_ts",
        "Interval end UTC timestamp",
        "Injected batch window exclusive upper bound (`YYYY-MM-DD HH:MM:SS`).",
    ),
    (
        "@start_ds",
        "Interval start date string",
        "Date prefix (`YYYY-MM-DD`) derived from `@start_ts`.",
    ),
    (
        "@end_ds",
        "Interval end date string",
        "Date prefix (`YYYY-MM-DD`) derived from `@end_ts`.",
    ),
    (
        "@env",
        "Target virtual environment name",
        "Active deployment environment name (`dev`, `prod`, `pr_*`, etc.).",
    ),
    (
        "@this_model",
        "Current canonical model FQN",
        "Fully-qualified canonical name of the model currently being compiled.",
    ),
    (
        "@if",
        "@if(cond, then_expr, else_expr)",
        "Tier-1 compile-time AST conditional macro.",
    ),
    (
        "@each",
        "@each(items, var, expr)",
        "Tier-1 compile-time AST iteration macro.",
    ),
];

/// Walk parent directories of `path` looking for `karst.toml`.
#[must_use]
pub fn find_project_root(path: &Path) -> Option<PathBuf> {
    let mut cur = if path.is_file() || path.extension().is_some() {
        path.parent()
    } else {
        Some(path)
    };
    while let Some(dir) = cur {
        if dir.join("karst.toml").exists() {
            return Some(dir.to_path_buf());
        }
        cur = dir.parent();
    }
    None
}

fn resolve_project_root(uri: &str, workspace_root: Option<&Path>) -> Option<PathBuf> {
    uri_to_path(uri)
        .and_then(|p| find_project_root(&p))
        .or_else(|| workspace_root.and_then(find_project_root))
}

#[must_use]
pub fn load_project_with_overrides(
    root: &Path,
    open_docs: &BTreeMap<String, String>,
) -> Option<LoadedProject> {
    let mut project = load_project(root).ok()?;
    for (doc_uri, src) in open_docs {
        let Some(doc_path) = uri_to_path(doc_uri) else {
            continue;
        };
        let canon_doc = fs::canonicalize(&doc_path).unwrap_or_else(|_| doc_path.clone());
        let rendered = interpolate_template_vars(src, &project.effective_vars);
        let parsed = parse_file(&rendered);
        for item in parsed.value {
            if let FileItem::Model(m) = item {
                let Some(cn) = CanonicalTableRef::resolve(
                    &m.header.name,
                    project.config.default_metalake.as_deref(),
                    project.config.default_catalog.as_deref(),
                    project.config.default_schema.as_deref(),
                ) else {
                    continue;
                };
                if let Some(existing) = project.models.iter_mut().find(|lm| {
                    let lm_canon = fs::canonicalize(&lm.path).unwrap_or_else(|_| lm.path.clone());
                    lm_canon == canon_doc || lm.canonical_name == cn
                }) {
                    existing.def = *m;
                    existing.source = rendered.clone();
                } else {
                    project.models.push(LoadedModel {
                        path: doc_path.clone(),
                        canonical_name: cn,
                        def: *m,
                        source: rendered.clone(),
                    });
                }
            }
        }
    }
    Some(project)
}

fn compute_lineage_for_project(project: &LoadedProject, env: &str) -> Option<ProjectLineage> {
    let dag = build_dag(project).ok()?;
    let mut expanded = BTreeMap::new();
    for m in &project.models {
        if let Some(q) = &m.def.query {
            let ctx = MacroContext::default_for_env(env, &m.canonical_name.display_fqn());
            if let Ok((eq, _)) = expand_query(q, &project.macros, &ctx) {
                expanded.insert(m.canonical_name.clone(), eq);
            }
        }
    }
    Some(build_project_lineage(project, &dag, &expanded))
}

#[must_use]
pub fn compute_diagnostics(
    uri: &str,
    source: &str,
    workspace_root: Option<&Path>,
    open_docs: &BTreeMap<String, String>,
) -> Vec<JsonValue> {
    let parsed = parse_file(source);
    let mut out = Vec::new();
    for d in &parsed.diagnostics {
        let severity = match d.severity {
            Severity::Error => 1,
            Severity::Warning => 2,
        };
        let msg = match &d.help {
            Some(help) => format!("{} (help: {help})", d.message),
            None => d.message.clone(),
        };
        out.push(json_obj(vec![
            ("range", span_to_lsp_range(source, d.span)),
            ("severity", json_int(severity)),
            ("source", json_str("karst")),
            ("message", json_str(msg)),
        ]));
    }

    if let Some(root) = resolve_project_root(uri, workspace_root) {
        if let Some(project) = load_project_with_overrides(&root, open_docs) {
            let mut local_models: Vec<(String, karst_syntax::Span)> = Vec::new();
            for item in &parsed.value {
                if let FileItem::Model(m) = item {
                    if let Some(cn) = CanonicalTableRef::resolve(
                        &m.header.name,
                        project.config.default_metalake.as_deref(),
                        project.config.default_catalog.as_deref(),
                        project.config.default_schema.as_deref(),
                    ) {
                        local_models.push((cn.display_fqn(), m.header.name.span));
                    }
                }
            }
            if !local_models.is_empty() {
                for err in validate_project(&project) {
                    if let Some((_, span)) = local_models
                        .iter()
                        .find(|(fqn, _)| err.contains(fqn.as_str()))
                    {
                        out.push(json_obj(vec![
                            ("range", span_to_lsp_range(source, *span)),
                            ("severity", json_int(1)),
                            ("source", json_str("karst")),
                            ("message", json_str(err)),
                        ]));
                    }
                }
            }
        }
    }

    out
}

#[must_use]
pub fn format_document(source: &str) -> Option<Vec<JsonValue>> {
    let res = format_sql(source);
    if res
        .diagnostics
        .iter()
        .any(|d| d.severity == Severity::Error)
    {
        return None;
    }
    if res.value == source {
        return Some(Vec::new());
    }
    Some(vec![json_obj(vec![
        ("range", full_document_range(source)),
        ("newText", json_str(res.value)),
    ])])
}

#[must_use]
pub fn hover_at(
    uri: &str,
    source: &str,
    line: u32,
    character: u32,
    workspace_root: Option<&Path>,
    open_docs: &BTreeMap<String, String>,
) -> Option<JsonValue> {
    if let Some(var_name) = extract_template_var_at(source, line, character) {
        if let Some(root) = resolve_project_root(uri, workspace_root) {
            if let Some(project) = load_project_with_overrides(&root, open_docs) {
                let default_env = &project.config.default_env;
                let cur_val = project.effective_vars.get(&var_name);
                let env_overrides: Vec<(&String, &String)> = project
                    .config
                    .environments
                    .iter()
                    .filter_map(|(env, cfg)| cfg.vars.get(&var_name).map(|v| (env, v)))
                    .collect();
                if cur_val.is_some() || !env_overrides.is_empty() {
                    let mut md = if let Some(val) = cur_val {
                        format!(
                            "**Template Variable** `\x24{{{var_name}}}` = `{val}` (env=`{default_env}`)"
                        )
                    } else {
                        format!("**Template Variable** `\x24{{{var_name}}}`")
                    };
                    if !env_overrides.is_empty() {
                        md.push_str("\n\nEnvironment overrides:");
                        for (env, val) in env_overrides {
                            md.push_str(&format!("\n- `{env}`: `{val}`"));
                        }
                    }
                    return Some(hover_markdown(&md));
                }
            }
        }
    }

    let word = extract_word_at(source, line, character);
    if word.is_empty() {
        return None;
    }

    if let Some(macro_name) = word.strip_prefix('@') {
        let lower = word.to_ascii_lowercase();
        for (name, sig, desc) in BUILTIN_MACROS {
            if *name == lower {
                return Some(hover_markdown(&format!("`{sig}`\n\n{desc}")));
            }
        }

        if let Some(def) = find_local_macro(source, macro_name) {
            return Some(hover_markdown(&format_macro_signature(&def)));
        }
        if let Some(root) = resolve_project_root(uri, workspace_root) {
            if let Some(project) = load_project_with_overrides(&root, open_docs) {
                if let Some(def) = project.macros.get(macro_name) {
                    return Some(hover_markdown(&format_macro_signature(def)));
                }
            }
        }
        return None;
    }

    let root = resolve_project_root(uri, workspace_root)?;
    let project = load_project_with_overrides(&root, open_docs)?;
    let lineage = compute_lineage_for_project(&project, &project.config.default_env)?;

    if let Some(matched_model) = match_project_model(&project, &word) {
        let fqn = matched_model.canonical_name.display_fqn();
        let mut md = format!("**Model** `{fqn}`");
        if let Some(mod_lin) = lineage.models.get(&matched_model.canonical_name) {
            if !mod_lin.columns.is_empty() {
                md.push_str("\n\nColumns:");
                for col in &mod_lin.columns {
                    let ty = col
                        .data_type
                        .as_ref()
                        .map_or_else(|| "UNKNOWN".to_string(), |d| d.display_sql());
                    md.push_str(&format!("\n- `{}`: `{ty}`", col.name));
                }
            }
        }
        return Some(hover_markdown(&md));
    }

    if let Some(meta) = match_catalog_table(&project, &word) {
        let storage_label = match meta.storage {
            StorageKind::DorisInternal => "doris_internal",
            StorageKind::Iceberg => "iceberg",
            StorageKind::Hive => "hive",
            StorageKind::Paimon => "paimon",
            StorageKind::Jdbc => "jdbc",
        };
        let mut md = format!(
            "**Catalog Table** `{}` (`{storage_label}`)",
            meta.table.display_fqn()
        );
        if !meta.columns.is_empty() {
            md.push_str("\n\nColumns:");
            for col in &meta.columns {
                let null_str = if col.nullable { "NULL" } else { "NOT NULL" };
                md.push_str(&format!(
                    "\n- `{}`: `{} {null_str}`",
                    col.name,
                    col.data_type.display_sql()
                ));
            }
        }
        return Some(hover_markdown(&md));
    }

    let doc_path = uri_to_path(uri);
    let canon_doc = doc_path
        .as_ref()
        .map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.clone()));
    let col_needle = word.rsplit('.').next().unwrap_or(&word);

    for m in &project.models {
        let m_canon = fs::canonicalize(&m.path).unwrap_or_else(|_| m.path.clone());
        let in_current = canon_doc.as_ref().is_some_and(|d| *d == m_canon);
        if !in_current {
            continue;
        }
        if let Some(mod_lin) = lineage.models.get(&m.canonical_name) {
            if let Some(col) = mod_lin
                .columns
                .iter()
                .find(|c| c.name.eq_ignore_ascii_case(col_needle))
            {
                let ty = col
                    .data_type
                    .as_ref()
                    .map_or_else(|| "UNKNOWN".to_string(), |d| d.display_sql());
                let null_str = if col.nullable { "NULL" } else { "NOT NULL" };
                let mut md = format!(
                    "**Column** `{}.{}`: `{ty} {null_str}`",
                    m.canonical_name.display_fqn(),
                    col.name
                );
                let hops = karst_core::trace_column_lineage(&lineage, &m.canonical_name, &col.name);
                if !hops.is_empty() {
                    md.push_str("\n\nUpstream lineage:");
                    for hop in &hops {
                        let kind = hop.transform.as_str();
                        md.push_str(&format!(
                            "\n- `{}.{}` -> `{}.{}` ({kind})",
                            hop.from_table.display_fqn(),
                            hop.from_column,
                            hop.to_table.display_fqn(),
                            hop.to_column
                        ));
                    }
                }
                return Some(hover_markdown(&md));
            }
        }
    }

    None
}

#[must_use]
pub fn goto_definition(
    uri: &str,
    source: &str,
    line: u32,
    character: u32,
    workspace_root: Option<&Path>,
    open_docs: &BTreeMap<String, String>,
) -> Option<JsonValue> {
    let word = extract_word_at(source, line, character);
    if word.is_empty() {
        return None;
    }

    if let Some(macro_name) = word.strip_prefix('@') {
        if let Some(def) = find_local_macro(source, macro_name) {
            return Some(location_json(uri, source, def.name.span));
        }
        for (doc_uri, doc_src) in open_docs {
            if let Some(def) = find_local_macro(doc_src, macro_name) {
                return Some(location_json(doc_uri, doc_src, def.name.span));
            }
        }
        if let Some(root) = resolve_project_root(uri, workspace_root) {
            if let Ok(project) = load_project(&root) {
                let macro_dir = root.join(&project.config.macros_dir);
                if let Some(loc) = search_macro_in_dir(&macro_dir, macro_name) {
                    return Some(loc);
                }
            }
        }
        return None;
    }

    let root = resolve_project_root(uri, workspace_root)?;
    let project = load_project_with_overrides(&root, open_docs)?;
    let matched = match_project_model(&project, &word)?;
    let target_uri = path_to_uri(&matched.path);
    Some(location_json(
        &target_uri,
        &matched.source,
        matched.def.header.name.span,
    ))
}

fn canonical_uri_key(uri: &str) -> String {
    uri_to_path(uri).map_or_else(|| uri.to_string(), |p| path_to_uri(&p))
}

fn collect_dir_sql_files(dir: &Path, out: &mut BTreeMap<String, String>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            collect_dir_sql_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "sql") {
            if let Ok(src) = fs::read_to_string(&path) {
                out.insert(path_to_uri(&path), src);
            }
        }
    }
}

fn collect_workspace_sql_files(
    uri: &str,
    source: &str,
    workspace_root: Option<&Path>,
    open_docs: &BTreeMap<String, String>,
) -> BTreeMap<String, String> {
    let mut files = BTreeMap::new();
    if let Some(root) = resolve_project_root(uri, workspace_root) {
        if let Ok(project) = load_project(&root) {
            for rel in [
                &project.config.models_dir,
                &project.config.macros_dir,
                &project.config.audits_dir,
            ] {
                collect_dir_sql_files(&root.join(rel), &mut files);
            }
        }
    }
    for (open_uri, open_src) in open_docs {
        files.insert(canonical_uri_key(open_uri), open_src.clone());
    }
    files.insert(canonical_uri_key(uri), source.to_string());
    files
}

/// Find workspace-wide references to a macro (`@name` or `MACRO name`) or a model (`TableRef`).
#[must_use]
pub fn find_references(
    uri: &str,
    source: &str,
    line: u32,
    character: u32,
    include_declaration: bool,
    workspace_root: Option<&Path>,
    open_docs: &BTreeMap<String, String>,
) -> Vec<JsonValue> {
    let word = extract_word_at(source, line, character);
    if word.is_empty() {
        return Vec::new();
    }

    let mut macro_target: Option<String> = word.strip_prefix('@').map(str::to_string);
    if macro_target.is_none() {
        let offset = lsp_pos_to_offset(source, line, character);
        for item in parse_file(source).value {
            if let FileItem::Macro(def) = item {
                let start = def.name.span.start as usize;
                let end = def.name.span.end as usize;
                if (offset >= start && offset <= end) || def.name.value.eq_ignore_ascii_case(&word)
                {
                    macro_target = Some(def.name.value);
                    break;
                }
            }
        }
    }

    let files = collect_workspace_sql_files(uri, source, workspace_root, open_docs);
    let mut seen: BTreeSet<(String, u32, u32)> = BTreeSet::new();
    let mut out = Vec::new();

    if let Some(macro_name) = macro_target {
        for (file_uri, file_src) in &files {
            if include_declaration {
                for item in parse_file(file_src).value {
                    if let FileItem::Macro(def) = item {
                        if def.name.value.eq_ignore_ascii_case(&macro_name)
                            && seen.insert((
                                file_uri.clone(),
                                def.name.span.start,
                                def.name.span.end,
                            ))
                        {
                            out.push(location_json(file_uri, file_src, def.name.span));
                        }
                    }
                }
            }
            for tok in tokenize(file_src).tokens {
                if let TokenKind::MacroIdent(name) = tok.kind {
                    if name.eq_ignore_ascii_case(&macro_name)
                        && seen.insert((file_uri.clone(), tok.span.start, tok.span.end))
                    {
                        out.push(location_json(file_uri, file_src, tok.span));
                    }
                }
            }
        }
        return out;
    }

    let Some(root) = resolve_project_root(uri, workspace_root) else {
        return out;
    };
    let Some(project) = load_project_with_overrides(&root, open_docs) else {
        return out;
    };
    let Some(target) = match_project_model(&project, &word) else {
        return out;
    };

    let def_ml = project.config.default_metalake.as_deref();
    let def_cat = project.config.default_catalog.as_deref();
    let def_sch = project.config.default_schema.as_deref();

    for (file_uri, file_src) in &files {
        let parsed = parse_file(file_src);
        if include_declaration {
            for item in &parsed.value {
                if let FileItem::Model(m) = item {
                    if CanonicalTableRef::resolve(&m.header.name, def_ml, def_cat, def_sch).as_ref()
                        == Some(&target.canonical_name)
                        && seen.insert((
                            file_uri.clone(),
                            m.header.name.span.start,
                            m.header.name.span.end,
                        ))
                    {
                        out.push(location_json(file_uri, file_src, m.header.name.span));
                    }
                }
            }
        }
        for tref in extract_file_dependencies(&parsed.value) {
            if CanonicalTableRef::resolve(&tref, def_ml, def_cat, def_sch).as_ref()
                == Some(&target.canonical_name)
                && seen.insert((file_uri.clone(), tref.span.start, tref.span.end))
            {
                out.push(location_json(file_uri, file_src, tref.span));
            }
        }
    }

    out
}

fn is_builtin_macro_name(name: &str) -> bool {
    let with_at = if name.starts_with('@') {
        name.to_ascii_lowercase()
    } else {
        format!("@{}", name.to_ascii_lowercase())
    };
    BUILTIN_MACROS.iter().any(|(b, _, _)| *b == with_at)
}

fn find_model_span_at_offset(
    source: &str,
    offset: usize,
    target: &CanonicalTableRef,
    def_ml: Option<&str>,
    def_cat: Option<&str>,
    def_sch: Option<&str>,
) -> Option<Span> {
    let parsed = parse_file(source);
    for item in &parsed.value {
        if let FileItem::Model(m) = item {
            let s = m.header.name.span;
            if offset >= s.start as usize
                && offset <= s.end as usize
                && CanonicalTableRef::resolve(&m.header.name, def_ml, def_cat, def_sch).as_ref()
                    == Some(target)
            {
                return Some(s);
            }
        }
    }
    for tref in extract_file_dependencies(&parsed.value) {
        let s = tref.span;
        if offset >= s.start as usize
            && offset <= s.end as usize
            && CanonicalTableRef::resolve(&tref, def_ml, def_cat, def_sch).as_ref() == Some(target)
        {
            return Some(s);
        }
    }
    None
}

/// Validate rename eligibility at `(line, character)` and return `{ range, placeholder }`.
#[must_use]
pub fn prepare_rename(
    uri: &str,
    source: &str,
    line: u32,
    character: u32,
    workspace_root: Option<&Path>,
    open_docs: &BTreeMap<String, String>,
) -> Option<JsonValue> {
    let word = extract_word_at(source, line, character);
    if word.is_empty() {
        return None;
    }
    let offset = lsp_pos_to_offset(source, line, character);

    if word.starts_with('@') {
        if is_builtin_macro_name(&word) {
            return None;
        }
        for tok in tokenize(source).tokens {
            if let TokenKind::MacroIdent(name) = tok.kind {
                if offset >= tok.span.start as usize && offset <= tok.span.end as usize {
                    let ident_span = Span::new(tok.span.start + 1, tok.span.end);
                    return Some(json_obj(vec![
                        ("range", span_to_lsp_range(source, ident_span)),
                        ("placeholder", json_str(name)),
                    ]));
                }
            }
        }
        return None;
    }

    for item in parse_file(source).value {
        if let FileItem::Macro(def) = item {
            let s = def.name.span;
            if offset >= s.start as usize && offset <= s.end as usize {
                return Some(json_obj(vec![
                    ("range", span_to_lsp_range(source, s)),
                    ("placeholder", json_str(def.name.value)),
                ]));
            }
        }
    }

    let root = resolve_project_root(uri, workspace_root)?;
    let project = load_project_with_overrides(&root, open_docs)?;
    let target = match_project_model(&project, &word)?;
    let span = find_model_span_at_offset(
        source,
        offset,
        &target.canonical_name,
        project.config.default_metalake.as_deref(),
        project.config.default_catalog.as_deref(),
        project.config.default_schema.as_deref(),
    )?;
    let placeholder = source
        .get(span.start as usize..span.end as usize)
        .unwrap_or(&word)
        .to_string();
    Some(json_obj(vec![
        ("range", span_to_lsp_range(source, span)),
        ("placeholder", json_str(placeholder)),
    ]))
}

/// Rename a workspace-scoped user macro (`@name` / `MACRO name`) or model (`TableRef`).
#[must_use]
pub fn rename_symbol(
    uri: &str,
    source: &str,
    line: u32,
    character: u32,
    new_name: &str,
    workspace_root: Option<&Path>,
    open_docs: &BTreeMap<String, String>,
) -> Option<JsonValue> {
    let new_trimmed = new_name.trim();
    if new_trimmed.is_empty() {
        return None;
    }
    let word = extract_word_at(source, line, character);
    if word.is_empty() {
        return None;
    }
    let offset = lsp_pos_to_offset(source, line, character);

    let mut macro_target: Option<String> = word.strip_prefix('@').map(str::to_string);
    if macro_target.is_none() {
        for item in parse_file(source).value {
            if let FileItem::Macro(def) = item {
                let s = def.name.span;
                if (offset >= s.start as usize && offset <= s.end as usize)
                    || def.name.value.eq_ignore_ascii_case(&word)
                {
                    macro_target = Some(def.name.value);
                    break;
                }
            }
        }
    }

    let files = collect_workspace_sql_files(uri, source, workspace_root, open_docs);
    let mut seen: BTreeSet<(String, u32, u32)> = BTreeSet::new();
    let mut edits_by_uri: BTreeMap<String, Vec<JsonValue>> = BTreeMap::new();

    if let Some(macro_name) = macro_target {
        if is_builtin_macro_name(&macro_name) {
            return None;
        }
        let clean_new = new_trimmed.strip_prefix('@').unwrap_or(new_trimmed);
        if clean_new.is_empty() {
            return None;
        }
        for (file_uri, file_src) in &files {
            for item in parse_file(file_src).value {
                if let FileItem::Macro(def) = item {
                    let s = def.name.span;
                    if def.name.value.eq_ignore_ascii_case(&macro_name)
                        && seen.insert((file_uri.clone(), s.start, s.end))
                    {
                        edits_by_uri
                            .entry(file_uri.clone())
                            .or_default()
                            .push(json_obj(vec![
                                ("range", span_to_lsp_range(file_src, s)),
                                ("newText", json_str(clean_new)),
                            ]));
                    }
                }
            }
            for tok in tokenize(file_src).tokens {
                if let TokenKind::MacroIdent(name) = tok.kind {
                    let s = tok.span;
                    if name.eq_ignore_ascii_case(&macro_name)
                        && seen.insert((file_uri.clone(), s.start, s.end))
                    {
                        edits_by_uri
                            .entry(file_uri.clone())
                            .or_default()
                            .push(json_obj(vec![
                                ("range", span_to_lsp_range(file_src, s)),
                                ("newText", json_str(format!("@{clean_new}"))),
                            ]));
                    }
                }
            }
        }
    } else {
        let root = resolve_project_root(uri, workspace_root)?;
        let project = load_project_with_overrides(&root, open_docs)?;
        let target = match_project_model(&project, &word)?;
        let def_ml = project.config.default_metalake.as_deref();
        let def_cat = project.config.default_catalog.as_deref();
        let def_sch = project.config.default_schema.as_deref();

        for (file_uri, file_src) in &files {
            let parsed = parse_file(file_src);
            for item in &parsed.value {
                if let FileItem::Model(m) = item {
                    let s = m.header.name.span;
                    if CanonicalTableRef::resolve(&m.header.name, def_ml, def_cat, def_sch).as_ref()
                        == Some(&target.canonical_name)
                        && seen.insert((file_uri.clone(), s.start, s.end))
                    {
                        edits_by_uri
                            .entry(file_uri.clone())
                            .or_default()
                            .push(json_obj(vec![
                                ("range", span_to_lsp_range(file_src, s)),
                                ("newText", json_str(new_trimmed)),
                            ]));
                    }
                }
            }
            for tref in extract_file_dependencies(&parsed.value) {
                let s = tref.span;
                if CanonicalTableRef::resolve(&tref, def_ml, def_cat, def_sch).as_ref()
                    == Some(&target.canonical_name)
                    && seen.insert((file_uri.clone(), s.start, s.end))
                {
                    edits_by_uri
                        .entry(file_uri.clone())
                        .or_default()
                        .push(json_obj(vec![
                            ("range", span_to_lsp_range(file_src, s)),
                            ("newText", json_str(new_trimmed)),
                        ]));
                }
            }
        }
    }

    if edits_by_uri.is_empty() {
        return None;
    }

    let changes_map: BTreeMap<String, JsonValue> = edits_by_uri
        .into_iter()
        .map(|(u, edits)| (u, json_arr(edits)))
        .collect();
    Some(json_obj(vec![("changes", JsonValue::Object(changes_map))]))
}

#[must_use]
pub fn complete_at(
    uri: &str,
    source: &str,
    line: u32,
    character: u32,
    workspace_root: Option<&Path>,
    open_docs: &BTreeMap<String, String>,
) -> Vec<JsonValue> {
    let prefix = token_prefix_before_cursor(source, line, character);
    let prefix_lc = prefix.to_ascii_lowercase();
    let mut items = Vec::new();
    let mut seen = BTreeSet::new();

    let project = resolve_project_root(uri, workspace_root)
        .and_then(|root| load_project_with_overrides(&root, open_docs));

    if let Some(dollar_idx) = prefix.rfind("${") {
        let typed_after = &prefix[dollar_idx + 2..];
        if !typed_after.contains('}') {
            let var_prefix = typed_after.to_ascii_lowercase();
            if let Some(ref proj) = project {
                for (k, v) in &proj.effective_vars {
                    if k.to_ascii_lowercase().starts_with(&var_prefix) {
                        let label = format!("${{{k}}}");
                        if seen.insert(label.clone()) {
                            let detail = format!("karst.toml var = {v}");
                            items.push(completion_item(&label, 6, Some(&detail), None));
                        }
                    }
                }
            }
            return items;
        }
    } else if prefix == "$" {
        if let Some(ref proj) = project {
            for (k, v) in &proj.effective_vars {
                let label = format!("${{{k}}}");
                if seen.insert(label.clone()) {
                    let detail = format!("karst.toml var = {v}");
                    items.push(completion_item(&label, 6, Some(&detail), None));
                }
            }
        }
        return items;
    }

    if prefix.starts_with('@') {
        for (name, sig, desc) in BUILTIN_MACROS {
            if name.starts_with(&prefix_lc) && seen.insert((*name).to_string()) {
                items.push(completion_item(name, 14, Some(sig), Some(desc)));
            }
        }
        if let Some(ref proj) = project {
            for (_, def) in proj.macros.iter() {
                let label = format!("@{}", def.name.value);
                if label.to_ascii_lowercase().starts_with(&prefix_lc) && seen.insert(label.clone())
                {
                    let params: Vec<&str> = def.params.iter().map(|p| p.value.as_str()).collect();
                    let detail = format!("MACRO {}({})", def.name.value, params.join(", "));
                    items.push(completion_item(&label, 3, Some(&detail), None));
                }
            }
        }
        for item in parse_file(source).value {
            if let FileItem::Macro(def) = item {
                let label = format!("@{}", def.name.value);
                if label.to_ascii_lowercase().starts_with(&prefix_lc) && seen.insert(label.clone())
                {
                    let params: Vec<&str> = def.params.iter().map(|p| p.value.as_str()).collect();
                    let detail = format!("MACRO {}({})", def.name.value, params.join(", "));
                    items.push(completion_item(&label, 3, Some(&detail), None));
                }
            }
        }
        return items;
    }

    if let Some(ref proj) = project {
        for m in &proj.models {
            let fqn = m.canonical_name.display_fqn();
            let short = m.def.header.name.display_name();
            for candidate in [short, fqn] {
                if (prefix_lc.is_empty() || candidate.to_ascii_lowercase().starts_with(&prefix_lc))
                    && seen.insert(candidate.clone())
                {
                    items.push(completion_item(&candidate, 7, Some("karst model"), None));
                }
            }
        }
        for (tbl_ref, meta) in &proj.catalog.tables {
            let fqn = tbl_ref.display_fqn();
            if (prefix_lc.is_empty() || fqn.to_ascii_lowercase().starts_with(&prefix_lc))
                && seen.insert(fqn.clone())
            {
                items.push(completion_item(&fqn, 7, Some("catalog table"), None));
            }
            for col in &meta.columns {
                if (prefix_lc.is_empty() || col.name.to_ascii_lowercase().starts_with(&prefix_lc))
                    && seen.insert(col.name.clone())
                {
                    let detail = col.data_type.display_sql();
                    items.push(completion_item(&col.name, 5, Some(&detail), None));
                }
            }
        }
        if let Some(lineage) = compute_lineage_for_project(proj, &proj.config.default_env) {
            for mod_lin in lineage.models.values() {
                for col in &mod_lin.columns {
                    if (prefix_lc.is_empty()
                        || col.name.to_ascii_lowercase().starts_with(&prefix_lc))
                        && seen.insert(col.name.clone())
                    {
                        let detail = col
                            .data_type
                            .as_ref()
                            .map_or_else(|| "column".to_string(), |d| d.display_sql());
                        items.push(completion_item(&col.name, 5, Some(&detail), None));
                    }
                }
            }
        }
    }

    items
}

/// Extract hierarchical LSP `DocumentSymbol` entries (`MODEL`, `MACRO`, `AUDIT`, DDL, CTEs).
#[must_use]
pub fn document_symbols(source: &str) -> JsonValue {
    let parsed = parse_file(source);
    let mut symbols = Vec::new();

    for item in &parsed.value {
        match item {
            FileItem::Model(m) => {
                let name = m.header.name.display_name();
                let children = m
                    .query
                    .as_ref()
                    .map(|q| cte_symbols(source, q))
                    .unwrap_or_default();
                symbols.push(make_symbol(
                    source,
                    &name,
                    model_kind_label(&m.header.kind),
                    23, // SymbolKind::Struct
                    m.span,
                    m.header.name.span,
                    children,
                ));
            }
            FileItem::Macro(mac) => {
                let name = format!("@{}", mac.name.value);
                symbols.push(make_symbol(
                    source,
                    &name,
                    "MACRO",
                    12, // SymbolKind::Function
                    mac.span,
                    mac.name.span,
                    Vec::new(),
                ));
            }
            FileItem::Audit(aud) => {
                let children = cte_symbols(source, &aud.query);
                symbols.push(make_symbol(
                    source,
                    &aud.name.value,
                    "AUDIT",
                    6, // SymbolKind::Method
                    aud.span,
                    aud.name.span,
                    children,
                ));
            }
            FileItem::Statement(Statement::CreateTable(ct)) => {
                let name = ct.name.display_name();
                symbols.push(make_symbol(
                    source,
                    &name,
                    "CREATE TABLE",
                    5, // SymbolKind::Class
                    ct.span,
                    ct.name.span,
                    Vec::new(),
                ));
            }
            FileItem::Statement(Statement::CreateView(cv)) => {
                let name = cv.name.display_name();
                let children = cte_symbols(source, &cv.query);
                symbols.push(make_symbol(
                    source,
                    &name,
                    "CREATE VIEW",
                    5, // SymbolKind::Class
                    cv.span,
                    cv.name.span,
                    children,
                ));
            }
            FileItem::Statement(Statement::CreateMaterializedView(cmv)) => {
                let name = cmv.name.display_name();
                let children = cte_symbols(source, &cmv.query);
                symbols.push(make_symbol(
                    source,
                    &name,
                    "CREATE MATERIALIZED VIEW",
                    5, // SymbolKind::Class
                    cmv.span,
                    cmv.name.span,
                    children,
                ));
            }
            FileItem::Statement(Statement::Query(q)) => {
                symbols.extend(cte_symbols(source, q));
            }
            FileItem::Statement(_) | FileItem::Error(_) => {}
        }
    }

    json_arr(symbols)
}

fn make_symbol(
    source: &str,
    name: &str,
    detail: &str,
    kind: i64,
    range_span: Span,
    sel_span: Span,
    children: Vec<JsonValue>,
) -> JsonValue {
    let full_span = range_span.merge(sel_span);
    json_obj(vec![
        ("name", json_str(name)),
        ("detail", json_str(detail)),
        ("kind", json_int(kind)),
        ("range", span_to_lsp_range(source, full_span)),
        ("selectionRange", span_to_lsp_range(source, sel_span)),
        ("children", json_arr(children)),
    ])
}

fn cte_symbols(source: &str, query: &Query) -> Vec<JsonValue> {
    query
        .with
        .iter()
        .map(|cte| {
            let children = cte_symbols(source, &cte.query);
            make_symbol(
                source,
                &cte.name.value,
                "CTE",
                13, // SymbolKind::Variable
                cte.name.span.merge(cte.query.span),
                cte.name.span,
                children,
            )
        })
        .collect()
}

const fn model_kind_label(kind: &ModelKind) -> &'static str {
    match kind {
        ModelKind::View => "VIEW",
        ModelKind::Full => "FULL",
        ModelKind::IncrementalByTimeRange { .. } => "INCREMENTAL_BY_TIME_RANGE",
        ModelKind::IncrementalByUniqueKey { .. } => "INCREMENTAL_BY_UNIQUE_KEY",
        ModelKind::MaterializedView { .. } => "MATERIALIZED_VIEW",
        ModelKind::ScdType2 { .. } => "SCD_TYPE_2",
        ModelKind::Seed => "SEED",
        ModelKind::External => "EXTERNAL",
    }
}

/// Search models, macros, and audits across the workspace for `workspace/symbol`.
#[must_use]
pub fn workspace_symbols(
    query: &str,
    workspace_root: Option<&Path>,
    open_docs: &BTreeMap<String, String>,
) -> Vec<JsonValue> {
    let mut files = BTreeMap::new();
    let project_root = workspace_root.and_then(find_project_root).or_else(|| {
        open_docs
            .keys()
            .find_map(|u| resolve_project_root(u, workspace_root))
    });

    if let Some(root) = project_root {
        if let Ok(project) = load_project(&root) {
            for rel in [
                &project.config.models_dir,
                &project.config.macros_dir,
                &project.config.audits_dir,
            ] {
                collect_dir_sql_files(&root.join(rel), &mut files);
            }
        }
    }
    for (open_uri, open_src) in open_docs {
        files.insert(canonical_uri_key(open_uri), open_src.clone());
    }

    let needle = query.trim().to_ascii_lowercase();
    let mut out = Vec::new();
    for (file_uri, file_src) in &files {
        for item in &parse_file(file_src).value {
            let (name, kind, container, span) = match item {
                FileItem::Model(m) => (
                    m.header.name.display_name(),
                    23, // SymbolKind::Struct
                    model_kind_label(&m.header.kind),
                    m.header.name.span,
                ),
                FileItem::Macro(mac) => (
                    format!("@{}", mac.name.value),
                    12, // SymbolKind::Function
                    "MACRO",
                    mac.name.span,
                ),
                FileItem::Audit(aud) => (
                    aud.name.value.clone(),
                    6, // SymbolKind::Method
                    "AUDIT",
                    aud.name.span,
                ),
                _ => continue,
            };
            if needle.is_empty() || name.to_ascii_lowercase().contains(&needle) {
                out.push(json_obj(vec![
                    ("name", json_str(name)),
                    ("kind", json_int(kind)),
                    ("containerName", json_str(container)),
                    ("location", location_json(file_uri, file_src, span)),
                ]));
            }
        }
    }
    out
}

fn query_has_wildcard(q: &Query) -> bool {
    q.with.iter().any(|cte| query_has_wildcard(&cte.query)) || set_expr_has_wildcard(&q.body)
}

fn set_expr_has_wildcard(expr: &SetExpr) -> bool {
    match expr {
        SetExpr::Select(sel) => sel.projection.iter().any(|item| {
            matches!(
                item,
                SelectItem::Wildcard | SelectItem::QualifiedWildcard(_)
            )
        }),
        SetExpr::SetOp { left, right, .. } => {
            set_expr_has_wildcard(left) || set_expr_has_wildcard(right)
        }
        SetExpr::Values(_) => false,
    }
}

/// Suggest code actions such as expanding `SELECT *` to explicit columns and formatting.
#[must_use]
pub fn code_actions(
    uri: &str,
    source: &str,
    workspace_root: Option<&Path>,
    open_docs: &BTreeMap<String, String>,
) -> Vec<JsonValue> {
    let mut actions = Vec::new();
    let parsed = parse_file(source);

    let has_star_model = parsed.value.iter().any(|item| {
        matches!(
            item,
            FileItem::Model(m) if m.query.as_ref().is_some_and(query_has_wildcard)
        )
    });

    if has_star_model {
        if let Some(root) = resolve_project_root(uri, workspace_root) {
            if let Some(project) = load_project_with_overrides(&root, open_docs) {
                if let Some(lineage) =
                    compute_lineage_for_project(&project, &project.config.default_env)
                {
                    let mut edits = Vec::new();
                    for item in &parsed.value {
                        let FileItem::Model(m) = item else {
                            continue;
                        };
                        let Some(ref orig_q) = m.query else {
                            continue;
                        };
                        if !query_has_wildcard(orig_q) {
                            continue;
                        }
                        let Some(cn) = CanonicalTableRef::resolve(
                            &m.header.name,
                            project.config.default_metalake.as_deref(),
                            project.config.default_catalog.as_deref(),
                            project.config.default_schema.as_deref(),
                        ) else {
                            continue;
                        };
                        let Some(mod_lin) = lineage.models.get(&cn) else {
                            continue;
                        };
                        let Some(ref expanded_q) = mod_lin.expanded_query else {
                            continue;
                        };
                        if query_has_wildcard(expanded_q) || mod_lin.columns.is_empty() {
                            continue;
                        }
                        let formatted = format_file(
                            &[FileItem::Statement(Statement::Query(Box::new(
                                expanded_q.clone(),
                            )))],
                            &TriviaStore::default(),
                        );
                        let span_slice = source
                            .get(orig_q.span.start as usize..orig_q.span.end as usize)
                            .unwrap_or("");
                        let replacement = if span_slice.trim_end().ends_with(';') {
                            formatted.trim_end().to_string()
                        } else {
                            formatted
                                .trim_end()
                                .trim_end_matches(';')
                                .trim_end()
                                .to_string()
                        };
                        edits.push(json_obj(vec![
                            ("range", span_to_lsp_range(source, orig_q.span)),
                            ("newText", json_str(replacement)),
                        ]));
                    }
                    if !edits.is_empty() {
                        actions.push(json_obj(vec![
                            ("title", json_str("Expand SELECT * to explicit columns")),
                            ("kind", json_str("refactor.rewrite")),
                            (
                                "edit",
                                json_obj(vec![("changes", json_obj(vec![(uri, json_arr(edits))]))]),
                            ),
                        ]));
                    }
                }
            }
        }
    }

    if let Some(fmt_edits) = format_document(source) {
        if !fmt_edits.is_empty() {
            actions.push(json_obj(vec![
                ("title", json_str("Format SQL with Karst")),
                ("kind", json_str("source.formatDocument")),
                (
                    "edit",
                    json_obj(vec![(
                        "changes",
                        json_obj(vec![(uri, json_arr(fmt_edits))]),
                    )]),
                ),
            ]));
        }
    }

    actions
}

/// Canonical LSP semantic token type legend published during `initialize`.
pub const SEMANTIC_TOKEN_TYPES: &[&str] = &[
    "keyword",
    "macro",
    "decorator",
    "comment",
    "string",
    "number",
    "variable",
];

fn push_span_lines(source: &str, span: Span, tok_type: u32, out: &mut Vec<(u32, u32, u32, u32)>) {
    let start = (span.start as usize).min(source.len());
    let end = (span.end as usize).min(source.len());
    if start >= end {
        return;
    }
    let slice = &source[start..end];
    let (mut line, mut col) = offset_to_lsp_pos(source, start as u32);
    for (idx, piece) in slice.split('\n').enumerate() {
        if idx > 0 {
            line += 1;
            col = 0;
        }
        let cleaned = piece.strip_suffix('\r').unwrap_or(piece);
        let len = cleaned.encode_utf16().count() as u32;
        if len > 0 {
            out.push((line, col, len, tok_type));
        }
    }
}

/// Encode lexed tokens, hints, macros, and comments into LSP delta semantic tokens.
#[must_use]
pub fn semantic_tokens_full(source: &str) -> JsonValue {
    let lex = tokenize(source);
    let mut raw: Vec<(u32, u32, u32, u32)> = Vec::new();

    for tok in &lex.tokens {
        let tok_type = match &tok.kind {
            TokenKind::Keyword(_) => Some(0),
            TokenKind::MacroIdent(_) => Some(1),
            TokenKind::Hint(_) => Some(2),
            TokenKind::StringLit(_) => Some(4),
            TokenKind::Number(_) => Some(5),
            TokenKind::Ident(_) | TokenKind::QuotedIdent { .. } => Some(6),
            _ => None,
        };
        if let Some(ty) = tok_type {
            push_span_lines(source, tok.span, ty, &mut raw);
        }
    }

    for (_, trivia_list) in lex.trivia.iter() {
        for tr in trivia_list {
            push_span_lines(source, tr.span, 3, &mut raw);
        }
    }

    raw.sort_by_key(|&(line, col, _, _)| (line, col));

    let mut data = Vec::with_capacity(raw.len() * 5);
    let mut prev_line = 0u32;
    let mut prev_col = 0u32;
    for (line, col, len, tok_type) in raw {
        let delta_line = line - prev_line;
        let delta_start = if delta_line == 0 {
            col.saturating_sub(prev_col)
        } else {
            col
        };
        data.push(json_int(i64::from(delta_line)));
        data.push(json_int(i64::from(delta_start)));
        data.push(json_int(i64::from(len)));
        data.push(json_int(i64::from(tok_type)));
        data.push(json_int(0));
        prev_line = line;
        prev_col = col;
    }

    json_obj(vec![("data", json_arr(data))])
}

const BUILTIN_SQL_SIGNATURES: &[(&str, &str, &[&str], &str)] = &[
    (
        "COALESCE",
        "COALESCE(expr1, expr2, ...)",
        &["expr1", "expr2", "..."],
        "Returns the first non-NULL expression in the argument list.",
    ),
    (
        "DATE_TRUNC",
        "DATE_TRUNC(datetime, unit)",
        &["datetime", "unit"],
        "Truncates `datetime` to the specified grain (`'day'`, `'hour'`, `'month'`, `'year'`).",
    ),
    (
        "DATE_ADD",
        "DATE_ADD(date, interval)",
        &["date", "interval"],
        "Adds a SQL `INTERVAL` expression to a date or datetime value.",
    ),
    (
        "DATEDIFF",
        "DATEDIFF(end_date, start_date)",
        &["end_date", "start_date"],
        "Returns `end_date - start_date` in days.",
    ),
    (
        "IF",
        "IF(cond, then_expr, else_expr)",
        &["cond", "then_expr", "else_expr"],
        "Evaluates `then_expr` when `cond` is true, otherwise `else_expr`.",
    ),
    (
        "GROUP_CONCAT",
        "GROUP_CONCAT(expr, separator)",
        &["expr", "separator"],
        "Concatenates non-NULL values within each group using `separator`.",
    ),
    (
        "ARRAY_AGG",
        "ARRAY_AGG(expr)",
        &["expr"],
        "Collects input values from each group into a Doris `ARRAY`.",
    ),
    (
        "ROUND",
        "ROUND(value, digits)",
        &["value", "digits"],
        "Rounds a numeric `value` to `digits` decimal places.",
    ),
];

fn extract_callee_before(bytes: &[u8], open_paren_idx: usize) -> Option<String> {
    let mut end = open_paren_idx;
    while end > 0 && matches!(bytes[end - 1], b' ' | b'\t') {
        end -= 1;
    }
    if end == 0 {
        return None;
    }
    let mut start = end;
    while start > 0 && (bytes[start - 1].is_ascii_alphanumeric() || bytes[start - 1] == b'_') {
        start -= 1;
    }
    if start == end {
        return None;
    }
    if start > 0 && bytes[start - 1] == b'@' {
        start -= 1;
    }
    std::str::from_utf8(&bytes[start..end])
        .ok()
        .map(str::to_string)
}

fn find_enclosing_call(source: &str, cursor_offset: usize) -> Option<(String, usize)> {
    let bytes = source.as_bytes();
    let limit = cursor_offset.min(bytes.len());
    let mut stack: Vec<(Option<String>, usize)> = Vec::new();
    let mut i = 0usize;
    let mut in_single_quote = false;
    let mut in_line_comment = false;
    let mut in_block_comment = false;

    while i < limit {
        if in_line_comment {
            if bytes[i] == b'\n' {
                in_line_comment = false;
            }
            i += 1;
            continue;
        }
        if in_block_comment {
            if i + 1 < limit && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                in_block_comment = false;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if in_single_quote {
            if bytes[i] == b'\'' {
                if i + 1 < limit && bytes[i + 1] == b'\'' {
                    i += 2;
                    continue;
                }
                in_single_quote = false;
            }
            i += 1;
            continue;
        }

        if i + 1 < limit && bytes[i] == b'-' && bytes[i + 1] == b'-' {
            in_line_comment = true;
            i += 2;
            continue;
        }
        if i + 1 < limit && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            in_block_comment = true;
            i += 2;
            continue;
        }
        match bytes[i] {
            b'\'' => in_single_quote = true,
            b'(' => stack.push((extract_callee_before(bytes, i), 0)),
            b',' => {
                if let Some(top) = stack.last_mut() {
                    top.1 += 1;
                }
            }
            b')' => {
                stack.pop();
            }
            _ => {}
        }
        i += 1;
    }

    stack
        .into_iter()
        .rev()
        .find_map(|(callee, arg_idx)| callee.map(|name| (name, arg_idx)))
}

/// Resolve active call signature and parameter index for `textDocument/signatureHelp`.
#[must_use]
pub fn signature_help(
    uri: &str,
    source: &str,
    line: u32,
    character: u32,
    workspace_root: Option<&Path>,
    open_docs: &BTreeMap<String, String>,
) -> Option<JsonValue> {
    let offset = lsp_pos_to_offset(source, line, character);
    let (callee, active_param) = find_enclosing_call(source, offset)?;

    let (label, params, doc): (String, Vec<String>, String) = if let Some(macro_name) =
        callee.strip_prefix('@')
    {
        match macro_name.to_ascii_lowercase().as_str() {
            "if" => (
                "@if(cond, then_expr, else_expr)".to_string(),
                vec![
                    "cond".to_string(),
                    "then_expr".to_string(),
                    "else_expr".to_string(),
                ],
                "Tier-1 compile-time AST conditional macro.".to_string(),
            ),
            "each" => (
                "@each(items, var, expr)".to_string(),
                vec!["items".to_string(), "var".to_string(), "expr".to_string()],
                "Tier-1 compile-time AST iteration macro.".to_string(),
            ),
            _ => {
                let def = find_local_macro(source, macro_name).or_else(|| {
                    let root = resolve_project_root(uri, workspace_root)?;
                    let project = load_project_with_overrides(&root, open_docs)?;
                    project.macros.get(macro_name).cloned()
                })?;
                let param_names: Vec<String> = def.params.iter().map(|p| p.value.clone()).collect();
                let label = format!("@{}({})", def.name.value, param_names.join(", "));
                (label, param_names, "Karst user-defined macro.".to_string())
            }
        }
    } else {
        let fn_upper = callee.to_ascii_uppercase();
        let (_, sig_label, sig_params, sig_doc) = BUILTIN_SQL_SIGNATURES
            .iter()
            .find(|(name, _, _, _)| *name == fn_upper)?;
        (
            (*sig_label).to_string(),
            sig_params.iter().map(|s| (*s).to_string()).collect(),
            (*sig_doc).to_string(),
        )
    };

    let active = if params.is_empty() {
        0
    } else {
        active_param.min(params.len() - 1)
    };
    let param_objs: Vec<JsonValue> = params
        .into_iter()
        .map(|p| json_obj(vec![("label", json_str(p))]))
        .collect();
    let sig_obj = json_obj(vec![
        ("label", json_str(label)),
        ("documentation", json_str(doc)),
        ("parameters", json_arr(param_objs)),
    ]);

    Some(json_obj(vec![
        ("signatures", json_arr(vec![sig_obj])),
        ("activeSignature", json_int(0)),
        ("activeParameter", json_int(active as i64)),
    ]))
}

fn push_fold_span(
    source: &str,
    span: Span,
    kind: Option<&'static str>,
    seen: &mut BTreeMap<(u32, u32), Option<&'static str>>,
) {
    if span.start >= span.end {
        return;
    }
    let (start_line, _) = offset_to_lsp_pos(source, span.start);
    let end_off = span.end.saturating_sub(1).max(span.start);
    let (end_line, _) = offset_to_lsp_pos(source, end_off);
    if start_line < end_line {
        seen.entry((start_line, end_line)).or_insert(kind);
    }
}

fn collect_cte_folds(
    source: &str,
    query: &Query,
    seen: &mut BTreeMap<(u32, u32), Option<&'static str>>,
) {
    for cte in &query.with {
        push_fold_span(source, cte.query.span, None, seen);
        collect_cte_folds(source, &cte.query, seen);
    }
}

/// Compute foldable ranges for models, CTEs, macros, audits, DDL, and comment blocks.
#[must_use]
pub fn folding_ranges(source: &str) -> Vec<JsonValue> {
    let mut seen: BTreeMap<(u32, u32), Option<&'static str>> = BTreeMap::new();
    let parsed = parse_file(source);

    for item in &parsed.value {
        match item {
            FileItem::Model(m) => {
                push_fold_span(source, m.header.span, None, &mut seen);
                push_fold_span(source, m.span, None, &mut seen);
                if let Some(q) = &m.query {
                    collect_cte_folds(source, q, &mut seen);
                }
            }
            FileItem::Macro(mac) => {
                push_fold_span(source, mac.span, None, &mut seen);
            }
            FileItem::Audit(aud) => {
                push_fold_span(source, aud.span, None, &mut seen);
                collect_cte_folds(source, &aud.query, &mut seen);
            }
            FileItem::Statement(stmt) => match stmt {
                Statement::Query(q) => {
                    push_fold_span(source, q.span, None, &mut seen);
                    collect_cte_folds(source, q, &mut seen);
                }
                Statement::CreateTable(ct) => {
                    push_fold_span(source, ct.span, None, &mut seen);
                }
                Statement::CreateView(cv) => {
                    push_fold_span(source, cv.span, None, &mut seen);
                    collect_cte_folds(source, &cv.query, &mut seen);
                }
                Statement::CreateMaterializedView(cmv) => {
                    push_fold_span(source, cmv.span, None, &mut seen);
                    collect_cte_folds(source, &cmv.query, &mut seen);
                }
                Statement::Insert(ins) => {
                    push_fold_span(source, ins.span, None, &mut seen);
                    collect_cte_folds(source, &ins.source, &mut seen);
                }
                _ => {}
            },
            FileItem::Error(_) => {}
        }
    }

    let lex = tokenize(source);
    let mut line_comment_lines: Vec<u32> = Vec::new();
    for (_, list) in lex.trivia.iter() {
        for tr in list {
            match tr.kind {
                TriviaKind::BlockComment => {
                    push_fold_span(source, tr.span, Some("comment"), &mut seen);
                }
                TriviaKind::LineComment => {
                    let (line, _) = offset_to_lsp_pos(source, tr.span.start);
                    line_comment_lines.push(line);
                }
            }
        }
    }
    line_comment_lines.sort_unstable();
    line_comment_lines.dedup();
    let mut idx = 0usize;
    while idx < line_comment_lines.len() {
        let run_start = line_comment_lines[idx];
        let mut run_end = run_start;
        while idx + 1 < line_comment_lines.len() && line_comment_lines[idx + 1] == run_end + 1 {
            idx += 1;
            run_end = line_comment_lines[idx];
        }
        if run_start < run_end {
            seen.entry((run_start, run_end)).or_insert(Some("comment"));
        }
        idx += 1;
    }

    seen.into_iter()
        .map(|((start_line, end_line), kind)| {
            let mut entries = vec![
                ("startLine", json_int(i64::from(start_line))),
                ("endLine", json_int(i64::from(end_line))),
            ];
            if let Some(k) = kind {
                entries.push(("kind", json_str(k)));
            }
            json_obj(entries)
        })
        .collect()
}

/// Emit parameter name inlay hints (`kind: 2`) on `@macro(...)` call arguments.
#[must_use]
pub fn inlay_hints(
    uri: &str,
    source: &str,
    start_line: u32,
    end_line: u32,
    workspace_root: Option<&Path>,
    open_docs: &BTreeMap<String, String>,
) -> Vec<JsonValue> {
    let lex = tokenize(source);
    let tokens = &lex.tokens;
    let mut loaded_project: Option<Option<LoadedProject>> = None;
    let mut out = Vec::new();

    for i in 0..tokens.len() {
        let TokenKind::MacroIdent(macro_name) = &tokens[i].kind else {
            continue;
        };
        if !matches!(tokens.get(i + 1).map(|t| &t.kind), Some(TokenKind::LParen)) {
            continue;
        }

        let params: Option<Vec<String>> = match macro_name.to_ascii_lowercase().as_str() {
            "if" => Some(vec![
                "cond".to_string(),
                "then_expr".to_string(),
                "else_expr".to_string(),
            ]),
            "each" => Some(vec![
                "items".to_string(),
                "var".to_string(),
                "expr".to_string(),
            ]),
            _ => find_local_macro(source, macro_name)
                .map(|def| def.params.iter().map(|p| p.value.clone()).collect())
                .or_else(|| {
                    let project = loaded_project
                        .get_or_insert_with(|| {
                            resolve_project_root(uri, workspace_root)
                                .and_then(|r| load_project_with_overrides(&r, open_docs))
                        })
                        .as_ref()?;
                    let def = project.macros.get(macro_name)?;
                    Some(def.params.iter().map(|p| p.value.clone()).collect())
                }),
        };
        let Some(params) = params else {
            continue;
        };
        if params.is_empty() {
            continue;
        }

        let mut arg_starts: Vec<(usize, Span)> = Vec::new();
        let mut depth = 1usize;
        let mut arg_idx = 0usize;
        let mut expect_arg_start = true;
        for tok in &tokens[(i + 2)..] {
            match tok.kind {
                TokenKind::LParen => {
                    if expect_arg_start && depth == 1 {
                        arg_starts.push((arg_idx, tok.span));
                        expect_arg_start = false;
                    }
                    depth += 1;
                }
                TokenKind::RParen => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                TokenKind::Comma if depth == 1 => {
                    arg_idx += 1;
                    expect_arg_start = true;
                }
                TokenKind::Eof => break,
                _ => {
                    if depth == 1 && expect_arg_start {
                        arg_starts.push((arg_idx, tok.span));
                        expect_arg_start = false;
                    }
                }
            }
        }

        for (idx, span) in arg_starts {
            if let Some(param_name) = params.get(idx) {
                let (line, col) = offset_to_lsp_pos(source, span.start);
                if line >= start_line && line <= end_line {
                    out.push(json_obj(vec![
                        (
                            "position",
                            json_obj(vec![
                                ("line", json_int(i64::from(line))),
                                ("character", json_int(i64::from(col))),
                            ]),
                        ),
                        ("label", json_str(format!("{param_name}:"))),
                        ("kind", json_int(2)),
                        ("paddingRight", json_bool(true)),
                    ]));
                }
            }
        }
    }

    out
}

fn token_ident_name(kind: &TokenKind) -> Option<&str> {
    match kind {
        TokenKind::Ident(s) => Some(s.as_str()),
        TokenKind::QuotedIdent { value, .. } => Some(value.as_str()),
        _ => None,
    }
}

/// Highlight all occurrences of the symbol (macro or identifier/CTE) under the cursor.
#[must_use]
pub fn document_highlights(source: &str, line: u32, character: u32) -> Vec<JsonValue> {
    let lex = tokenize(source);
    let tokens = &lex.tokens;
    let offset = lsp_pos_to_offset(source, line, character) as u32;

    let cur_idx = tokens
        .iter()
        .position(|t| t.span.start <= offset && offset < t.span.end)
        .or_else(|| {
            tokens
                .iter()
                .position(|t| t.span.end == offset && t.span.start < t.span.end)
        });
    let Some(cur_idx) = cur_idx else {
        return Vec::new();
    };

    let (is_macro, target): (bool, String) = match &tokens[cur_idx].kind {
        TokenKind::MacroIdent(name) => (true, name.clone()),
        kind => {
            let Some(name) = token_ident_name(kind) else {
                return Vec::new();
            };
            let after_macro_kw = cur_idx > 0
                && matches!(tokens[cur_idx - 1].kind, TokenKind::Keyword(Keyword::Macro));
            (after_macro_kw, name.to_string())
        }
    };

    let mut out = Vec::new();
    for (idx, tok) in tokens.iter().enumerate() {
        let is_macro_kw =
            idx > 0 && matches!(tokens[idx - 1].kind, TokenKind::Keyword(Keyword::Macro));
        if is_macro {
            let kind = match &tok.kind {
                TokenKind::MacroIdent(n) if n.eq_ignore_ascii_case(&target) => Some(2),
                k if is_macro_kw
                    && token_ident_name(k).is_some_and(|n| n.eq_ignore_ascii_case(&target)) =>
                {
                    Some(3)
                }
                _ => None,
            };
            if let Some(k) = kind {
                out.push(json_obj(vec![
                    ("range", span_to_lsp_range(source, tok.span)),
                    ("kind", json_int(k)),
                ]));
            }
        } else if !is_macro_kw {
            if let Some(name) = token_ident_name(&tok.kind) {
                if name.eq_ignore_ascii_case(&target) {
                    let after_as =
                        idx > 0 && matches!(tokens[idx - 1].kind, TokenKind::Keyword(Keyword::As));
                    let cte_def = matches!(
                        tokens.get(idx + 1).map(|t| &t.kind),
                        Some(TokenKind::Keyword(Keyword::As))
                    ) && matches!(
                        tokens.get(idx + 2).map(|t| &t.kind),
                        Some(TokenKind::LParen)
                    );
                    let kind = if after_as || cte_def { 3 } else { 2 };
                    out.push(json_obj(vec![
                        ("range", span_to_lsp_range(source, tok.span)),
                        ("kind", json_int(kind)),
                    ]));
                }
            }
        }
    }
    out
}

fn collect_cte_selection_spans(query: &Query, offset: u32, spans: &mut Vec<(u32, u32)>) {
    for cte in &query.with {
        let s = cte.query.span;
        if s.start < s.end && s.start <= offset && offset <= s.end {
            spans.push((s.start, s.end));
            collect_cte_selection_spans(&cte.query, offset, spans);
        }
    }
}

/// Build nested `SelectionRange` chains from token/paren level out to the full document.
#[must_use]
pub fn selection_ranges(source: &str, positions: &[(u32, u32)]) -> Vec<JsonValue> {
    let parsed = parse_file(source);
    let lex = tokenize(source);

    let mut paren_spans: Vec<(u32, u32)> = Vec::new();
    let mut stack: Vec<u32> = Vec::new();
    for tok in &lex.tokens {
        match tok.kind {
            TokenKind::LParen => stack.push(tok.span.start),
            TokenKind::RParen => {
                if let Some(start) = stack.pop() {
                    if start < tok.span.end {
                        paren_spans.push((start, tok.span.end));
                    }
                }
            }
            _ => {}
        }
    }

    let doc_end = source.len() as u32;
    let mut results = Vec::with_capacity(positions.len());

    for &(line, character) in positions {
        let offset = lsp_pos_to_offset(source, line, character) as u32;
        let mut spans: Vec<(u32, u32)> = Vec::new();

        if doc_end > 0 {
            spans.push((0, doc_end));
        }

        for item in &parsed.value {
            match item {
                FileItem::Model(m) => {
                    for s in [m.span, m.header.span] {
                        if s.start < s.end && s.start <= offset && offset <= s.end {
                            spans.push((s.start, s.end));
                        }
                    }
                    if let Some(q) = &m.query {
                        if q.span.start < q.span.end
                            && q.span.start <= offset
                            && offset <= q.span.end
                        {
                            spans.push((q.span.start, q.span.end));
                            collect_cte_selection_spans(q, offset, &mut spans);
                        }
                    }
                }
                FileItem::Macro(mac) => {
                    if mac.span.start < mac.span.end
                        && mac.span.start <= offset
                        && offset <= mac.span.end
                    {
                        spans.push((mac.span.start, mac.span.end));
                    }
                }
                FileItem::Audit(aud) => {
                    if aud.span.start < aud.span.end
                        && aud.span.start <= offset
                        && offset <= aud.span.end
                    {
                        spans.push((aud.span.start, aud.span.end));
                        collect_cte_selection_spans(&aud.query, offset, &mut spans);
                    }
                }
                FileItem::Statement(stmt) => match stmt {
                    Statement::Query(q) => {
                        if q.span.start < q.span.end
                            && q.span.start <= offset
                            && offset <= q.span.end
                        {
                            spans.push((q.span.start, q.span.end));
                            collect_cte_selection_spans(q, offset, &mut spans);
                        }
                    }
                    Statement::CreateTable(ct) => {
                        if ct.span.start < ct.span.end
                            && ct.span.start <= offset
                            && offset <= ct.span.end
                        {
                            spans.push((ct.span.start, ct.span.end));
                        }
                    }
                    Statement::CreateView(cv) => {
                        if cv.span.start < cv.span.end
                            && cv.span.start <= offset
                            && offset <= cv.span.end
                        {
                            spans.push((cv.span.start, cv.span.end));
                            collect_cte_selection_spans(&cv.query, offset, &mut spans);
                        }
                    }
                    Statement::CreateMaterializedView(cmv) => {
                        if cmv.span.start < cmv.span.end
                            && cmv.span.start <= offset
                            && offset <= cmv.span.end
                        {
                            spans.push((cmv.span.start, cmv.span.end));
                            collect_cte_selection_spans(&cmv.query, offset, &mut spans);
                        }
                    }
                    Statement::Insert(ins)
                        if ins.span.start < ins.span.end
                            && ins.span.start <= offset
                            && offset <= ins.span.end =>
                    {
                        spans.push((ins.span.start, ins.span.end));
                        collect_cte_selection_spans(&ins.source, offset, &mut spans);
                    }
                    _ => {}
                },
                FileItem::Error(_) => {}
            }
        }

        for &(s, e) in &paren_spans {
            if s <= offset && offset <= e {
                spans.push((s, e));
            }
        }

        let inner_tok = lex
            .tokens
            .iter()
            .find(|t| t.span.start < t.span.end && t.span.start <= offset && offset < t.span.end)
            .or_else(|| {
                lex.tokens
                    .iter()
                    .find(|t| t.span.start < t.span.end && t.span.end == offset)
            });
        if let Some(tok) = inner_tok {
            spans.push((tok.span.start, tok.span.end));
        }

        // Sort outermost -> innermost, dedup, and retain strictly enclosing chain.
        spans.sort_by(|&(a_s, a_e), &(b_s, b_e)| {
            let len_a = a_e.saturating_sub(a_s);
            let len_b = b_e.saturating_sub(b_s);
            len_b.cmp(&len_a).then_with(|| a_s.cmp(&b_s))
        });
        spans.dedup();

        let mut chain: Vec<(u32, u32)> = Vec::new();
        for (s, e) in spans {
            if let Some(&(ps, pe)) = chain.last() {
                if s >= ps && e <= pe && (s != ps || e != pe) {
                    chain.push((s, e));
                }
            } else {
                chain.push((s, e));
            }
        }

        if chain.is_empty() {
            let zero = Span::new(offset, offset);
            results.push(json_obj(vec![("range", span_to_lsp_range(source, zero))]));
        } else {
            let mut node: Option<JsonValue> = None;
            for (s, e) in chain {
                let mut entries = vec![("range", span_to_lsp_range(source, Span::new(s, e)))];
                if let Some(parent) = node {
                    entries.push(("parent", parent));
                }
                node = Some(json_obj(entries));
            }
            if let Some(root_node) = node {
                results.push(root_node);
            }
        }
    }

    results
}

fn pluralize(count: usize, singular: &str, plural: &str) -> String {
    if count == 1 {
        format!("1 {singular}")
    } else {
        format!("{count} {plural}")
    }
}

fn audit_expr_matches(expr: &Expr, audit_name: &str) -> bool {
    match expr {
        Expr::Function { name, .. } => name
            .parts
            .last()
            .is_some_and(|p| p.value.eq_ignore_ascii_case(audit_name)),
        Expr::Ident(id) => id.value.eq_ignore_ascii_case(audit_name),
        Expr::CompoundIdent(parts) => parts
            .last()
            .is_some_and(|p| p.value.eq_ignore_ascii_case(audit_name)),
        _ => false,
    }
}

/// Compute `textDocument/codeLens` annotations above `MODEL`, `MACRO`, and `AUDIT` declarations.
#[must_use]
pub fn code_lenses(
    uri: &str,
    source: &str,
    workspace_root: Option<&Path>,
    open_docs: &BTreeMap<String, String>,
) -> Vec<JsonValue> {
    let parsed = parse_file(source);
    let has_decl = parsed.value.iter().any(|item| {
        matches!(
            item,
            FileItem::Model(_) | FileItem::Macro(_) | FileItem::Audit(_)
        )
    });
    if !has_decl {
        return Vec::new();
    }

    let files = collect_workspace_sql_files(uri, source, workspace_root, open_docs);
    let parsed_files: Vec<(&str, &str, Vec<FileItem>)> = files
        .iter()
        .map(|(u, s)| (u.as_str(), s.as_str(), parse_file(s).value))
        .collect();

    let project = resolve_project_root(uri, workspace_root)
        .and_then(|root| load_project_with_overrides(&root, open_docs));
    let lineage = project
        .as_ref()
        .and_then(|p| compute_lineage_for_project(p, &p.config.default_env));
    let (def_ml, def_cat, def_sch) = project.as_ref().map_or((None, None, None), |p| {
        (
            p.config.default_metalake.as_deref(),
            p.config.default_catalog.as_deref(),
            p.config.default_schema.as_deref(),
        )
    });

    let mut out = Vec::new();
    for item in &parsed.value {
        match item {
            FileItem::Model(m) => {
                let kind_lbl = model_kind_label(&m.header.kind);
                let canon = CanonicalTableRef::resolve(&m.header.name, def_ml, def_cat, def_sch);

                let ref_count = canon.as_ref().map_or(0, |target_cn| {
                    let mut count = 0usize;
                    for (_, _, fitems) in &parsed_files {
                        for dep in extract_file_dependencies(fitems) {
                            if dep.span != m.header.name.span
                                && CanonicalTableRef::resolve(&dep, def_ml, def_cat, def_sch)
                                    .as_ref()
                                    == Some(target_cn)
                            {
                                count += 1;
                            }
                        }
                    }
                    count
                });

                let col_count = canon
                    .as_ref()
                    .and_then(|cn| lineage.as_ref().and_then(|l| l.models.get(cn)))
                    .map(|ml| ml.columns.len());

                let mut title = format!(
                    "Model ({kind_lbl}) • {}",
                    pluralize(ref_count, "reference", "references")
                );
                if let Some(cols) = col_count {
                    title.push_str(&format!(" • {}", pluralize(cols, "column", "columns")));
                }

                out.push(json_obj(vec![
                    ("range", span_to_lsp_range(source, m.header.name.span)),
                    (
                        "command",
                        json_obj(vec![("title", json_str(title)), ("command", json_str(""))]),
                    ),
                ]));
            }
            FileItem::Macro(mac) => {
                let mut ref_count = 0usize;
                for file_src in files.values() {
                    for tok in tokenize(file_src).tokens {
                        if let TokenKind::MacroIdent(name) = tok.kind {
                            if name.eq_ignore_ascii_case(&mac.name.value) {
                                ref_count += 1;
                            }
                        }
                    }
                }
                let title = format!(
                    "Macro • {}",
                    pluralize(ref_count, "reference", "references")
                );
                out.push(json_obj(vec![
                    ("range", span_to_lsp_range(source, mac.name.span)),
                    (
                        "command",
                        json_obj(vec![("title", json_str(title)), ("command", json_str(""))]),
                    ),
                ]));
            }
            FileItem::Audit(aud) => {
                let mut ref_count = 0usize;
                for (_, _, fitems) in &parsed_files {
                    for fitem in fitems {
                        if let FileItem::Model(m) = fitem {
                            if m.header
                                .audits
                                .iter()
                                .any(|e| audit_expr_matches(e, &aud.name.value))
                            {
                                ref_count += 1;
                            }
                        }
                    }
                }
                let title = format!(
                    "Audit • {}",
                    pluralize(ref_count, "reference", "references")
                );
                out.push(json_obj(vec![
                    ("range", span_to_lsp_range(source, aud.name.span)),
                    (
                        "command",
                        json_obj(vec![("title", json_str(title)), ("command", json_str(""))]),
                    ),
                ]));
            }
            FileItem::Statement(_) | FileItem::Error(_) => {}
        }
    }

    out
}

#[allow(clippy::too_many_arguments)]
fn call_hierarchy_item_json(
    name: &str,
    kind: i64,
    detail: &str,
    uri: &str,
    src: &str,
    full_span: Span,
    sel_span: Span,
    entity_kind: &str,
    canonical_key: &str,
) -> JsonValue {
    json_obj(vec![
        ("name", json_str(name)),
        ("kind", json_int(kind)),
        ("detail", json_str(detail)),
        ("uri", json_str(uri)),
        ("range", span_to_lsp_range(src, full_span)),
        ("selectionRange", span_to_lsp_range(src, sel_span)),
        (
            "data",
            json_obj(vec![
                ("entityKind", json_str(entity_kind)),
                ("canonicalName", json_str(canonical_key)),
            ]),
        ),
    ])
}

fn load_doc_text(uri: &str, open_docs: &BTreeMap<String, String>) -> String {
    if let Some(s) = open_docs.get(uri) {
        return s.clone();
    }
    uri_to_path(uri)
        .and_then(|p| fs::read_to_string(p).ok())
        .unwrap_or_default()
}

fn find_macro_def_in_files(
    macro_name: &str,
    files: &BTreeMap<String, String>,
) -> Option<(String, String, MacroDef)> {
    for (f_uri, f_src) in files {
        for item in parse_file(f_src).value {
            if let FileItem::Macro(def) = item {
                if def.name.value.eq_ignore_ascii_case(macro_name) {
                    return Some((f_uri.clone(), f_src.clone(), *def));
                }
            }
        }
    }
    None
}

/// Prepare `textDocument/prepareCallHierarchy` item for a model or macro under the cursor.
#[must_use]
pub fn prepare_call_hierarchy(
    uri: &str,
    source: &str,
    line: u32,
    character: u32,
    workspace_root: Option<&Path>,
    open_docs: &BTreeMap<String, String>,
) -> Vec<JsonValue> {
    let word = extract_word_at(source, line, character);
    if word.is_empty() {
        return Vec::new();
    }
    let offset = lsp_pos_to_offset(source, line, character);

    let mut macro_target: Option<String> = if word.starts_with('@') && !is_builtin_macro_name(&word)
    {
        Some(word.trim_start_matches('@').to_string())
    } else {
        None
    };
    if macro_target.is_none() {
        for item in parse_file(source).value {
            if let FileItem::Macro(def) = item {
                if offset >= def.name.span.start as usize && offset <= def.name.span.end as usize {
                    macro_target = Some(def.name.value);
                    break;
                }
            }
        }
    }

    let files = collect_workspace_sql_files(uri, source, workspace_root, open_docs);
    if let Some(macro_name) = macro_target {
        if let Some((def_uri, def_src, def)) = find_macro_def_in_files(&macro_name, &files) {
            return vec![call_hierarchy_item_json(
                &def.name.value,
                12, // SymbolKind::Function
                "Macro",
                &def_uri,
                &def_src,
                def.span,
                def.name.span,
                "macro",
                &def.name.value.to_ascii_lowercase(),
            )];
        }
        return Vec::new();
    }

    let Some(root) = resolve_project_root(uri, workspace_root) else {
        return Vec::new();
    };
    let Some(project) = load_project_with_overrides(&root, open_docs) else {
        return Vec::new();
    };
    let Some(m) = match_project_model(&project, &word) else {
        return Vec::new();
    };

    let fqn = m.canonical_name.display_fqn();
    let detail = format!("Model ({})", model_kind_label(&m.def.header.kind));
    let m_uri = path_to_uri(&m.path);
    vec![call_hierarchy_item_json(
        &fqn,
        5, // SymbolKind::Class
        &detail,
        &m_uri,
        &m.source,
        m.def.span,
        m.def.header.name.span,
        "model",
        &fqn,
    )]
}

/// Resolve `callHierarchy/incomingCalls` for a prepared model or macro item.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn call_hierarchy_incoming_calls(
    item: &JsonValue,
    workspace_root: Option<&Path>,
    open_docs: &BTreeMap<String, String>,
) -> Vec<JsonValue> {
    let Some(item_uri) = item.get("uri").and_then(JsonValue::as_str) else {
        return Vec::new();
    };
    let Some(data) = item.get("data") else {
        return Vec::new();
    };
    let Some(entity_kind) = data.get("entityKind").and_then(JsonValue::as_str) else {
        return Vec::new();
    };
    let Some(canon_name) = data.get("canonicalName").and_then(JsonValue::as_str) else {
        return Vec::new();
    };

    let item_src = load_doc_text(item_uri, open_docs);
    let files = collect_workspace_sql_files(item_uri, &item_src, workspace_root, open_docs);
    let project = resolve_project_root(item_uri, workspace_root)
        .and_then(|root| load_project_with_overrides(&root, open_docs));
    let (def_ml, def_cat, def_sch) = project.as_ref().map_or((None, None, None), |p| {
        (
            p.config.default_metalake.as_deref(),
            p.config.default_catalog.as_deref(),
            p.config.default_schema.as_deref(),
        )
    });

    let mut out = Vec::new();
    match entity_kind {
        "model" => {
            for (file_uri, file_src) in &files {
                for fitem in parse_file(file_src).value {
                    if let FileItem::Model(m) = fitem {
                        let Some(caller_cn) =
                            CanonicalTableRef::resolve(&m.header.name, def_ml, def_cat, def_sch)
                        else {
                            continue;
                        };
                        let caller_fqn = caller_cn.display_fqn();
                        if caller_fqn == canon_name {
                            continue;
                        }
                        let mut from_ranges = Vec::new();
                        let one = [FileItem::Model(m.clone())];
                        for dep in extract_file_dependencies(&one) {
                            if dep.span != m.header.name.span
                                && CanonicalTableRef::resolve(&dep, def_ml, def_cat, def_sch)
                                    .is_some_and(|c| c.display_fqn() == canon_name)
                            {
                                from_ranges.push(span_to_lsp_range(file_src, dep.span));
                            }
                        }
                        if !from_ranges.is_empty() {
                            let caller_item = call_hierarchy_item_json(
                                &caller_fqn,
                                5,
                                &format!("Model ({})", model_kind_label(&m.header.kind)),
                                file_uri,
                                file_src,
                                m.span,
                                m.header.name.span,
                                "model",
                                &caller_fqn,
                            );
                            out.push(json_obj(vec![
                                ("from", caller_item),
                                ("fromRanges", json_arr(from_ranges)),
                            ]));
                        }
                    }
                }
            }
        }
        "macro" => {
            for (file_uri, file_src) in &files {
                let toks = tokenize(file_src).tokens;
                for fitem in parse_file(file_src).value {
                    match fitem {
                        FileItem::Model(m) => {
                            let mut from_ranges = Vec::new();
                            for tok in &toks {
                                if tok.span.start >= m.span.start
                                    && tok.span.end <= m.span.end
                                    && matches!(
                                        &tok.kind,
                                        TokenKind::MacroIdent(n) if n.eq_ignore_ascii_case(canon_name)
                                    )
                                {
                                    from_ranges.push(span_to_lsp_range(file_src, tok.span));
                                }
                            }
                            if !from_ranges.is_empty() {
                                let caller_fqn = CanonicalTableRef::resolve(
                                    &m.header.name,
                                    def_ml,
                                    def_cat,
                                    def_sch,
                                )
                                .map_or_else(|| m.header.name.display_name(), |c| c.display_fqn());
                                let caller_item = call_hierarchy_item_json(
                                    &caller_fqn,
                                    5,
                                    &format!("Model ({})", model_kind_label(&m.header.kind)),
                                    file_uri,
                                    file_src,
                                    m.span,
                                    m.header.name.span,
                                    "model",
                                    &caller_fqn,
                                );
                                out.push(json_obj(vec![
                                    ("from", caller_item),
                                    ("fromRanges", json_arr(from_ranges)),
                                ]));
                            }
                        }
                        FileItem::Macro(mac)
                            if !mac.name.value.eq_ignore_ascii_case(canon_name) =>
                        {
                            let params_lc: BTreeSet<String> = mac
                                .params
                                .iter()
                                .map(|p| p.value.to_ascii_lowercase())
                                .collect();
                            if params_lc.contains(&canon_name.to_ascii_lowercase()) {
                                continue;
                            }
                            let mut from_ranges = Vec::new();
                            for tok in &toks {
                                if tok.span.start >= mac.span.start
                                    && tok.span.end <= mac.span.end
                                    && matches!(
                                        &tok.kind,
                                        TokenKind::MacroIdent(n) if n.eq_ignore_ascii_case(canon_name)
                                    )
                                {
                                    from_ranges.push(span_to_lsp_range(file_src, tok.span));
                                }
                            }
                            if !from_ranges.is_empty() {
                                let caller_item = call_hierarchy_item_json(
                                    &mac.name.value,
                                    12,
                                    "Macro",
                                    file_uri,
                                    file_src,
                                    mac.span,
                                    mac.name.span,
                                    "macro",
                                    &mac.name.value.to_ascii_lowercase(),
                                );
                                out.push(json_obj(vec![
                                    ("from", caller_item),
                                    ("fromRanges", json_arr(from_ranges)),
                                ]));
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        _ => {}
    }

    out
}

/// Resolve `callHierarchy/outgoingCalls` for a prepared model or macro item.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn call_hierarchy_outgoing_calls(
    item: &JsonValue,
    workspace_root: Option<&Path>,
    open_docs: &BTreeMap<String, String>,
) -> Vec<JsonValue> {
    let Some(item_uri) = item.get("uri").and_then(JsonValue::as_str) else {
        return Vec::new();
    };
    let Some(data) = item.get("data") else {
        return Vec::new();
    };
    let Some(entity_kind) = data.get("entityKind").and_then(JsonValue::as_str) else {
        return Vec::new();
    };
    let Some(canon_name) = data.get("canonicalName").and_then(JsonValue::as_str) else {
        return Vec::new();
    };

    let item_src = load_doc_text(item_uri, open_docs);
    let files = collect_workspace_sql_files(item_uri, &item_src, workspace_root, open_docs);
    let project = resolve_project_root(item_uri, workspace_root)
        .and_then(|root| load_project_with_overrides(&root, open_docs));
    let (def_ml, def_cat, def_sch) = project.as_ref().map_or((None, None, None), |p| {
        (
            p.config.default_metalake.as_deref(),
            p.config.default_catalog.as_deref(),
            p.config.default_schema.as_deref(),
        )
    });

    let mut model_defs: BTreeMap<String, (String, String, ModelDef)> = BTreeMap::new();
    let mut macro_defs: BTreeMap<String, (String, String, MacroDef)> = BTreeMap::new();
    for (file_uri, file_src) in &files {
        for fitem in parse_file(file_src).value {
            match fitem {
                FileItem::Model(m) => {
                    let fqn = CanonicalTableRef::resolve(&m.header.name, def_ml, def_cat, def_sch)
                        .map_or_else(|| m.header.name.display_name(), |c| c.display_fqn());
                    model_defs.insert(fqn, (file_uri.clone(), file_src.clone(), *m));
                }
                FileItem::Macro(mac) => {
                    macro_defs.insert(
                        mac.name.value.to_ascii_lowercase(),
                        (file_uri.clone(), file_src.clone(), *mac),
                    );
                }
                _ => {}
            }
        }
    }

    let mut out = Vec::new();
    match entity_kind {
        "model" => {
            let Some((_, m_src, m_def)) = model_defs.get(canon_name) else {
                return out;
            };
            let mut dep_spans: BTreeMap<String, Vec<Span>> = BTreeMap::new();
            let one = [FileItem::Model(Box::new(m_def.clone()))];
            for dep in extract_file_dependencies(&one) {
                if dep.span == m_def.header.name.span {
                    continue;
                }
                if let Some(up_cn) = CanonicalTableRef::resolve(&dep, def_ml, def_cat, def_sch) {
                    let up_fqn = up_cn.display_fqn();
                    if up_fqn != canon_name && model_defs.contains_key(&up_fqn) {
                        dep_spans.entry(up_fqn).or_default().push(dep.span);
                    }
                }
            }
            for (up_fqn, spans) in dep_spans {
                if let Some((up_uri, up_src, up_def)) = model_defs.get(&up_fqn) {
                    let to_item = call_hierarchy_item_json(
                        &up_fqn,
                        5,
                        &format!("Model ({})", model_kind_label(&up_def.header.kind)),
                        up_uri,
                        up_src,
                        up_def.span,
                        up_def.header.name.span,
                        "model",
                        &up_fqn,
                    );
                    let ranges: Vec<JsonValue> = spans
                        .into_iter()
                        .map(|sp| span_to_lsp_range(m_src, sp))
                        .collect();
                    out.push(json_obj(vec![
                        ("to", to_item),
                        ("fromRanges", json_arr(ranges)),
                    ]));
                }
            }

            let mut mac_spans: BTreeMap<String, Vec<Span>> = BTreeMap::new();
            for tok in tokenize(m_src).tokens {
                if tok.span.start >= m_def.span.start && tok.span.end <= m_def.span.end {
                    if let TokenKind::MacroIdent(n) = tok.kind {
                        let lc = n.to_ascii_lowercase();
                        if macro_defs.contains_key(&lc) {
                            mac_spans.entry(lc).or_default().push(tok.span);
                        }
                    }
                }
            }
            for (mac_lc, spans) in mac_spans {
                if let Some((mac_uri, mac_src, mac_def)) = macro_defs.get(&mac_lc) {
                    let to_item = call_hierarchy_item_json(
                        &mac_def.name.value,
                        12,
                        "Macro",
                        mac_uri,
                        mac_src,
                        mac_def.span,
                        mac_def.name.span,
                        "macro",
                        &mac_lc,
                    );
                    let ranges: Vec<JsonValue> = spans
                        .into_iter()
                        .map(|sp| span_to_lsp_range(m_src, sp))
                        .collect();
                    out.push(json_obj(vec![
                        ("to", to_item),
                        ("fromRanges", json_arr(ranges)),
                    ]));
                }
            }
        }
        "macro" => {
            let Some((_, mac_src, mac_def)) = macro_defs.get(&canon_name.to_ascii_lowercase())
            else {
                return out;
            };
            let params_lc: BTreeSet<String> = mac_def
                .params
                .iter()
                .map(|p| p.value.to_ascii_lowercase())
                .collect();
            let mut mac_spans: BTreeMap<String, Vec<Span>> = BTreeMap::new();
            for tok in tokenize(mac_src).tokens {
                if tok.span.start >= mac_def.span.start && tok.span.end <= mac_def.span.end {
                    if let TokenKind::MacroIdent(n) = tok.kind {
                        let lc = n.to_ascii_lowercase();
                        if lc != canon_name.to_ascii_lowercase()
                            && !params_lc.contains(&lc)
                            && macro_defs.contains_key(&lc)
                        {
                            mac_spans.entry(lc).or_default().push(tok.span);
                        }
                    }
                }
            }
            for (callee_lc, spans) in mac_spans {
                if let Some((callee_uri, callee_src, callee_def)) = macro_defs.get(&callee_lc) {
                    let to_item = call_hierarchy_item_json(
                        &callee_def.name.value,
                        12,
                        "Macro",
                        callee_uri,
                        callee_src,
                        callee_def.span,
                        callee_def.name.span,
                        "macro",
                        &callee_lc,
                    );
                    let ranges: Vec<JsonValue> = spans
                        .into_iter()
                        .map(|sp| span_to_lsp_range(mac_src, sp))
                        .collect();
                    out.push(json_obj(vec![
                        ("to", to_item),
                        ("fromRanges", json_arr(ranges)),
                    ]));
                }
            }
        }
        _ => {}
    }

    out
}

/// Resolve clickable `textDocument/documentLink` targets for model refs, `@macro` calls, and `SEED` paths.
#[must_use]
pub fn document_links(
    uri: &str,
    source: &str,
    workspace_root: Option<&Path>,
    open_docs: &BTreeMap<String, String>,
) -> Vec<JsonValue> {
    let parsed = parse_file(source);
    let root = resolve_project_root(uri, workspace_root);
    let files = collect_workspace_sql_files(uri, source, workspace_root, open_docs);
    let tokens = tokenize(source).tokens;

    let mut macro_uris: BTreeMap<String, String> = BTreeMap::new();
    for (f_uri, f_src) in &files {
        for item in parse_file(f_src).value {
            if let FileItem::Macro(def) = item {
                macro_uris.insert(def.name.value.to_ascii_lowercase(), f_uri.clone());
            }
        }
    }

    let project = root
        .as_deref()
        .and_then(|r| load_project_with_overrides(r, open_docs));
    let mut model_uris: BTreeMap<String, String> = BTreeMap::new();
    if let Some(ref proj) = project {
        for m in &proj.models {
            model_uris.insert(m.canonical_name.display_fqn(), path_to_uri(&m.path));
        }
    }
    let (def_ml, def_cat, def_sch) = project.as_ref().map_or((None, None, None), |p| {
        (
            p.config.default_metalake.as_deref(),
            p.config.default_catalog.as_deref(),
            p.config.default_schema.as_deref(),
        )
    });

    let mut seen: BTreeSet<(u32, u32)> = BTreeSet::new();
    let mut links = Vec::new();
    let mut header_name_spans: BTreeSet<(u32, u32)> = BTreeSet::new();

    // 1. Seed `path '...'` string literals
    for item in &parsed.value {
        if let FileItem::Model(m) = item {
            header_name_spans.insert((m.header.name.span.start, m.header.name.span.end));
            if matches!(m.header.kind, ModelKind::Seed) {
                if let Some((_, Expr::String(rel))) = m
                    .header
                    .raw_props
                    .iter()
                    .find(|(k, _)| k.value.eq_ignore_ascii_case("path"))
                {
                    if let Some(ref proj_root) = root {
                        let seed_path = proj_root.join(rel);
                        if seed_path.exists() {
                            for tok in &tokens {
                                if tok.span.start >= m.header.span.start
                                    && tok.span.end <= m.header.span.end
                                {
                                    if let TokenKind::StringLit(s) = &tok.kind {
                                        if s == rel && seen.insert((tok.span.start, tok.span.end)) {
                                            links.push(json_obj(vec![
                                                ("range", span_to_lsp_range(source, tok.span)),
                                                ("target", json_str(path_to_uri(&seed_path))),
                                                (
                                                    "tooltip",
                                                    json_str(format!("Open seed file `{rel}`")),
                                                ),
                                            ]));
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // 2. Upstream model table references
    for dep in extract_file_dependencies(&parsed.value) {
        if header_name_spans.contains(&(dep.span.start, dep.span.end)) {
            continue;
        }
        if let Some(canon) = CanonicalTableRef::resolve(&dep, def_ml, def_cat, def_sch) {
            let fqn = canon.display_fqn();
            if let Some(target_uri) = model_uris.get(&fqn) {
                if seen.insert((dep.span.start, dep.span.end)) {
                    links.push(json_obj(vec![
                        ("range", span_to_lsp_range(source, dep.span)),
                        ("target", json_str(target_uri)),
                        ("tooltip", json_str(format!("Open model `{fqn}`"))),
                    ]));
                }
            }
        }
    }

    // 3. Macro invocations `@name`
    for tok in &tokens {
        if let TokenKind::MacroIdent(name) = &tok.kind {
            if is_builtin_macro_name(name) {
                continue;
            }
            if let Some(target_uri) = macro_uris.get(&name.to_ascii_lowercase()) {
                if seen.insert((tok.span.start, tok.span.end)) {
                    links.push(json_obj(vec![
                        ("range", span_to_lsp_range(source, tok.span)),
                        ("target", json_str(target_uri)),
                        ("tooltip", json_str(format!("Open macro `@{name}`"))),
                    ]));
                }
            }
        }
    }

    links
}

fn find_cte_name_at_offset_in_query(query: &Query, offset: u32) -> Option<String> {
    let cte_names: BTreeSet<String> = query
        .with
        .iter()
        .map(|c| c.name.value.to_ascii_lowercase())
        .collect();
    if cte_names.is_empty() {
        return None;
    }

    for cte in &query.with {
        if cte.name.span.start <= offset && offset <= cte.name.span.end {
            return Some(cte.name.value.clone());
        }
        if let Some(found) = find_cte_name_at_offset_in_query(&cte.query, offset) {
            return Some(found);
        }
        let mut refs = Vec::new();
        collect_cte_refs_in_set_expr(&cte.query.body, &cte_names, &mut refs);
        for (name, span) in refs {
            if span.start <= offset && offset <= span.end {
                return Some(name);
            }
        }
    }

    let mut refs = Vec::new();
    collect_cte_refs_in_set_expr(&query.body, &cte_names, &mut refs);
    for (name, span) in refs {
        if span.start <= offset && offset <= span.end {
            return Some(name);
        }
    }
    None
}

fn collect_cte_refs_in_set_expr(
    body: &SetExpr,
    cte_names: &BTreeSet<String>,
    out: &mut Vec<(String, Span)>,
) {
    match body {
        SetExpr::Select(sel) => {
            for twj in &sel.from {
                collect_cte_refs_in_factor(&twj.relation, cte_names, out);
                for j in &twj.joins {
                    collect_cte_refs_in_factor(&j.relation, cte_names, out);
                    if let Some(karst_syntax::ast::JoinConstraint::On(e)) = &j.constraint {
                        collect_cte_refs_in_expr(e, cte_names, out);
                    }
                }
            }
            for item in &sel.projection {
                if let SelectItem::Expr { expr, .. } = item {
                    collect_cte_refs_in_expr(expr, cte_names, out);
                }
            }
            if let Some(w) = &sel.where_clause {
                collect_cte_refs_in_expr(w, cte_names, out);
            }
            if let Some(h) = &sel.having {
                collect_cte_refs_in_expr(h, cte_names, out);
            }
            if let Some(q) = &sel.qualify {
                collect_cte_refs_in_expr(q, cte_names, out);
            }
        }
        SetExpr::SetOp { left, right, .. } => {
            collect_cte_refs_in_set_expr(left, cte_names, out);
            collect_cte_refs_in_set_expr(right, cte_names, out);
        }
        SetExpr::Values(_) => {}
    }
}

fn collect_cte_refs_in_factor(
    factor: &TableFactor,
    cte_names: &BTreeSet<String>,
    out: &mut Vec<(String, Span)>,
) {
    match factor {
        TableFactor::Table { name, .. } => {
            if name.parts.len() == 1 {
                let id = &name.parts[0];
                if cte_names.contains(&id.value.to_ascii_lowercase()) {
                    out.push((id.value.clone(), id.span));
                }
            }
        }
        TableFactor::Derived { subquery, .. } => {
            for cte in &subquery.with {
                collect_cte_refs_in_set_expr(&cte.query.body, cte_names, out);
            }
            collect_cte_refs_in_set_expr(&subquery.body, cte_names, out);
        }
    }
}

fn collect_cte_refs_in_expr(
    expr: &Expr,
    cte_names: &BTreeSet<String>,
    out: &mut Vec<(String, Span)>,
) {
    match expr {
        Expr::UnaryOp { expr: inner, .. }
        | Expr::IsNull { expr: inner, .. }
        | Expr::Cast { expr: inner, .. }
        | Expr::Extract { expr: inner, .. }
        | Expr::Interval { value: inner, .. } => collect_cte_refs_in_expr(inner, cte_names, out),
        Expr::BinaryOp { left, right, .. } => {
            collect_cte_refs_in_expr(left, cte_names, out);
            collect_cte_refs_in_expr(right, cte_names, out);
        }
        Expr::InList {
            expr: inner, list, ..
        } => {
            collect_cte_refs_in_expr(inner, cte_names, out);
            for e in list {
                collect_cte_refs_in_expr(e, cte_names, out);
            }
        }
        Expr::InSubquery {
            expr: inner,
            subquery,
            ..
        } => {
            collect_cte_refs_in_expr(inner, cte_names, out);
            collect_cte_refs_in_set_expr(&subquery.body, cte_names, out);
        }
        Expr::Between {
            expr: inner,
            low,
            high,
            ..
        } => {
            collect_cte_refs_in_expr(inner, cte_names, out);
            collect_cte_refs_in_expr(low, cte_names, out);
            collect_cte_refs_in_expr(high, cte_names, out);
        }
        Expr::Case {
            operand,
            when_then,
            else_expr,
        } => {
            if let Some(op) = operand {
                collect_cte_refs_in_expr(op, cte_names, out);
            }
            for (w, t) in when_then {
                collect_cte_refs_in_expr(w, cte_names, out);
                collect_cte_refs_in_expr(t, cte_names, out);
            }
            if let Some(el) = else_expr {
                collect_cte_refs_in_expr(el, cte_names, out);
            }
        }
        Expr::Function { args, filter, .. } => {
            for a in args {
                collect_cte_refs_in_expr(a, cte_names, out);
            }
            if let Some(pred) = filter {
                collect_cte_refs_in_expr(pred, cte_names, out);
            }
        }
        Expr::Lambda { body, .. } => collect_cte_refs_in_expr(body, cte_names, out),
        Expr::Subscript { expr: inner, index } => {
            collect_cte_refs_in_expr(inner, cte_names, out);
            collect_cte_refs_in_expr(index, cte_names, out);
        }
        Expr::ArrayLit(items) => {
            for e in items {
                collect_cte_refs_in_expr(e, cte_names, out);
            }
        }
        Expr::Subquery(q) | Expr::Exists { subquery: q, .. } => {
            collect_cte_refs_in_set_expr(&q.body, cte_names, out);
        }
        Expr::Rollup(es) | Expr::Cube(es) => {
            for e in es {
                collect_cte_refs_in_expr(e, cte_names, out);
            }
        }
        Expr::GroupingSets(sets) => {
            for s in sets {
                for e in s {
                    collect_cte_refs_in_expr(e, cte_names, out);
                }
            }
        }
        Expr::Ident(_)
        | Expr::CompoundIdent(_)
        | Expr::Number(_)
        | Expr::String(_)
        | Expr::Bool(_)
        | Expr::Null
        | Expr::MacroVar(_)
        | Expr::MacroCall { .. }
        | Expr::Error(_) => {}
    }
}

fn collect_cte_spans_in_query(query: &Query, target_cte: &str, out: &mut Vec<Span>) {
    let mut single_set = BTreeSet::new();
    single_set.insert(target_cte.to_ascii_lowercase());

    for cte in &query.with {
        if cte.name.value.eq_ignore_ascii_case(target_cte) {
            out.push(cte.name.span);
        }
        if let Some(sub_target) = query
            .with
            .iter()
            .any(|c| c.name.value.eq_ignore_ascii_case(target_cte))
            .then_some(target_cte)
        {
            let _ = sub_target;
            let mut refs = Vec::new();
            collect_cte_refs_in_set_expr(&cte.query.body, &single_set, &mut refs);
            for (_, sp) in refs {
                out.push(sp);
            }
        }
        if cte.query.span.start <= cte.query.span.end {
            collect_cte_spans_in_query(&cte.query, target_cte, out);
        }
    }

    let mut refs = Vec::new();
    collect_cte_refs_in_set_expr(&query.body, &single_set, &mut refs);
    for (_, sp) in refs {
        out.push(sp);
    }
}

/// Compute `textDocument/linkedEditingRange` spans for macro parameters and local CTE names.
#[must_use]
pub fn linked_editing_ranges(source: &str, line: u32, character: u32) -> Option<JsonValue> {
    let offset = lsp_pos_to_offset(source, line, character) as u32;
    let parsed = parse_file(source);
    let tokens = tokenize(source).tokens;

    // 1. Macro parameter definitions & `@param` references inside the same `MACRO`
    for item in &parsed.value {
        if let FileItem::Macro(mac) = item {
            if offset < mac.span.start || offset > mac.span.end {
                continue;
            }
            let mut param_name: Option<String> = None;
            for p in &mac.params {
                if p.span.start <= offset && offset <= p.span.end {
                    param_name = Some(p.value.clone());
                    break;
                }
            }
            if param_name.is_none() {
                for tok in &tokens {
                    if tok.span.start >= mac.span.start
                        && tok.span.end <= mac.span.end
                        && tok.span.start <= offset
                        && offset <= tok.span.end
                    {
                        if let TokenKind::MacroIdent(n) = &tok.kind {
                            if mac.params.iter().any(|p| p.value.eq_ignore_ascii_case(n)) {
                                param_name = Some(n.clone());
                                break;
                            }
                        }
                    }
                }
            }
            if let Some(target) = param_name {
                let mut spans = Vec::new();
                for p in &mac.params {
                    if p.value.eq_ignore_ascii_case(&target) {
                        spans.push(p.span);
                    }
                }
                for tok in &tokens {
                    if tok.span.start >= mac.span.start && tok.span.end <= mac.span.end {
                        if let TokenKind::MacroIdent(n) = &tok.kind {
                            if n.eq_ignore_ascii_case(&target) {
                                spans.push(Span::new(tok.span.start + 1, tok.span.end));
                            }
                        }
                    }
                }
                spans.sort_by_key(|s| (s.start, s.end));
                spans.dedup();
                if spans.len() >= 2 {
                    let ranges = spans
                        .into_iter()
                        .map(|sp| span_to_lsp_range(source, sp))
                        .collect();
                    return Some(json_obj(vec![
                        ("ranges", json_arr(ranges)),
                        ("wordPattern", json_str("[A-Za-z_][A-Za-z0-9_]*")),
                    ]));
                }
            }
        }
    }

    // 2. Local CTE names within a single query
    let check_query = |q: &Query| -> Option<JsonValue> {
        let cte_name = find_cte_name_at_offset_in_query(q, offset)?;
        let mut spans = Vec::new();
        collect_cte_spans_in_query(q, &cte_name, &mut spans);
        spans.sort_by_key(|s| (s.start, s.end));
        spans.dedup();
        if spans.len() >= 2 {
            let ranges = spans
                .into_iter()
                .map(|sp| span_to_lsp_range(source, sp))
                .collect();
            Some(json_obj(vec![
                ("ranges", json_arr(ranges)),
                ("wordPattern", json_str("[A-Za-z_][A-Za-z0-9_]*")),
            ]))
        } else {
            None
        }
    };

    for item in &parsed.value {
        match item {
            FileItem::Model(m) => {
                if let Some(q) = &m.query {
                    if let Some(res) = check_query(q) {
                        return Some(res);
                    }
                }
            }
            FileItem::Audit(a) => {
                if let Some(res) = check_query(&a.query) {
                    return Some(res);
                }
            }
            FileItem::Statement(stmt) => match stmt {
                Statement::Query(q) => {
                    if let Some(res) = check_query(q) {
                        return Some(res);
                    }
                }
                Statement::CreateView(cv) => {
                    if let Some(res) = check_query(&cv.query) {
                        return Some(res);
                    }
                }
                Statement::CreateMaterializedView(cmv) => {
                    if let Some(res) = check_query(&cmv.query) {
                        return Some(res);
                    }
                }
                Statement::Insert(ins) => {
                    if let Some(res) = check_query(&ins.source) {
                        return Some(res);
                    }
                }
                _ => {}
            },
            FileItem::Macro(_) | FileItem::Error(_) => {}
        }
    }

    None
}

fn hover_markdown(md: &str) -> JsonValue {
    json_obj(vec![(
        "contents",
        json_obj(vec![
            ("kind", json_str("markdown")),
            ("value", json_str(md)),
        ]),
    )])
}

fn location_json(uri: &str, source: &str, span: karst_syntax::Span) -> JsonValue {
    json_obj(vec![
        ("uri", json_str(uri)),
        ("range", span_to_lsp_range(source, span)),
    ])
}

fn completion_item(
    label: &str,
    kind: i64,
    detail: Option<&str>,
    documentation: Option<&str>,
) -> JsonValue {
    let mut entries = vec![("label", json_str(label)), ("kind", json_int(kind))];
    if let Some(d) = detail {
        entries.push(("detail", json_str(d)));
    }
    if let Some(doc) = documentation {
        entries.push(("documentation", json_str(doc)));
    }
    json_obj(entries)
}

fn format_macro_signature(def: &MacroDef) -> String {
    let params: Vec<&str> = def.params.iter().map(|p| p.value.as_str()).collect();
    format!(
        "```sql\nMACRO {}({})\n```",
        def.name.value,
        params.join(", ")
    )
}

fn find_local_macro(source: &str, macro_name: &str) -> Option<MacroDef> {
    for item in parse_file(source).value {
        if let FileItem::Macro(def) = item {
            if def.name.value.eq_ignore_ascii_case(macro_name) {
                return Some(*def);
            }
        }
    }
    None
}

fn search_macro_in_dir(dir: &Path, macro_name: &str) -> Option<JsonValue> {
    let Ok(entries) = fs::read_dir(dir) else {
        return None;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for path in paths {
        if path.is_dir() {
            if let Some(loc) = search_macro_in_dir(&path, macro_name) {
                return Some(loc);
            }
        } else if path.extension().is_some_and(|e| e == "sql") {
            if let Ok(src) = fs::read_to_string(&path) {
                if let Some(def) = find_local_macro(&src, macro_name) {
                    let uri = path_to_uri(&path);
                    return Some(location_json(&uri, &src, def.name.span));
                }
            }
        }
    }
    None
}

fn match_project_model<'a>(project: &'a LoadedProject, token: &str) -> Option<&'a LoadedModel> {
    let needle = token.to_ascii_lowercase();
    let expanded_needle =
        interpolate_template_vars(token, &project.effective_vars).to_ascii_lowercase();
    for m in &project.models {
        let fqn = m.canonical_name.display_fqn().to_ascii_lowercase();
        let declared = m.def.header.name.display_name().to_ascii_lowercase();
        if fqn == needle
            || declared == needle
            || fqn.ends_with(&format!(".{needle}"))
            || fqn == expanded_needle
            || declared == expanded_needle
            || fqn.ends_with(&format!(".{expanded_needle}"))
        {
            return Some(m);
        }
    }
    None
}

fn match_catalog_table<'a>(
    project: &'a LoadedProject,
    token: &str,
) -> Option<&'a karst_semantics::TableMeta> {
    let needle = interpolate_template_vars(token, &project.effective_vars).to_ascii_lowercase();
    for (tbl_ref, meta) in &project.catalog.tables {
        let fqn = tbl_ref.display_fqn().to_ascii_lowercase();
        if fqn == needle || fqn.ends_with(&format!(".{needle}")) {
            return Some(meta);
        }
    }
    None
}

fn extract_template_var_at(source: &str, line: u32, character: u32) -> Option<String> {
    let bytes = source.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    let pos = lsp_pos_to_offset(source, line, character).min(bytes.len());
    let mut dollar_idx = pos;
    while dollar_idx > 0 {
        let prev = bytes[dollar_idx - 1];
        if prev.is_ascii_whitespace() || prev == b'}' {
            break;
        }
        if prev == b'$' && bytes.get(dollar_idx) == Some(&b'{') {
            dollar_idx -= 1;
            let key_start = dollar_idx + 2;
            let mut close_idx = key_start;
            while close_idx < bytes.len() {
                let c = bytes[close_idx];
                if c == b'}' {
                    if close_idx > key_start && pos <= close_idx {
                        let key = &source[key_start..close_idx];
                        let mut chars = key.bytes();
                        if chars
                            .next()
                            .is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
                            && chars.all(|b| b.is_ascii_alphanumeric() || b == b'_')
                        {
                            return Some(key.to_string());
                        }
                    }
                    return None;
                }
                if !(c.is_ascii_alphanumeric() || c == b'_') {
                    return None;
                }
                close_idx += 1;
            }
            return None;
        }
        dollar_idx -= 1;
    }
    None
}

fn is_token_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'.' || b == b'$' || b == b'{' || b == b'}'
}

fn extract_word_at(source: &str, line: u32, character: u32) -> String {
    let bytes = source.as_bytes();
    if bytes.is_empty() {
        return String::new();
    }
    let mut pos = lsp_pos_to_offset(source, line, character).min(bytes.len());
    if pos == bytes.len() || (!is_token_char(bytes[pos]) && bytes[pos] != b'@') {
        if pos > 0 && (is_token_char(bytes[pos - 1]) || bytes[pos - 1] == b'@') {
            pos -= 1;
        } else {
            return String::new();
        }
    }

    let mut start = pos;
    while start > 0 && is_token_char(bytes[start - 1]) {
        start -= 1;
    }
    if start > 0 && bytes[start - 1] == b'@' {
        start -= 1;
    }

    let mut end = pos;
    if bytes.get(start) == Some(&b'@') && end == start {
        end += 1;
    }
    while end < bytes.len() && is_token_char(bytes[end]) {
        end += 1;
    }

    source[start..end].trim_matches('.').to_string()
}

fn token_prefix_before_cursor(source: &str, line: u32, character: u32) -> String {
    let bytes = source.as_bytes();
    let end = lsp_pos_to_offset(source, line, character).min(bytes.len());
    let mut start = end;
    while start > 0 && is_token_char(bytes[start - 1]) {
        start -= 1;
    }
    if start > 0 && bytes[start - 1] == b'@' {
        start -= 1;
    }
    source[start..end].to_string()
}
