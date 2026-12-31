use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;
use std::process;

use karst_adapter_doris::{
    sync_catalog_from_ddl_dirs_with_options, sync_migrations_root, DdlCatalogSyncOptions,
};
use karst_core::{
    check_contract, compile_bundle, load_project_with_options, load_upstream_manifest_file,
    parse_contract_lock_json, parse_retired_toml, write_bundle_to_dir, BundleCompileOptions,
    CompiledBundle, ContractLock, MigrationProvenance, RetiredObject,
};
use karst_dialects::{FilterClausePass, RewritePass};
use karst_semantics::CatalogSnapshot;

use crate::common::*;

struct BundleBuildInputs {
    env_override: Option<String>,
    vars: BTreeMap<String, String>,
    preserve_vars: BTreeSet<String>,
    migrations_roots: Vec<String>,
    ddl_dirs: Vec<String>,
    upstream_manifests: Vec<String>,
    iceberg_catalogs: BTreeSet<String>,
    selectors: Vec<String>,
    bundle_name: Option<String>,
    tier: Option<String>,
    plane: Option<String>,
    api_version: Option<String>,
    retired_path: Option<String>,
}

impl BundleBuildInputs {
    fn try_consume(&mut self, flag: &str, slice: &[String]) -> Option<usize> {
        let next_val = || {
            slice.get(1).cloned().unwrap_or_else(|| {
                eprintln!("error: `{flag}` requires a value");
                process::exit(2);
            })
        };
        match flag {
            "--env" => {
                self.env_override = Some(next_val());
                Some(2)
            }
            "--var" => {
                parse_var_arg(&next_val(), &mut self.vars);
                Some(2)
            }
            "--preserve-vars" => {
                for v in next_val()
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    self.preserve_vars.insert(v.to_string());
                }
                Some(2)
            }
            "--migrations-root" => {
                self.migrations_roots.push(next_val());
                Some(2)
            }
            "--ddl-dir" => {
                self.ddl_dirs.push(next_val());
                Some(2)
            }
            "--upstream-manifest" => {
                self.upstream_manifests.push(next_val());
                Some(2)
            }
            "--iceberg-catalog" => {
                self.iceberg_catalogs
                    .insert(next_val().to_ascii_lowercase());
                Some(2)
            }
            "--select" => {
                self.selectors.push(next_val());
                Some(2)
            }
            "--bundle-name" => {
                self.bundle_name = Some(next_val());
                Some(2)
            }
            "--tier" => {
                self.tier = Some(next_val());
                Some(2)
            }
            "--plane" => {
                self.plane = Some(next_val());
                Some(2)
            }
            "--api-version" => {
                self.api_version = Some(next_val());
                Some(2)
            }
            "--retired" => {
                self.retired_path = Some(next_val());
                Some(2)
            }
            _ => None,
        }
    }
}

