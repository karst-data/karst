//! Project loader walking `karst.toml`, `macros/`, `models/`, and `audits/`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use karst_semantics::{CanonicalTableRef, CatalogSnapshot};
use karst_syntax::ast::{AuditDef, FileItem, ModelDef};
use karst_syntax::{interpolate_template_vars, parse_file, Severity};

use crate::catalog_file::parse_catalog_toml;
use crate::config::{parse_karst_toml, ProjectConfig};
use crate::macros::MacroRegistry;

#[derive(Debug, Clone)]
pub struct LoadedModel {
    pub path: PathBuf,
    pub canonical_name: CanonicalTableRef,
    pub def: ModelDef,
    pub source: String,
}

#[derive(Debug, Clone)]
pub struct LoadedProject {
    pub root: PathBuf,
    pub config: ProjectConfig,
    pub catalog: CatalogSnapshot,
    pub macros: MacroRegistry,
    pub models: Vec<LoadedModel>,
    pub audits: Vec<AuditDef>,
    pub effective_vars: BTreeMap<String, String>,
}

/// Load a `karst` project directory using default environment variables from `karst.toml`.
pub fn load_project(root: &Path) -> Result<LoadedProject, Vec<String>> {
    load_project_with_vars(root, None, &BTreeMap::new())
}

/// Load a `karst` project directory, merging `[vars]`, `[environments.<env>.vars]`, and CLI
/// `--var` overrides across config defaults, `catalog.toml`, macros, models, and audits.
pub fn load_project_with_vars(
    root: &Path,
    env_override: Option<&str>,
    cli_vars: &BTreeMap<String, String>,
) -> Result<LoadedProject, Vec<String>> {
    load_project_with_options(root, env_override, cli_vars, &BTreeSet::new())
}

/// Load a `karst` project directory while optionally withholding `preserve_vars` keys from
/// `${VAR}` template substitution (for stateless multi-tenant bundle compilation).
pub fn load_project_with_options(
    root: &Path,
    env_override: Option<&str>,
    cli_vars: &BTreeMap<String, String>,
    preserve_vars: &BTreeSet<String>,
) -> Result<LoadedProject, Vec<String>> {
    load_project_internal(root, env_override, cli_vars, preserve_vars, false)
}

/// Load a `karst` project directory where explicit CLI `--var` entries take precedence over
/// `bundle.preserve_vars` (used by `catalog-push` to render `tenant_${TENANT_SLUG}` templates
/// such as `--var TENANT_SLUG=template`).
pub fn load_project_with_cli_var_precedence(
    root: &Path,
    env_override: Option<&str>,
    cli_vars: &BTreeMap<String, String>,
) -> Result<LoadedProject, Vec<String>> {
    load_project_internal(root, env_override, cli_vars, &BTreeSet::new(), true)
}

fn load_project_internal(
    root: &Path,
    env_override: Option<&str>,
    cli_vars: &BTreeMap<String, String>,
    preserve_vars: &BTreeSet<String>,
    cli_overrides_preserve_vars: bool,
) -> Result<LoadedProject, Vec<String>> {
    let mut errors = Vec::new();

    let toml_path = root.join("karst.toml");
    let mut config = if toml_path.exists() {
        match fs::read_to_string(&toml_path) {
            Ok(raw) => match parse_karst_toml(&raw) {
                Ok(c) => c,
                Err(err) => {
                    errors.push(err);
                    return Err(errors);
                }
            },
            Err(err) => {
                errors.push(format!("failed to read `{}`: {err}", toml_path.display()));
                return Err(errors);
            }
        }
    } else {
        ProjectConfig::default()
    };

    let env_name = env_override.unwrap_or(&config.default_env).to_string();
    let mut effective_vars = config.effective_vars(&env_name, cli_vars);
    for key in preserve_vars {
        if !(cli_overrides_preserve_vars && cli_vars.contains_key(key)) {
            effective_vars.remove(key);
        }
    }
    for key in &config.bundle.preserve_vars {
        if !(cli_overrides_preserve_vars && cli_vars.contains_key(key)) {
            effective_vars.remove(key);
        }
    }
    if !effective_vars.is_empty() {
        config.default_metalake = config
            .default_metalake
            .as_deref()
            .map(|s| interpolate_template_vars(s, &effective_vars));
        config.default_catalog = config
            .default_catalog
            .as_deref()
            .map(|s| interpolate_template_vars(s, &effective_vars));
        config.default_schema = config
            .default_schema
            .as_deref()
            .map(|s| interpolate_template_vars(s, &effective_vars));
    }

    let catalog_path = root.join("catalog.toml");
    let catalog = if catalog_path.exists() {
        match fs::read_to_string(&catalog_path) {
            Ok(raw) => {
                let interpolated = interpolate_template_vars(&raw, &effective_vars);
                match parse_catalog_toml(&interpolated) {
                    Ok(c) => c,
                    Err(err) => {
                        errors.push(err);
                        CatalogSnapshot::default()
                    }
                }
            }
            Err(err) => {
                errors.push(format!(
                    "failed to read `{}`: {err}",
                    catalog_path.display()
                ));
                CatalogSnapshot::default()
            }
        }
    } else {
        CatalogSnapshot::default()
    };

    let mut macros = MacroRegistry::default();
    let mut models = Vec::new();
    let mut audits = Vec::new();
    let mut seen_models = BTreeSet::new();

    let macro_files = collect_sql_files(&root.join(&config.macros_dir), &mut errors);
    let models_subdir = root.join(&config.models_dir);
    let model_files = if models_subdir.exists() {
        collect_sql_files(&models_subdir, &mut errors)
    } else if !toml_path.exists() {
        collect_sql_files(root, &mut errors)
    } else {
        Vec::new()
    };
    let audit_files = collect_sql_files(&root.join(&config.audits_dir), &mut errors);

    for path in macro_files
        .into_iter()
        .chain(model_files)
        .chain(audit_files)
    {
        let Ok(source) = fs::read_to_string(&path) else {
            errors.push(format!("failed to read `{}`", path.display()));
            continue;
        };
        let rendered = interpolate_template_vars(&source, &effective_vars);
        ingest_file_source(
            &path,
            &rendered,
            &config,
            &mut macros,
            &mut models,
            &mut audits,
            &mut seen_models,
            &mut errors,
        );
    }

    if errors.is_empty() {
        Ok(LoadedProject {
            root: root.to_path_buf(),
            config,
            catalog,
            macros,
            models,
            audits,
            effective_vars,
        })
    } else {
        Err(errors)
    }
}

