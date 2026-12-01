//! Project loader walking `karst.toml`, `macros/`, `models/`, and `audits/`.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use karst_semantics::{CanonicalTableRef, CatalogSnapshot};
use karst_syntax::ast::{AuditDef, FileItem, ModelDef};
use karst_syntax::{parse_file, Severity};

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
}

/// Load a `karst` project directory into parsed models, macros, and audits.
pub fn load_project(root: &Path) -> Result<LoadedProject, Vec<String>> {
    let mut errors = Vec::new();

    let toml_path = root.join("karst.toml");
    let config = if toml_path.exists() {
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

    let catalog_path = root.join("catalog.toml");
    let catalog = if catalog_path.exists() {
        match fs::read_to_string(&catalog_path) {
            Ok(raw) => match parse_catalog_toml(&raw) {
                Ok(c) => c,
                Err(err) => {
                    errors.push(err);
                    CatalogSnapshot::default()
                }
            },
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
    let model_files = collect_sql_files(&root.join(&config.models_dir), &mut errors);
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
        ingest_file_source(
            &path,
            &source,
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
    ingest_file_source(
        Path::new(virtual_path),
        sql,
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