fn compile_from_inputs(root: &Path, inputs: &BundleBuildInputs) -> CompiledBundle {
    let project = load_project_with_options(
        root,
        inputs.env_override.as_deref(),
        &inputs.vars,
        &inputs.preserve_vars,
    )
    .unwrap_or_else(|errs| {
        for e in errs {
            eprintln!("{e}");
        }
        process::exit(1);
    });

    let mut all_preserve = inputs.preserve_vars.clone();
    for v in &project.config.bundle.preserve_vars {
        all_preserve.insert(v.clone());
    }

    let mut ddl_vars = project.effective_vars.clone();
    for k in &all_preserve {
        ddl_vars.remove(k);
    }

    let ddl_opts = DdlCatalogSyncOptions {
        default_metalake: project.config.default_metalake.clone(),
        default_catalog: project
            .config
            .default_catalog
            .clone()
            .or_else(|| Some("internal".to_string())),
        default_schema: project.config.default_schema.clone(),
        iceberg_catalogs: inputs.iceberg_catalogs.clone(),
    };

    let mut extra_catalog = CatalogSnapshot::default();
    let mut provenance = MigrationProvenance::default();
    let mut has_provenance = false;

    for mroot in &inputs.migrations_roots {
        let (snap, prov) = sync_migrations_root(Path::new(mroot), &ddl_vars, &ddl_opts)
            .unwrap_or_else(|errs| {
                for e in errs {
                    eprintln!("migrations-root error: {e}");
                }
                process::exit(1);
            });
        extra_catalog.tables.extend(snap.tables);
        provenance.tables.extend(prov.tables);
        has_provenance = true;
    }

    if !inputs.ddl_dirs.is_empty() {
        let path_refs: Vec<&Path> = inputs.ddl_dirs.iter().map(Path::new).collect();
        let snap = sync_catalog_from_ddl_dirs_with_options(&path_refs, &ddl_vars, &ddl_opts)
            .unwrap_or_else(|errs| {
                for e in errs {
                    eprintln!("ddl catalog error: {e}");
                }
                process::exit(1);
            });
        extra_catalog.tables.extend(snap.tables);
    }

    let mut manifest_paths: Vec<std::path::PathBuf> = project
        .config
        .bundle
        .upstream_manifests
        .iter()
        .map(|p| {
            let pb = Path::new(p);
            if pb.is_absolute() {
                pb.to_path_buf()
            } else {
                root.join(pb)
            }
        })
        .collect();
    for p in &inputs.upstream_manifests {
        manifest_paths.push(std::path::PathBuf::from(p));
    }
    for mpath in &manifest_paths {
        let imp = load_upstream_manifest_file(mpath).unwrap_or_else(|e| {
            eprintln!("upstream manifest error: {e}");
            process::exit(1);
        });
        extra_catalog.tables.extend(imp.catalog.tables);
        if !imp.provenance.transitive_chains.is_empty() {
            provenance
                .transitive_chains
                .extend(imp.provenance.transitive_chains);
            has_provenance = true;
        }
    }

    let retired: Vec<RetiredObject> = if let Some(rpath) = &inputs.retired_path {
        let raw = fs::read_to_string(rpath).unwrap_or_else(|e| {
            eprintln!("error reading `{rpath}`: {e}");
            process::exit(1);
        });
        parse_retired_toml(&raw).unwrap_or_else(|e| {
            eprintln!("error parsing `{rpath}`: {e}");
            process::exit(1);
        })
    } else {
        let default_retired = root.join("retired.toml");
        if default_retired.exists() {
            let raw = fs::read_to_string(&default_retired).unwrap_or_else(|e| {
                eprintln!("error reading `{}`: {e}", default_retired.display());
                process::exit(1);
            });
            parse_retired_toml(&raw).unwrap_or_else(|e| {
                eprintln!("error parsing `{}`: {e}", default_retired.display());
                process::exit(1);
            })
        } else {
            Vec::new()
        }
    };

    let filter_pass = FilterClausePass;
    let rewriter = |q: &mut karst_syntax::ast::Query| {
        let mut notes = Vec::new();
        let mut warnings = Vec::new();
        filter_pass.rewrite_query(q, &mut notes, &mut warnings);
    };

    let opts = BundleCompileOptions {
        bundle_name: inputs.bundle_name.clone(),
        tier: inputs.tier.clone(),
        plane: inputs.plane.clone(),
        api_version: inputs.api_version.clone(),
        preserve_vars: all_preserve,
        selectors: inputs.selectors.clone(),
        retired,
        karst_version: env!("CARGO_PKG_VERSION").to_string(),
        query_rewriter: Some(&rewriter),
    };

    compile_bundle(
        &project,
        (!extra_catalog.tables.is_empty()).then_some(&extra_catalog),
        has_provenance.then_some(&provenance),
        &opts,
    )
    .unwrap_or_else(|errs| {
        for e in errs {
            eprintln!("compile error: {e}");
        }
        process::exit(1);
    })
}