/// Parse and inject a generated virtual model/macro/audit snippet (e.g. from WASM `generate_models`)
/// into an already-loaded project.
pub fn inject_virtual_model(
    project: &mut LoadedProject,
    virtual_path: &str,
    sql: &str,
) -> Result<(), Vec<String>> {
    let mut seen_models: BTreeSet<CanonicalTableRef> = project
        .models
        .iter()
        .map(|m| m.canonical_name.clone())
        .collect();
    let mut errors = Vec::new();
    let rendered = interpolate_template_vars(sql, &project.effective_vars);
    ingest_file_source(
        Path::new(virtual_path),
        &rendered,
        &project.config,
        &mut project.macros,
        &mut project.models,
        &mut project.audits,
        &mut seen_models,
        &mut errors,
    );
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

#[allow(clippy::too_many_arguments)]
fn ingest_file_source(
    path: &Path,
    source: &str,
    config: &ProjectConfig,
    macros: &mut MacroRegistry,
    models: &mut Vec<LoadedModel>,
    audits: &mut Vec<AuditDef>,
    seen_models: &mut BTreeSet<CanonicalTableRef>,
    errors: &mut Vec<String>,
) {
    let parsed = parse_file(source);
    let display_path = path.display().to_string();
    for diag in &parsed.diagnostics {
        if diag.severity == Severity::Error {
            errors.push(diag.render(&display_path, source));
        }
    }

    for item in parsed.value {
        match item {
            FileItem::Macro(m) => {
                if let Err(err) = macros.insert(*m) {
                    errors.push(format!("{display_path}: {err}"));
                }
            }
            FileItem::Audit(a) => audits.push(*a),
            FileItem::Model(m) => {
                let Some(canonical_name) = CanonicalTableRef::resolve(
                    &m.header.name,
                    config.default_metalake.as_deref(),
                    config.default_catalog.as_deref(),
                    config.default_schema.as_deref(),
                ) else {
                    errors.push(format!(
                        "{display_path}: invalid model name `{}`",
                        m.header.name.display_name()
                    ));
                    continue;
                };
                if !seen_models.insert(canonical_name.clone()) {
                    errors.push(format!(
                        "{display_path}: duplicate model `{}`",
                        canonical_name.display_fqn()
                    ));
                    continue;
                }
                models.push(LoadedModel {
                    path: path.to_path_buf(),
                    canonical_name,
                    def: *m,
                    source: source.to_string(),
                });
            }
            FileItem::Statement(_) | FileItem::Error(_) => {}
        }
    }
}

fn collect_sql_files(dir: &Path, errors: &mut Vec<String>) -> Vec<PathBuf> {
    if !dir.exists() {
        return Vec::new();
    }
    let mut out = Vec::new();
    collect_recursive(dir, &mut out, errors);
    out.sort();
    out
}

fn collect_recursive(dir: &Path, out: &mut Vec<PathBuf>, errors: &mut Vec<String>) {
    let entries = match fs::read_dir(dir) {
        Ok(e) => e,
        Err(err) => {
            errors.push(format!(
                "failed to read directory `{}`: {err}",
                dir.display()
            ));
            return;
        }
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_recursive(&path, out, errors);
        } else if path.extension().is_some_and(|e| e == "sql") {
            out.push(path);
        }
    }
}