pub(crate) fn cmd_compile(root: &Path, flags: &[String]) {
    let mut bundle_mode = false;
    let mut out_dir: Option<String> = None;
    let mut json_output = false;
    let mut inputs = BundleBuildInputs {
        env_override: None,
        vars: BTreeMap::new(),
        preserve_vars: BTreeSet::new(),
        migrations_roots: Vec::new(),
        ddl_dirs: Vec::new(),
        upstream_manifests: Vec::new(),
        iceberg_catalogs: BTreeSet::new(),
        selectors: Vec::new(),
        bundle_name: None,
        tier: None,
        plane: None,
        api_version: None,
        retired_path: None,
    };

    let mut i = 0;
    while i < flags.len() {
        let flag = flags[i].as_str();
        if let Some(consumed) = inputs.try_consume(flag, &flags[i..]) {
            i += consumed;
            continue;
        }
        match flag {
            "--bundle" => {
                bundle_mode = true;
                i += 1;
            }
            "--out" => {
                let Some(v) = flags.get(i + 1) else {
                    eprintln!("error: `--out` requires a directory path");
                    process::exit(2);
                };
                out_dir = Some(v.clone());
                i += 2;
            }
            "--json" => {
                json_output = true;
                i += 1;
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }

    if !bundle_mode && out_dir.is_none() {
        bundle_mode = true;
    }
    let _ = bundle_mode;

    let compiled = compile_from_inputs(root, &inputs);

    if let Some(dir) = &out_dir {
        if let Err(e) = write_bundle_to_dir(&compiled, Path::new(dir)) {
            eprintln!("error: {e}");
            process::exit(1);
        }
    }

    if json_output || out_dir.is_none() {
        println!("{}", compiled.manifest.to_pretty_json());
    } else if let Some(dir) = &out_dir {
        println!(
            "Compiled bundle `{}` ({} object(s), {} chain requirement(s), digest={}) -> {dir}",
            compiled.manifest.bundle,
            compiled.manifest.objects.len(),
            compiled.manifest.requires_chains.len(),
            compiled.manifest.digest
        );
    }
}

pub(crate) fn cmd_contract(args: &[String]) {
    let Some(action) = args.first().map(String::as_str) else {
        eprintln!("error: `contract` requires `check` or `snapshot`");
        process::exit(2);
    };
    let Some(target_str) = args.get(1) else {
        eprintln!("error: `contract {action}` requires `<project_dir|manifest.json>`");
        process::exit(2);
    };
    let target = Path::new(target_str);
    let flags = &args[2..];

    let mut baseline_path: Option<String> = None;
    let mut out_path: Option<String> = None;
    let mut tier_filter: Option<String> = None;
    let mut strict = false;
    let mut json_output = false;
    let mut inputs = BundleBuildInputs {
        env_override: None,
        vars: BTreeMap::new(),
        preserve_vars: BTreeSet::new(),
        migrations_roots: Vec::new(),
        ddl_dirs: Vec::new(),
        upstream_manifests: Vec::new(),
        iceberg_catalogs: BTreeSet::new(),
        selectors: Vec::new(),
        bundle_name: None,
        tier: None,
        plane: None,
        api_version: None,
        retired_path: None,
    };

    let mut i = 0;
    while i < flags.len() {
        let flag = flags[i].as_str();
        if let Some(consumed) = inputs.try_consume(flag, &flags[i..]) {
            i += consumed;
            continue;
        }
        match flag {
            "--baseline" => {
                let Some(v) = flags.get(i + 1) else {
                    eprintln!("error: `--baseline` requires a file path");
                    process::exit(2);
                };
                baseline_path = Some(v.clone());
                i += 2;
            }
            "--out" => {
                let Some(v) = flags.get(i + 1) else {
                    eprintln!("error: `--out` requires a file path");
                    process::exit(2);
                };
                out_path = Some(v.clone());
                i += 2;
            }
            "--strict" => {
                strict = true;
                i += 1;
            }
            "--json" => {
                json_output = true;
                i += 1;
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }

    if action == "check" {
        tier_filter = inputs.tier.clone();
    }

    let current_lock = load_contract_lock_from_target(target, &inputs);

    match action {
        "snapshot" => {
            let mut rendered = current_lock.to_pretty_json();
            rendered.push('\n');
            if let Some(path) = out_path {
                if let Some(parent) = Path::new(&path)
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                {
                    let _ = fs::create_dir_all(parent);
                }
                if let Err(e) = fs::write(&path, rendered) {
                    eprintln!("error writing `{path}`: {e}");
                    process::exit(1);
                }
                println!(
                    "Wrote contract lock ({} object(s)) -> {path}",
                    current_lock.objects.len()
                );
            } else {
                print!("{rendered}");
            }
        }
        "check" => {
            let Some(base_path) = baseline_path else {
                eprintln!("error: `contract check` requires `--baseline <lock.json>`");
                process::exit(2);
            };
            let raw = fs::read_to_string(&base_path).unwrap_or_else(|e| {
                eprintln!("error reading baseline `{base_path}`: {e}");
                process::exit(1);
            });
            let baseline = parse_contract_lock_json(&raw).unwrap_or_else(|e| {
                eprintln!("error parsing baseline `{base_path}`: {e}");
                process::exit(1);
            });

            let report = check_contract(&baseline, &current_lock, tier_filter.as_deref(), strict);
            if json_output {
                println!("{}", report.to_pretty_json());
            } else {
                let status = if report.passed { "PASSED" } else { "FAILED" };
                println!(
                    "Contract Check {status}: checked {} object(s) (violations={}, warnings={}, notices={})",
                    report.checked_objects,
                    report.violations.len(),
                    report.warnings.len(),
                    report.notices.len()
                );
                for v in &report.violations {
                    println!(
                        "  [ERROR] {} ({}, contract={}): {}",
                        v.object,
                        v.kind.as_str(),
                        v.contract,
                        v.message
                    );
                }
                for w in &report.warnings {
                    println!(
                        "  [WARN]  {} ({}, contract={}): {}",
                        w.object,
                        w.kind.as_str(),
                        w.contract,
                        w.message
                    );
                }
                for n in &report.notices {
                    println!("  [INFO]  {}: {}", n.object, n.message);
                }
            }
            if !report.passed {
                process::exit(1);
            }
        }
        other => {
            eprintln!("error: unknown `contract` subcommand `{other}` (expected check|snapshot)");
            process::exit(2);
        }
    }
}

fn load_contract_lock_from_target(target: &Path, inputs: &BundleBuildInputs) -> ContractLock {
    if target.is_file() {
        let raw = fs::read_to_string(target).unwrap_or_else(|e| {
            eprintln!("error reading `{}`: {e}", target.display());
            process::exit(1);
        });
        return parse_contract_lock_json(&raw).unwrap_or_else(|e| {
            eprintln!("error parsing `{}`: {e}", target.display());
            process::exit(1);
        });
    }
    let manifest_in_dir = target.join("manifest.json");
    if target.is_dir() && manifest_in_dir.exists() && !target.join("karst.toml").exists() {
        let raw = fs::read_to_string(&manifest_in_dir).unwrap_or_else(|e| {
            eprintln!("error reading `{}`: {e}", manifest_in_dir.display());
            process::exit(1);
        });
        return parse_contract_lock_json(&raw).unwrap_or_else(|e| {
            eprintln!("error parsing `{}`: {e}", manifest_in_dir.display());
            process::exit(1);
        });
    }
    let compiled = compile_from_inputs(target, inputs);
    ContractLock::from_bundle(&compiled)
}
