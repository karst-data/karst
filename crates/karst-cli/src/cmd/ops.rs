use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write as _};
use std::path::Path;
use std::process;
use std::time::{SystemTime, UNIX_EPOCH};

use karst_adapter_doris::{
    detect_doris_drift, detect_doris_drift_from_ddl, stream_load,
    sync_catalog_from_ddl_dirs_with_options, sync_doris_schema, sync_migrations_root,
    DdlCatalogSyncOptions, DriftStatus, StreamLoadConfig, StreamLoadFormat, TlsConfig, TlsMode,
};
use karst_catalog_gravitino::{
    plan_table_metadata_push_with_options, GravitinoClient, HttpAuth, JsonValue, PlanPushOptions,
    PushOptions, PushSummary, TableMetadataPushPlan,
};
use karst_core::{
    build_dag, build_dry_run_plan, build_dry_run_plan_with_options, build_project_lineage,
    diff_catalog_snapshots_with_ignore, diff_table_against_contract, expand_query,
    load_project_with_cli_var_precedence, load_project_with_vars, load_upstream_manifest_file,
    parse_catalog_toml, parse_core_json, render_catalog_toml, sync_catalog_from_atlas_hcl_dirs,
    sync_catalog_from_proto_dirs, AtlasHclSyncOptions, ContractDriftReport, ExternalMacroEvaluator,
    MacroContext, PlanOptions, ProtoCatalogSyncOptions,
};
use karst_exec::{
    cancel_temporal_step, cancel_temporal_step_by_tag, execute_temporal_step,
    extract_temporal_step_requests, format_connected_event, populate_state_plan_options,
    query_attribution_comment, TemporalStepRequest,
};
use karst_semantics::{
    CanonicalTableRef, CatalogSnapshot, ColumnMeta, DataType, StorageKind, TableMeta,
};
use karst_state::open_state_store;
use karst_syntax::ast::{ModelKind, StorageSpec};

use crate::common::*;

pub(crate) fn cmd_catalog_sync(flags: &[String]) {
    let mut gravitino_url: Option<String> = None;
    let mut ddl_dirs: Vec<String> = Vec::new();
    let mut atlas_hcl_dirs: Vec<String> = Vec::new();
    let mut proto_dirs: Vec<String> = Vec::new();
    let mut vars: BTreeMap<String, String> = BTreeMap::new();
    let mut metalake: Option<String> = None;
    let mut catalog: Option<String> = None;
    let mut schema: Option<String> = None;
    let mut iceberg_url: Option<String> = None;
    let mut iceberg_prefix: Option<String> = None;
    let mut iceberg_catalogs: BTreeSet<String> = BTreeSet::new();
    let mut jdbc_catalog: Option<String> = None;
    let mut user: Option<String> = None;
    let mut token: Option<String> = None;
    let mut tls_mode = TlsMode::Disable;
    let mut ca_cert: Option<String> = None;
    let mut oauth_token_url: Option<String> = None;
    let mut oauth_client_id: Option<String> = None;
    let mut oauth_client_secret: Option<String> = None;
    let mut oauth_scope: Option<String> = None;
    let mut out_path: Option<String> = None;
    let mut doris = DorisCliOpts::default();

    let mut i = 0;
    while i < flags.len() {
        let flag = flags[i].as_str();
        if let Some(consumed) = doris.try_consume(flag, &flags[i..]) {
            i += consumed;
            continue;
        }
        let next_val = || {
            flags.get(i + 1).cloned().unwrap_or_else(|| {
                eprintln!("error: `{flag}` requires a value");
                process::exit(2);
            })
        };
        match flag {
            "--gravitino" => {
                gravitino_url = Some(next_val());
                i += 2;
            }
            "--ddl-dir" => {
                ddl_dirs.push(next_val());
                i += 2;
            }
            "--atlas-hcl-dir" => {
                atlas_hcl_dirs.push(next_val());
                i += 2;
            }
            "--proto-dir" => {
                proto_dirs.push(next_val());
                i += 2;
            }
            "--var" => {
                let pair = next_val();
                parse_var_arg(&pair, &mut vars);
                i += 2;
            }
            "--iceberg-catalog" => {
                iceberg_catalogs.insert(next_val().to_ascii_lowercase());
                i += 2;
            }
            "--jdbc-catalog" => {
                jdbc_catalog = Some(next_val().to_ascii_lowercase());
                i += 2;
            }
            "--metalake" => {
                metalake = Some(next_val());
                i += 2;
            }
            "--catalog" => {
                catalog = Some(next_val());
                i += 2;
            }
            "--schema" => {
                schema = Some(next_val());
                i += 2;
            }
            "--iceberg" => {
                iceberg_url = Some(next_val());
                i += 2;
            }
            "--iceberg-prefix" => {
                iceberg_prefix = Some(next_val());
                i += 2;
            }
            "--user" => {
                user = Some(next_val());
                i += 2;
            }
            "--token" => {
                token = Some(next_val());
                i += 2;
            }
            "--tls-mode" => {
                let raw = next_val();
                tls_mode = TlsMode::parse(&raw).unwrap_or_else(|e| {
                    eprintln!("error: invalid `--tls-mode`: {e}");
                    process::exit(2);
                });
                i += 2;
            }
            "--ca-cert" => {
                ca_cert = Some(next_val());
                i += 2;
            }
            "--oauth-token-url" => {
                oauth_token_url = Some(next_val());
                i += 2;
            }
            "--oauth-client-id" => {
                oauth_client_id = Some(next_val());
                i += 2;
            }
            "--oauth-client-secret" => {
                oauth_client_secret = Some(next_val());
                i += 2;
            }
            "--oauth-scope" => {
                oauth_scope = Some(next_val());
                i += 2;
            }
            "--out" => {
                out_path = Some(next_val());
                i += 2;
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }

    let has_offline = !ddl_dirs.is_empty() || !atlas_hcl_dirs.is_empty() || !proto_dirs.is_empty();
    if has_offline && (gravitino_url.is_some() || doris.host.is_some()) {
        eprintln!(
            "error: `--ddl-dir`, `--atlas-hcl-dir`, and `--proto-dir` cannot be combined with `--gravitino` or `--doris-host`"
        );
        process::exit(2);
    }

    let (snapshot, scope_label) = if has_offline {
        let mut merged = CatalogSnapshot::default();
        let mut labels = Vec::new();
        let doris_cat = catalog.as_deref().unwrap_or("internal").to_string();

        if !proto_dirs.is_empty() {
            let ice_cat = iceberg_catalogs
                .iter()
                .next()
                .cloned()
                .unwrap_or_else(|| "azra_lake".to_string());
            let proto_opts = ProtoCatalogSyncOptions {
                default_metalake: metalake.clone(),
                doris_catalog: doris_cat.clone(),
                iceberg_catalog: ice_cat,
                default_schema: schema.clone(),
            };
            let path_refs: Vec<&Path> = proto_dirs.iter().map(Path::new).collect();
            let snap = sync_catalog_from_proto_dirs(&path_refs, &vars, &proto_opts).unwrap_or_else(
                |errs| {
                    for e in errs {
                        eprintln!("proto catalog-sync error: {e}");
                    }
                    process::exit(1);
                },
            );
            merged.tables.extend(snap.tables);
            labels.extend(proto_dirs.iter().cloned());
        }

        if !ddl_dirs.is_empty() {
            let opts = DdlCatalogSyncOptions {
                default_metalake: metalake.clone(),
                default_catalog: Some(doris_cat.clone()),
                default_schema: schema.clone(),
                iceberg_catalogs,
            };
            let path_refs: Vec<&Path> = ddl_dirs.iter().map(Path::new).collect();
            let snap = sync_catalog_from_ddl_dirs_with_options(&path_refs, &vars, &opts)
                .unwrap_or_else(|errs| {
                    for e in errs {
                        eprintln!("ddl catalog-sync error: {e}");
                    }
                    process::exit(1);
                });
            merged.tables.extend(snap.tables);
            labels.extend(ddl_dirs.iter().cloned());
        }

        if !atlas_hcl_dirs.is_empty() {
            let hcl_opts = AtlasHclSyncOptions {
                default_metalake: metalake.clone(),
                default_catalog: Some(jdbc_catalog.unwrap_or_else(|| "clinical_oltp".to_string())),
                default_schema: schema.clone(),
                tenant_schema_prefix: None,
                storage: StorageKind::Jdbc,
            };
            let path_refs: Vec<&Path> = atlas_hcl_dirs.iter().map(Path::new).collect();
            let snap = sync_catalog_from_atlas_hcl_dirs(&path_refs, &vars, &hcl_opts)
                .unwrap_or_else(|errs| {
                    for e in errs {
                        eprintln!("atlas-hcl catalog-sync error: {e}");
                    }
                    process::exit(1);
                });
            merged.tables.extend(snap.tables);
            labels.extend(atlas_hcl_dirs.iter().cloned());
        }

        (merged, labels.join(", "))
    } else if doris.host.is_some() && gravitino_url.is_none() {
        let Some(sch) = schema else {
            eprintln!("error: Doris `catalog-sync` requires `--schema <sch>`");
            process::exit(2);
        };
        let cat = catalog.unwrap_or_else(|| "internal".to_string());
        let mut exec = open_executor(false, &doris);
        let snap = sync_doris_schema(exec.as_mut(), metalake.as_deref(), &cat, &sch)
            .unwrap_or_else(|e| {
                eprintln!("doris catalog-sync error: {e}");
                process::exit(1);
            });
        let label = match &metalake {
            Some(ml) => format!("{ml}.{cat}.{sch}"),
            None => format!("{cat}.{sch}"),
        };
        (snap, label)
    } else {
        let (Some(url), Some(ml), Some(cat), Some(sch)) =
            (gravitino_url, metalake, catalog, schema)
        else {
            eprintln!(
                "error: `catalog-sync` requires --ddl-dir <dir>, --atlas-hcl-dir <dir>, --proto-dir <dir>, --doris-host <h> --schema <sch>, or --gravitino <url> --metalake <ml> --catalog <cat> --schema <sch>"
            );
            process::exit(2);
        };

        let auth = if let Some(tok_url) = oauth_token_url {
            let (Some(cid), Some(csec)) = (oauth_client_id, oauth_client_secret) else {
                eprintln!(
                    "error: `--oauth-token-url` requires `--oauth-client-id` and `--oauth-client-secret`"
                );
                process::exit(2);
            };
            HttpAuth::OAuth2ClientCredentials {
                token_url: tok_url,
                client_id: cid,
                client_secret: csec,
                scope: oauth_scope,
            }
        } else {
            match (token, user) {
                (Some(t), _) => HttpAuth::Bearer(t),
                (None, Some(u)) => HttpAuth::Simple(u),
                (None, None) => HttpAuth::None,
            }
        };

        let client = GravitinoClient::new(url, auth).with_tls(TlsConfig {
            mode: tls_mode,
            ca_cert_path: ca_cert,
            ..TlsConfig::default()
        });
        let snap = client
            .snapshot_schema(
                &ml,
                &cat,
                &sch,
                iceberg_url.as_deref(),
                iceberg_prefix.as_deref(),
            )
            .unwrap_or_else(|e| {
                eprintln!("catalog-sync error: {e}");
                process::exit(1);
            });
        (snap, format!("{ml}.{cat}.{sch}"))
    };

    let rendered = render_catalog_toml(&snapshot);
    match out_path {
        Some(path) => {
            fs::write(&path, rendered).unwrap_or_else(|e| {
                eprintln!("error writing `{path}`: {e}");
                process::exit(1);
            });
            println!(
                "Wrote {} table(s) from `{scope_label}` to {path}",
                snapshot.tables.len()
            );
        }
        None => print!("{rendered}"),
    }
}

pub(crate) fn cmd_catalog_push(flags: &[String]) {
    let mut project_dir: Option<String> = None;
    let mut gravitino_url: Option<String> = None;
    let mut ddl_dirs: Vec<String> = Vec::new();
    let mut atlas_hcl_dirs: Vec<String> = Vec::new();
    let mut proto_dirs: Vec<String> = Vec::new();
    let mut upstream_manifests: Vec<String> = Vec::new();
    let mut migrations_roots: Vec<String> = Vec::new();
    let mut vars: BTreeMap<String, String> = BTreeMap::new();
    let mut env_override: Option<String> = None;
    let mut metalake: Option<String> = None;
    let mut catalog: Option<String> = None;
    let mut schema: Option<String> = None;
    let mut iceberg_catalogs: BTreeSet<String> = BTreeSet::new();
    let mut jdbc_catalog: Option<String> = None;
    let mut include_sources = false;
    let mut include_schema = false;
    let mut diff_mode = false;
    let mut ignore_missing = false;
    let mut max_column_comment_len: Option<usize> = None;
    let mut dry_run = false;
    let mut json_output = false;
    let mut user: Option<String> = None;
    let mut token: Option<String> = None;
    let mut tls_mode = TlsMode::Disable;
    let mut ca_cert: Option<String> = None;
    let mut oauth_token_url: Option<String> = None;
    let mut oauth_client_id: Option<String> = None;
    let mut oauth_client_secret: Option<String> = None;
    let mut oauth_scope: Option<String> = None;
    let mut out_path: Option<String> = None;

    let mut i = 0;
    while i < flags.len() {
        let flag = flags[i].as_str();
        if !flag.starts_with('-') {
            if project_dir.is_some() {
                eprintln!("error: unexpected positional argument `{flag}`");
                process::exit(2);
            }
            project_dir = Some(flag.to_string());
            i += 1;
            continue;
        }
        let next_val = || {
            flags.get(i + 1).cloned().unwrap_or_else(|| {
                eprintln!("error: `{flag}` requires a value");
                process::exit(2);
            })
        };
        match flag {
            "--project" => {
                project_dir = Some(next_val());
                i += 2;
            }
            "--gravitino" => {
                gravitino_url = Some(next_val());
                i += 2;
            }
            "--ddl-dir" => {
                ddl_dirs.push(next_val());
                i += 2;
            }
            "--atlas-hcl-dir" => {
                atlas_hcl_dirs.push(next_val());
                i += 2;
            }
            "--proto-dir" => {
                proto_dirs.push(next_val());
                i += 2;
            }
            "--upstream-manifest" => {
                upstream_manifests.push(next_val());
                i += 2;
            }
            "--migrations-root" => {
                migrations_roots.push(next_val());
                i += 2;
            }
            "--include-schema" => {
                include_schema = true;
                i += 1;
            }
            "--diff" => {
                diff_mode = true;
                i += 1;
            }
            "--ignore-missing" => {
                ignore_missing = true;
                i += 1;
            }
            "--max-column-comment-len" => {
                let raw = next_val();
                let parsed = raw.parse::<usize>().unwrap_or_else(|_| {
                    eprintln!("error: invalid `--max-column-comment-len` value `{raw}`");
                    process::exit(2);
                });
                max_column_comment_len = Some(parsed);
                i += 2;
            }
            "--env" => {
                env_override = Some(next_val());
                i += 2;
            }
            "--var" => {
                let pair = next_val();
                parse_var_arg(&pair, &mut vars);
                i += 2;
            }
            "--iceberg-catalog" => {
                iceberg_catalogs.insert(next_val().to_ascii_lowercase());
                i += 2;
            }
            "--jdbc-catalog" => {
                jdbc_catalog = Some(next_val().to_ascii_lowercase());
                i += 2;
            }
            "--metalake" => {
                metalake = Some(next_val());
                i += 2;
            }
            "--catalog" => {
                catalog = Some(next_val());
                i += 2;
            }
            "--schema" => {
                schema = Some(next_val());
                i += 2;
            }
            "--include-sources" => {
                include_sources = true;
                i += 1;
            }
            "--dry-run" => {
                dry_run = true;
                i += 1;
            }
            "--json" => {
                json_output = true;
                i += 1;
            }
            "--user" => {
                user = Some(next_val());
                i += 2;
            }
            "--token" => {
                token = Some(next_val());
                i += 2;
            }
            "--tls-mode" => {
                let raw = next_val();
                tls_mode = TlsMode::parse(&raw).unwrap_or_else(|e| {
                    eprintln!("error: invalid `--tls-mode`: {e}");
                    process::exit(2);
                });
                i += 2;
            }
            "--ca-cert" => {
                ca_cert = Some(next_val());
                i += 2;
            }
            "--oauth-token-url" => {
                oauth_token_url = Some(next_val());
                i += 2;
            }
            "--oauth-client-id" => {
                oauth_client_id = Some(next_val());
                i += 2;
            }
            "--oauth-client-secret" => {
                oauth_client_secret = Some(next_val());
                i += 2;
            }
            "--oauth-scope" => {
                oauth_scope = Some(next_val());
                i += 2;
            }
            "--out" => {
                out_path = Some(next_val());
                i += 2;
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }

    let has_offline = !ddl_dirs.is_empty() || !atlas_hcl_dirs.is_empty() || !proto_dirs.is_empty();
    if project_dir.is_none() && !has_offline {
        eprintln!(
            "error: `catalog-push` requires `<project_dir>` (or `--project <dir>`) and/or `--proto-dir`, `--atlas-hcl-dir`, `--ddl-dir`"
        );
        process::exit(2);
    }
    if !dry_run && gravitino_url.is_none() {
        eprintln!("error: `catalog-push` requires `--gravitino <url>` unless `--dry-run` is set");
        process::exit(2);
    }

    let mut project_default_metalake: Option<String> = None;
    let mut project_default_catalog: Option<String> = None;
    let mut project_default_schema: Option<String> = None;
    let mut targets: BTreeMap<CanonicalTableRef, TableMeta> = BTreeMap::new();
    let mut offline_snapshot: BTreeMap<CanonicalTableRef, TableMeta> = BTreeMap::new();
    let mut offline_loaded = false;

    let load_offline_into = |dst: &mut BTreeMap<CanonicalTableRef, TableMeta>,
                             ml: Option<&str>,
                             doris_cat: &str,
                             def_schema: Option<&str>,
                             eff_vars: &BTreeMap<String, String>| {
        if !proto_dirs.is_empty() {
            let ice_cat = iceberg_catalogs
                .iter()
                .next()
                .cloned()
                .unwrap_or_else(|| "azra_lake".to_string());
            let proto_opts = ProtoCatalogSyncOptions {
                default_metalake: ml.map(str::to_string),
                doris_catalog: doris_cat.to_string(),
                iceberg_catalog: ice_cat,
                default_schema: def_schema.map(str::to_string),
            };
            let path_refs: Vec<&Path> = proto_dirs.iter().map(Path::new).collect();
            let snap = sync_catalog_from_proto_dirs(&path_refs, eff_vars, &proto_opts)
                .unwrap_or_else(|errs| {
                    for e in errs {
                        eprintln!("proto catalog-push error: {e}");
                    }
                    process::exit(1);
                });
            merge_catalog_tables(dst, snap.tables);
        }

        if !migrations_roots.is_empty() {
            let opts = DdlCatalogSyncOptions {
                default_metalake: ml.map(str::to_string),
                default_catalog: Some(doris_cat.to_string()),
                default_schema: def_schema.map(str::to_string),
                iceberg_catalogs: iceberg_catalogs.clone(),
            };
            for mroot in &migrations_roots {
                let (snap, _) = sync_migrations_root(Path::new(mroot), eff_vars, &opts)
                    .unwrap_or_else(|errs| {
                        for e in errs {
                            eprintln!("migrations-root catalog-push error: {e}");
                        }
                        process::exit(1);
                    });
                merge_catalog_tables(dst, snap.tables);
            }
        }

        if !ddl_dirs.is_empty() {
            let opts = DdlCatalogSyncOptions {
                default_metalake: ml.map(str::to_string),
                default_catalog: Some(doris_cat.to_string()),
                default_schema: def_schema.map(str::to_string),
                iceberg_catalogs: iceberg_catalogs.clone(),
            };
            let path_refs: Vec<&Path> = ddl_dirs.iter().map(Path::new).collect();
            let snap = sync_catalog_from_ddl_dirs_with_options(&path_refs, eff_vars, &opts)
                .unwrap_or_else(|errs| {
                    for e in errs {
                        eprintln!("ddl catalog-push error: {e}");
                    }
                    process::exit(1);
                });
            merge_catalog_tables(dst, snap.tables);
        }

        if !atlas_hcl_dirs.is_empty() {
            let hcl_opts = AtlasHclSyncOptions {
                default_metalake: ml.map(str::to_string),
                default_catalog: Some(
                    jdbc_catalog
                        .clone()
                        .unwrap_or_else(|| "clinical_oltp".to_string()),
                ),
                default_schema: def_schema.map(str::to_string),
                tenant_schema_prefix: None,
                storage: StorageKind::Jdbc,
            };
            let path_refs: Vec<&Path> = atlas_hcl_dirs.iter().map(Path::new).collect();
            let snap = sync_catalog_from_atlas_hcl_dirs(&path_refs, eff_vars, &hcl_opts)
                .unwrap_or_else(|errs| {
                    for e in errs {
                        eprintln!("atlas-hcl catalog-push error: {e}");
                    }
                    process::exit(1);
                });
            merge_catalog_tables(dst, snap.tables);
        }
    };

    if let Some(proj_path) = &project_dir {
        let proj_root = Path::new(proj_path);
        let mut project =
            load_project_with_cli_var_precedence(proj_root, env_override.as_deref(), &vars)
                .unwrap_or_else(|errs| {
                    for e in errs {
                        eprintln!("{e}");
                    }
                    process::exit(1);
                });
        project_default_metalake.clone_from(&project.config.default_metalake);
        project_default_catalog.clone_from(&project.config.default_catalog);
        project_default_schema.clone_from(&project.config.default_schema);

        let eff_ml = metalake
            .as_deref()
            .or(project.config.default_metalake.as_deref());
        let eff_doris_cat = catalog
            .as_deref()
            .or(project.config.default_catalog.as_deref())
            .unwrap_or("internal");
        let eff_def_schema = schema
            .as_deref()
            .or(project.config.default_schema.as_deref());

        // Populate upstream manifests + offline DDL/proto/migrations into project.catalog BEFORE
        // running lineage propagation so views inherit real types, comments, and PHI/Part-2/RLS tags.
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
                    proj_root.join(pb)
                }
            })
            .collect();
        for p in &upstream_manifests {
            manifest_paths.push(std::path::PathBuf::from(p));
        }
        for mpath in &manifest_paths {
            let imp = load_upstream_manifest_file(mpath).unwrap_or_else(|e| {
                eprintln!("upstream manifest catalog-push error: {e}");
                process::exit(1);
            });
            let mut rendered_tables = BTreeMap::new();
            for (_, mut tmeta) in imp.catalog.tables {
                if !project.effective_vars.is_empty() {
                    tmeta.table.metalake = tmeta.table.metalake.map(|s| {
                        karst_syntax::interpolate_template_vars(&s, &project.effective_vars)
                    });
                    tmeta.table.catalog = tmeta.table.catalog.map(|s| {
                        karst_syntax::interpolate_template_vars(&s, &project.effective_vars)
                    });
                    tmeta.table.schema = tmeta.table.schema.map(|s| {
                        karst_syntax::interpolate_template_vars(&s, &project.effective_vars)
                    });
                    tmeta.table.table = karst_syntax::interpolate_template_vars(
                        &tmeta.table.table,
                        &project.effective_vars,
                    );
                }
                rendered_tables.insert(tmeta.table.clone(), tmeta);
            }
            merge_catalog_tables(&mut project.catalog.tables, rendered_tables);
        }

        if has_offline || !migrations_roots.is_empty() {
            let mut merged_vars = project.effective_vars.clone();
            merged_vars.extend(vars.clone());
            load_offline_into(
                &mut offline_snapshot,
                eff_ml,
                eff_doris_cat,
                eff_def_schema,
                &merged_vars,
            );
            offline_loaded = true;
            merge_catalog_tables(&mut project.catalog.tables, offline_snapshot.clone());
        }

        let dag = build_dag(&project).unwrap_or_else(|errs| {
            for e in errs {
                eprintln!("dag error: {e}");
            }
            process::exit(1);
        });

        let mut expanded_queries = BTreeMap::new();
        for m in &project.models {
            if let Some(q) = &m.def.query {
                let ctx = MacroContext::default_for_env(
                    &project.config.default_env,
                    &m.canonical_name.display_fqn(),
                );
                let (eq, _) = expand_query(q, &project.macros, &ctx).unwrap_or_else(|errs| {
                    for e in errs {
                        eprintln!("macro error: {e}");
                    }
                    process::exit(1);
                });
                expanded_queries.insert(m.canonical_name.clone(), eq);
            }
        }

        let lineage = build_project_lineage(&project, &dag, &expanded_queries);

        if include_sources {
            merge_catalog_tables(&mut targets, project.catalog.tables.clone());
        }

        for m in &project.models {
            let storage = match &m.def.header.storage {
                Some(StorageSpec::Iceberg(_)) => StorageKind::Iceberg,
                _ => StorageKind::DorisInternal,
            };
            let anns = karst_core::extract_model_annotations(m);
            let kind_str = match m.def.header.kind {
                ModelKind::View => "VIEW",
                ModelKind::MaterializedView { .. } => "MATERIALIZED_VIEW",
                ModelKind::Full
                | ModelKind::IncrementalByTimeRange { .. }
                | ModelKind::IncrementalByUniqueKey { .. }
                | ModelKind::ScdType2 { .. } => "TABLE",
                ModelKind::Seed => "SEED",
                ModelKind::External => "EXTERNAL",
            };
            if let Some(lin) = lineage.models.get(&m.canonical_name) {
                let cols: Vec<ColumnMeta> = lin
                    .columns
                    .iter()
                    .map(|c| ColumnMeta {
                        name: c.name.clone(),
                        data_type: c.data_type.clone().unwrap_or(DataType::String),
                        nullable: c.nullable,
                        comment: lin.column_comments.get(&c.name).cloned(),
                        field_id: None,
                    })
                    .collect();
                let mut tmeta = TableMeta {
                    table: m.canonical_name.clone(),
                    storage,
                    columns: cols,
                    partition_keys: Vec::new(),
                    properties: BTreeMap::new(),
                    tags: lin.tags.clone(),
                    upstream_version: None,
                };
                tmeta
                    .properties
                    .insert("karst.kind".to_string(), kind_str.to_string());
                if let Some(owner) = lin.owner.as_deref().or(anns.owner.as_deref()) {
                    if !owner.trim().is_empty() {
                        tmeta
                            .properties
                            .insert("karst.owner".to_string(), owner.trim().to_string());
                    }
                }
                if let Some(tier) = anns.tier.as_deref() {
                    if !tier.trim().is_empty() {
                        tmeta
                            .properties
                            .insert("karst.tier".to_string(), tier.trim().to_string());
                    }
                }
                if let Some(lifecycle) = anns.lifecycle.as_deref() {
                    if !lifecycle.trim().is_empty() {
                        tmeta
                            .properties
                            .insert("karst.lifecycle".to_string(), lifecycle.trim().to_string());
                    }
                }
                if let Some(desc) = &lin.description {
                    tmeta.set_comment(desc.clone());
                }
                if let Some(dom) = &lin.domain {
                    tmeta.set_domain(dom.clone());
                }
                if !lin.relations.is_empty() {
                    tmeta.set_relations(&lin.relations);
                }
                for (col_name, ctags) in &lin.column_tags {
                    tmeta.set_column_tags(col_name, ctags);
                }
                for (col_name, cenums) in &lin.column_enums {
                    tmeta.set_column_enum_values(col_name, cenums);
                }
                merge_single_table_meta(&mut targets, tmeta);
            }
        }
    }

    let resolved_metalake = metalake
        .or(project_default_metalake)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            eprintln!("error: `catalog-push` requires `--metalake <ml>` (or `defaults.metalake` in `karst.toml`)");
            process::exit(2);
        });
    let eff_catalog = catalog.or(project_default_catalog);
    let eff_schema = schema.or(project_default_schema);

    if has_offline {
        if offline_loaded {
            merge_catalog_tables(&mut targets, offline_snapshot);
        } else {
            let doris_cat = eff_catalog.as_deref().unwrap_or("internal");
            load_offline_into(
                &mut targets,
                Some(resolved_metalake.as_str()),
                doris_cat,
                eff_schema.as_deref(),
                &vars,
            );
        }
    }

    let plan_opts = PlanPushOptions {
        include_schema,
        max_column_comment_len,
    };
    let mut plans: Vec<TableMetadataPushPlan> = Vec::new();
    let mut required_tags: BTreeSet<String> = BTreeSet::new();
    for tmeta in targets.values() {
        let plan = plan_table_metadata_push_with_options(
            &resolved_metalake,
            eff_catalog.as_deref(),
            eff_schema.as_deref(),
            tmeta,
            &plan_opts,
        )
        .unwrap_or_else(|e| {
            eprintln!("catalog-push planning error: {e}");
            process::exit(1);
        });
        if !plan.is_empty() {
            required_tags.extend(plan.required_tags());
            plans.push(plan);
        }
    }
    plans.sort_by(|a, b| {
        (&a.metalake, &a.catalog, &a.schema, &a.table).cmp(&(
            &b.metalake,
            &b.catalog,
            &b.schema,
            &b.table,
        ))
    });

    let mut push_summary: Option<PushSummary> = None;
    if !dry_run {
        let url = gravitino_url.expect("checked gravitino_url above");
        let auth = if let Some(tok_url) = oauth_token_url {
            let (Some(cid), Some(csec)) = (oauth_client_id, oauth_client_secret) else {
                eprintln!(
                    "error: `--oauth-token-url` requires `--oauth-client-id` and `--oauth-client-secret`"
                );
                process::exit(2);
            };
            HttpAuth::OAuth2ClientCredentials {
                token_url: tok_url,
                client_id: cid,
                client_secret: csec,
                scope: oauth_scope,
            }
        } else {
            match (token, user) {
                (Some(t), _) => HttpAuth::Bearer(t),
                (None, Some(u)) => HttpAuth::Simple(u),
                (None, None) => HttpAuth::None,
            }
        };

        let client = GravitinoClient::new(url, auth).with_tls(TlsConfig {
            mode: tls_mode,
            ca_cert_path: ca_cert,
            ..TlsConfig::default()
        });
        let push_opts = PushOptions {
            diff: diff_mode,
            ignore_missing,
            max_column_comment_len,
        };
        match client.push_metadata_plans_with_options(&plans, &push_opts) {
            Ok(sum) => push_summary = Some(sum),
            Err(e) => {
                eprintln!("catalog-push error: {e}");
                process::exit(1);
            }
        }
    }

    let mut root = BTreeMap::new();
    root.insert(
        "metalake".to_string(),
        JsonValue::String(resolved_metalake.clone()),
    );
    root.insert("dry_run".to_string(), JsonValue::Bool(dry_run));
    root.insert(
        "table_count".to_string(),
        JsonValue::Int(i64::try_from(plans.len()).unwrap_or(i64::MAX)),
    );
    if let Some(sum) = push_summary {
        root.insert("summary".to_string(), sum.to_json_value());
    }
    root.insert(
        "required_tags".to_string(),
        JsonValue::Array(required_tags.into_iter().map(JsonValue::String).collect()),
    );
    root.insert(
        "plans".to_string(),
        JsonValue::Array(
            plans
                .iter()
                .map(TableMetadataPushPlan::to_json_value)
                .collect(),
        ),
    );
    let compact = JsonValue::Object(root).to_json_string();
    let pretty = parse_core_json(&compact).map_or(compact, |v| v.to_pretty_json_string());

    if let Some(path) = out_path {
        fs::write(&path, format!("{pretty}\n")).unwrap_or_else(|e| {
            eprintln!("error writing `{path}`: {e}");
            process::exit(1);
        });
        println!(
            "{} {} table metadata plan(s) for metalake `{resolved_metalake}` -> {path}",
            if dry_run { "Planned" } else { "Pushed" },
            plans.len()
        );
    } else if dry_run || json_output {
        println!("{pretty}");
    } else {
        println!(
            "Pushed metadata for {} table(s) to Gravitino metalake `{resolved_metalake}`",
            plans.len()
        );
    }
}

fn merge_catalog_tables(
    dst: &mut BTreeMap<CanonicalTableRef, TableMeta>,
    incoming: BTreeMap<CanonicalTableRef, TableMeta>,
) {
    for (_, meta) in incoming {
        merge_single_table_meta(dst, meta);
    }
}

fn merge_single_table_meta(dst: &mut BTreeMap<CanonicalTableRef, TableMeta>, incoming: TableMeta) {
    use karst_semantics::{
        col_enum_values_property_key, col_tags_property_key, PROP_TABLE_COMMENT, PROP_TABLE_DOMAIN,
        PROP_TABLE_RELATIONS,
    };

    let Some(existing) = dst.get_mut(&incoming.table) else {
        dst.insert(incoming.table.clone(), incoming);
        return;
    };

    // Merge properties, unioning relations, column tags, and enum values.
    let existing_rels = existing.relations();
    let incoming_rels = incoming.relations();
    let TableMeta {
        tags: inc_tags,
        partition_keys: inc_partition_keys,
        upstream_version: inc_upstream_version,
        properties: inc_properties,
        columns: inc_columns,
        ..
    } = incoming;

    // Union table-level tags (never wipe existing tags from richer proto metadata).
    existing.tags.extend(inc_tags);

    if existing.partition_keys.is_empty() && !inc_partition_keys.is_empty() {
        existing.partition_keys = inc_partition_keys;
    }
    if existing.upstream_version.is_none() {
        existing.upstream_version = inc_upstream_version;
    }

    if !existing_rels.is_empty() || !incoming_rels.is_empty() {
        let mut merged_rels = existing_rels;
        for r in incoming_rels {
            if !merged_rels.contains(&r) {
                merged_rels.push(r);
            }
        }
        existing.set_relations(&merged_rels);
    }

    for (k, v) in inc_properties {
        if k == PROP_TABLE_RELATIONS {
            continue;
        }
        if k == PROP_TABLE_COMMENT || k == PROP_TABLE_DOMAIN {
            let has_non_empty = existing
                .properties
                .get(&k)
                .is_some_and(|s| !s.trim().is_empty());
            if !has_non_empty && !v.trim().is_empty() {
                existing.properties.insert(k, v);
            }
            continue;
        }
        if k.starts_with("karst.col.") && k.ends_with(".tags") {
            let mut merged: BTreeSet<String> = existing
                .properties
                .get(&k)
                .map(|raw| {
                    raw.split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            for t in v.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                merged.insert(t.to_string());
            }
            if !merged.is_empty() {
                let joined: Vec<String> = merged.into_iter().collect();
                existing.properties.insert(k, joined.join(", "));
            }
            continue;
        }
        if k.starts_with("karst.col.") && k.ends_with(".enum_values") {
            let mut merged: Vec<String> = existing
                .properties
                .get(&k)
                .map(|raw| {
                    raw.split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            for val in v.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                if !merged.iter().any(|e| e == val) {
                    merged.push(val.to_string());
                }
            }
            if !merged.is_empty() {
                existing.properties.insert(k, merged.join(", "));
            }
            continue;
        }
        existing.properties.entry(k).or_insert(v);
    }

    // Merge columns by case-insensitive name, keeping non-empty comments and richer types.
    let mut index_by_lower: BTreeMap<String, usize> = existing
        .columns
        .iter()
        .enumerate()
        .map(|(idx, c)| (c.name.to_ascii_lowercase(), idx))
        .collect();
    for inc_col in inc_columns {
        let lower = inc_col.name.to_ascii_lowercase();
        if let Some(&idx) = index_by_lower.get(&lower) {
            let cur = &mut existing.columns[idx];
            if cur.comment.as_deref().is_none_or(|s| s.trim().is_empty()) {
                if let Some(c) = inc_col.comment.filter(|s| !s.trim().is_empty()) {
                    cur.comment = Some(c);
                }
            }
            if cur.data_type == DataType::String && inc_col.data_type != DataType::String {
                cur.data_type = inc_col.data_type;
            }
            if cur.field_id.is_none() {
                cur.field_id = inc_col.field_id;
            }
        } else {
            let new_idx = existing.columns.len();
            existing.columns.push(inc_col);
            index_by_lower.insert(lower, new_idx);
        }
    }

    // Guard unused imports if helper keys change.
    let _ = (col_tags_property_key, col_enum_values_property_key);
}

#[allow(clippy::too_many_arguments)]
fn load_contract_snapshot(
    proto_dirs: &[String],
    atlas_hcl_dirs: &[String],
    contract_catalog: Option<&str>,
    vars: &BTreeMap<String, String>,
    metalake: Option<&str>,
    doris_catalog: &str,
    iceberg_catalog: &str,
    jdbc_catalog: &str,
    schema: Option<&str>,
) -> CatalogSnapshot {
    let mut merged = CatalogSnapshot::default();

    if !proto_dirs.is_empty() {
        let proto_opts = ProtoCatalogSyncOptions {
            default_metalake: metalake.map(str::to_string),
            doris_catalog: doris_catalog.to_string(),
            iceberg_catalog: iceberg_catalog.to_string(),
            default_schema: schema.map(str::to_string),
        };
        let path_refs: Vec<&Path> = proto_dirs.iter().map(Path::new).collect();
        let snap =
            sync_catalog_from_proto_dirs(&path_refs, vars, &proto_opts).unwrap_or_else(|errs| {
                for e in errs {
                    eprintln!("proto contract error: {e}");
                }
                process::exit(1);
            });
        merged.tables.extend(snap.tables);
    }

    if !atlas_hcl_dirs.is_empty() {
        let hcl_opts = AtlasHclSyncOptions {
            default_metalake: metalake.map(str::to_string),
            default_catalog: Some(jdbc_catalog.to_string()),
            default_schema: schema.map(str::to_string),
            tenant_schema_prefix: None,
            storage: StorageKind::Jdbc,
        };
        let path_refs: Vec<&Path> = atlas_hcl_dirs.iter().map(Path::new).collect();
        let snap =
            sync_catalog_from_atlas_hcl_dirs(&path_refs, vars, &hcl_opts).unwrap_or_else(|errs| {
                for e in errs {
                    eprintln!("atlas-hcl contract error: {e}");
                }
                process::exit(1);
            });
        merged.tables.extend(snap.tables);
    }

    if let Some(cat_path) = contract_catalog {
        let raw = fs::read_to_string(cat_path).unwrap_or_else(|e| {
            eprintln!("error reading `{cat_path}`: {e}");
            process::exit(1);
        });
        let snap = parse_catalog_toml(&raw).unwrap_or_else(|e| {
            eprintln!("error parsing `{cat_path}`: {e}");
            process::exit(1);
        });
        merged.tables.extend(snap.tables);
    }

    merged
}

fn print_contract_drift_report(report: &ContractDriftReport) {
    if report.is_clean() {
        println!(
            "NO_CONTRACT_DRIFT: {} table(s) match contract cleanly",
            report.matched_tables
        );
        return;
    }

    println!(
        "CONTRACT_DRIFT: matched={}, missing_tables={}, extra_tables={}, table_diffs={}",
        report.matched_tables,
        report.missing_tables.len(),
        report.extra_tables.len(),
        report.table_diffs.len()
    );
    for t in &report.missing_tables {
        println!("  MISSING_TABLE: {t}");
    }
    for t in &report.extra_tables {
        println!("  EXTRA_TABLE: {t}");
    }
    for td in &report.table_diffs {
        println!("  TABLE {} ({}):", td.table, td.storage);
        for col in &td.missing_columns {
            println!("    - missing column `{col}`");
        }
        for col in &td.extra_columns {
            println!("    + extra column `{col}`");
        }
        for tm in &td.type_mismatches {
            println!(
                "    ~ type mismatch `{}`: expected {}, actual {}",
                tm.column, tm.expected_type, tm.actual_type
            );
        }
        for nm in &td.nullability_mismatches {
            println!(
                "    ~ nullability mismatch `{}`: expected nullable={}, actual nullable={}",
                nm.column, nm.expected_nullable, nm.actual_nullable
            );
        }
        if let Some(km) = &td.unique_key_mismatch {
            println!(
                "    ~ unique key order mismatch: expected [{}], actual [{}]",
                km.expected_keys.join(", "),
                km.actual_keys.join(", ")
            );
        }
    }
}

pub(crate) fn cmd_drift(args: &[String]) {
    let (project_root, flags): (Option<&Path>, &[String]) = match args.first() {
        Some(first) if !first.starts_with('-') => (Some(Path::new(first)), &args[1..]),
        _ => (None, args),
    };

    let mut env_override: Option<String> = None;
    let mut vars: BTreeMap<String, String> = BTreeMap::new();
    let mut model_query: Option<String> = None;
    let mut live_ddl_path: Option<String> = None;
    let mut proto_dirs: Vec<String> = Vec::new();
    let mut atlas_hcl_dirs: Vec<String> = Vec::new();
    let mut contract_catalog: Option<String> = None;
    let mut ddl_dirs: Vec<String> = Vec::new();
    let mut iceberg_catalogs: BTreeSet<String> = BTreeSet::new();
    let mut jdbc_catalog: Option<String> = None;
    let mut catalog: Option<String> = None;
    let mut schema: Option<String> = None;
    let mut strict = false;
    let mut json_mode = false;
    let mut ignore_tables: Vec<String> = Vec::new();
    let mut doris = DorisCliOpts::default();

    let mut i = 0;
    while i < flags.len() {
        let flag = flags[i].as_str();
        if let Some(consumed) = doris.try_consume(flag, &flags[i..]) {
            i += consumed;
            continue;
        }
        let next_val = || {
            flags.get(i + 1).cloned().unwrap_or_else(|| {
                eprintln!("error: `{flag}` requires a value");
                process::exit(2);
            })
        };
        match flag {
            "--env" => {
                env_override = Some(next_val());
                i += 2;
            }
            "--var" => {
                let pair = next_val();
                parse_var_arg(&pair, &mut vars);
                i += 2;
            }
            "--model" => {
                model_query = Some(next_val());
                i += 2;
            }
            "--live-ddl" => {
                live_ddl_path = Some(next_val());
                i += 2;
            }
            "--proto-dir" => {
                proto_dirs.push(next_val());
                i += 2;
            }
            "--atlas-hcl-dir" => {
                atlas_hcl_dirs.push(next_val());
                i += 2;
            }
            "--contract-catalog" => {
                contract_catalog = Some(next_val());
                i += 2;
            }
            "--ddl-dir" => {
                ddl_dirs.push(next_val());
                i += 2;
            }
            "--iceberg-catalog" => {
                iceberg_catalogs.insert(next_val().to_ascii_lowercase());
                i += 2;
            }
            "--jdbc-catalog" => {
                jdbc_catalog = Some(next_val().to_ascii_lowercase());
                i += 2;
            }
            "--catalog" => {
                catalog = Some(next_val());
                i += 2;
            }
            "--schema" => {
                schema = Some(next_val());
                i += 2;
            }
            "--strict" => {
                strict = true;
                i += 1;
            }
            "--json" => {
                json_mode = true;
                i += 1;
            }
            "--ignore-tables" => {
                let csv = next_val();
                for part in csv.split(',') {
                    let trimmed = part.trim();
                    if !trimmed.is_empty() {
                        ignore_tables.push(trimmed.to_string());
                    }
                }
                i += 2;
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }

    let has_contract =
        !proto_dirs.is_empty() || !atlas_hcl_dirs.is_empty() || contract_catalog.is_some();

    // Mode C: Standalone contract vs DDL directories
    if project_root.is_none() || (!ddl_dirs.is_empty() && model_query.is_none()) {
        if !has_contract || ddl_dirs.is_empty() {
            eprintln!(
                "error: standalone `drift` requires a contract source (--proto-dir, --atlas-hcl-dir, or --contract-catalog) and at least one --ddl-dir"
            );
            process::exit(2);
        }
        let doris_cat = catalog.as_deref().unwrap_or("internal");
        let ice_cat = iceberg_catalogs
            .iter()
            .next()
            .map(String::as_str)
            .unwrap_or("azra_lake");
        let jdbc_cat = jdbc_catalog.as_deref().unwrap_or("clinical_oltp");
        let expected = load_contract_snapshot(
            &proto_dirs,
            &atlas_hcl_dirs,
            contract_catalog.as_deref(),
            &vars,
            None,
            doris_cat,
            ice_cat,
            jdbc_cat,
            schema.as_deref(),
        );
        let ddl_opts = DdlCatalogSyncOptions {
            default_metalake: None,
            default_catalog: Some(doris_cat.to_string()),
            default_schema: schema.clone(),
            iceberg_catalogs,
        };
        let ddl_refs: Vec<&Path> = ddl_dirs.iter().map(Path::new).collect();
        let actual = sync_catalog_from_ddl_dirs_with_options(&ddl_refs, &vars, &ddl_opts)
            .unwrap_or_else(|errs| {
                for e in errs {
                    eprintln!("ddl catalog-sync error: {e}");
                }
                process::exit(1);
            });
        let report = diff_catalog_snapshots_with_ignore(&expected, &actual, &ignore_tables);
        if json_mode {
            println!("{}", report.to_json());
        } else {
            print_contract_drift_report(&report);
        }
        if report.has_breaking_drift() || (strict && !report.is_clean()) {
            process::exit(1);
        }
        return;
    }

    let root = project_root.expect("project_root checked above");
    let project = match load_project_with_vars(root, env_override.as_deref(), &vars) {
        Ok(p) => p,
        Err(errs) => {
            for e in errs {
                eprintln!("{e}");
            }
            process::exit(1);
        }
    };

    let Some(model_name) = model_query else {
        eprintln!(
            "error: `drift` requires `--model <name>` and `--live-ddl <sql_file>`, `--doris-host <host>`, or a contract flag (`--proto-dir`/`--atlas-hcl-dir`/`--contract-catalog`)"
        );
        process::exit(2);
    };

    let query_lower = model_name.to_ascii_lowercase();
    let loaded_model = project
        .models
        .iter()
        .find(|m| {
            let fqn = m.canonical_name.display_fqn();
            fqn == query_lower || m.canonical_name.table == query_lower
        })
        .unwrap_or_else(|| {
            eprintln!("error: model `{model_name}` not found in project");
            process::exit(1);
        });

    let env_name = env_override.unwrap_or_else(|| project.config.default_env.clone());
    let ctx = MacroContext::default_for_env(&env_name, "");
    let plan = build_dry_run_plan(&project, &env_name, &ctx).unwrap_or_else(|e| {
        eprintln!("plan error: {}", e.join("; "));
        process::exit(1);
    });
    let fqn = loaded_model.canonical_name.display_fqn();
    let planned_cols = plan
        .models
        .iter()
        .find(|m| m.name == fqn)
        .map(planned_to_column_metas)
        .unwrap_or_default();

    // Mode B: Project model vs contract
    if has_contract {
        let doris_cat = catalog
            .as_deref()
            .or(project.config.default_catalog.as_deref())
            .unwrap_or("internal");
        let ice_cat = iceberg_catalogs
            .iter()
            .next()
            .map(String::as_str)
            .unwrap_or("azra_lake");
        let jdbc_cat = jdbc_catalog.as_deref().unwrap_or("clinical_oltp");
        let expected = load_contract_snapshot(
            &proto_dirs,
            &atlas_hcl_dirs,
            contract_catalog.as_deref(),
            &project.effective_vars,
            project.config.default_metalake.as_deref(),
            doris_cat,
            ice_cat,
            jdbc_cat,
            schema.as_deref(),
        );

        let target_cat = loaded_model.canonical_name.catalog.as_deref();
        let target_sch = loaded_model.canonical_name.schema.as_deref();
        let target_tbl = loaded_model.canonical_name.table.as_str();
        let found_meta = expected
            .tables
            .get(&loaded_model.canonical_name)
            .or_else(|| {
                expected
                    .tables
                    .iter()
                    .find(|(k, _)| {
                        k.catalog.as_deref() == target_cat
                            && k.schema.as_deref() == target_sch
                            && k.table == target_tbl
                    })
                    .or_else(|| {
                        expected.tables.iter().find(|(k, _)| {
                            k.schema.as_deref() == target_sch && k.table == target_tbl
                        })
                    })
                    .or_else(|| expected.tables.iter().find(|(k, _)| k.table == target_tbl))
                    .map(|(_, v)| v)
            });

        let report = match found_meta {
            None => ContractDriftReport {
                matched_tables: 0,
                missing_tables: vec![fqn.clone()],
                extra_tables: Vec::new(),
                table_diffs: Vec::new(),
            },
            Some(meta) => {
                let diff =
                    diff_table_against_contract(&fqn, meta.storage, &meta.columns, &planned_cols);
                if diff.is_empty() {
                    ContractDriftReport {
                        matched_tables: 1,
                        ..ContractDriftReport::default()
                    }
                } else {
                    ContractDriftReport {
                        matched_tables: 0,
                        missing_tables: Vec::new(),
                        extra_tables: Vec::new(),
                        table_diffs: vec![diff],
                    }
                }
            }
        };

        if json_mode {
            println!("{}", report.to_json());
        } else {
            print_contract_drift_report(&report);
        }
        if report.has_breaking_drift() || (strict && !report.is_clean()) {
            process::exit(1);
        }
        return;
    }

    // Mode A: Doris physical DDL drift (--live-ddl or --doris-host)
    if live_ddl_path.is_none() && doris.host.is_none() {
        eprintln!(
            "error: `drift` requires either `--live-ddl <sql_file>`, `--doris-host <host>`, or a contract flag"
        );
        process::exit(2);
    }

    let doris_spec = match &loaded_model.def.header.storage {
        Some(StorageSpec::Doris(d)) => d.clone(),
        Some(StorageSpec::HybridTiered(hyb)) => match &hyb.hot {
            karst_syntax::ast::HotTierSpec::Managed(d) => d.clone(),
            karst_syntax::ast::HotTierSpec::External { .. } => {
                eprintln!("error: model `{model_name}` has an EXTERNAL hot tier (not Doris OLAP)");
                process::exit(1);
            }
        },
        _ => {
            eprintln!("error: model `{model_name}` is not backed by Doris internal OLAP storage");
            process::exit(1);
        }
    };

    let report = if let Some(ddl_file) = live_ddl_path {
        let live_ddl = fs::read_to_string(&ddl_file).unwrap_or_else(|e| {
            eprintln!("error reading `{ddl_file}`: {e}");
            process::exit(1);
        });
        let rendered_live_ddl =
            karst_syntax::interpolate_template_vars(&live_ddl, &project.effective_vars);
        detect_doris_drift_from_ddl(&fqn, &doris_spec, &planned_cols, &rendered_live_ddl)
    } else {
        let mut exec = open_executor(false, &doris);
        detect_doris_drift(exec.as_mut(), &fqn, &doris_spec, &planned_cols)
    }
    .unwrap_or_else(|e| {
        eprintln!("drift error: {e}");
        process::exit(1);
    });

    if json_mode {
        let (status_str, details): (&str, Vec<JsonValue>) = match &report.status {
            DriftStatus::NoDrift => ("no_drift", Vec::new()),
            DriftStatus::OnlineAlter(stmts) => (
                "online_alter",
                stmts.iter().cloned().map(JsonValue::String).collect(),
            ),
            DriftStatus::ImmutableRebuild(reasons) => (
                "immutable_rebuild",
                reasons.iter().cloned().map(JsonValue::String).collect(),
            ),
        };
        let mut obj = BTreeMap::new();
        obj.insert("table".to_string(), JsonValue::String(fqn.clone()));
        obj.insert(
            "status".to_string(),
            JsonValue::String(status_str.to_string()),
        );
        obj.insert("details".to_string(), JsonValue::Array(details));
        println!("{}", JsonValue::Object(obj).to_json_string());
        if matches!(report.status, DriftStatus::ImmutableRebuild(_)) {
            process::exit(1);
        }
        return;
    }

    match report.status {
        DriftStatus::NoDrift => {
            println!("NO_DRIFT: `{fqn}` matches live DDL");
        }
        DriftStatus::OnlineAlter(stmts) => {
            println!("ONLINE_ALTER ({} statement(s)) for `{fqn}`:", stmts.len());
            for s in stmts {
                println!("  {s}");
            }
        }
        DriftStatus::ImmutableRebuild(reasons) => {
            println!("IMMUTABLE_REBUILD required for `{fqn}`:");
            for r in reasons {
                println!("  - {r}");
            }
            process::exit(1);
        }
    }
}

pub(crate) fn cmd_export_steps(root: &Path, flags: &[String]) {
    let mut env_override: Option<String> = None;
    let mut vars: BTreeMap<String, String> = BTreeMap::new();
    let mut state_path: Option<String> = None;
    let mut live_ddl_dir: Option<String> = None;
    let mut workflow_id_override: Option<String> = None;
    let mut start_override: Option<String> = None;
    let mut end_override: Option<String> = None;
    let mut cutoff_override: Option<String> = None;
    let mut evict_hot_before: Option<String> = None;
    let mut restate = false;
    let mut model_selectors: Vec<String> = Vec::new();
    let mut plugin_paths: Vec<String> = Vec::new();
    let mut task_queue = "karst-exec".to_string();
    let mut doris_profile: Option<String> = None;
    let mut plan_mode = PlanModeCliOpts::default();

    let mut i = 0;
    while i < flags.len() {
        let flag = flags[i].as_str();
        if let Some(consumed) = plan_mode.try_consume(flag, &flags[i..]) {
            i += consumed;
            continue;
        }
        let next_val = || {
            flags.get(i + 1).cloned().unwrap_or_else(|| {
                eprintln!("error: `{flag}` requires a value");
                process::exit(2);
            })
        };
        match flag {
            "--env" => {
                env_override = Some(next_val());
                i += 2;
            }
            "--var" => {
                let pair = next_val();
                parse_var_arg(&pair, &mut vars);
                i += 2;
            }
            "--state" => {
                state_path = Some(next_val());
                i += 2;
            }
            "--start" => {
                start_override = Some(next_val());
                i += 2;
            }
            "--end" => {
                end_override = Some(next_val());
                i += 2;
            }
            "--workflow-id" => {
                workflow_id_override = Some(next_val());
                i += 2;
            }
            "--cutoff" => {
                cutoff_override = Some(next_val());
                i += 2;
            }
            "--evict-hot-before" => {
                evict_hot_before = Some(next_val());
                i += 2;
            }
            "--task-queue" => {
                task_queue = next_val();
                i += 2;
            }
            "--profile" => {
                doris_profile = Some(next_val());
                i += 2;
            }
            "--select" => {
                model_selectors.push(next_val());
                i += 2;
            }
            "--live-ddl-dir" => {
                live_ddl_dir = Some(next_val());
                i += 2;
            }
            "--plugin" => {
                plugin_paths.push(next_val());
                i += 2;
            }
            "--restate" => {
                restate = true;
                i += 1;
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }

    let mut project = match load_project_with_vars(root, env_override.as_deref(), &vars) {
        Ok(p) => p,
        Err(errs) => {
            for e in errs {
                eprintln!("{e}");
            }
            process::exit(1);
        }
    };
    let env_name = env_override.unwrap_or_else(|| project.config.default_env.clone());
    let workflow_id = workflow_id_override.unwrap_or_else(|| format!("env-apply-{env_name}"));
    let mut ctx = MacroContext::default_for_env(&env_name, "");
    if let Some(v) = start_override {
        ctx.start_ts = v.clone();
        ctx.start_ds = v.chars().take(10).collect();
    }
    if let Some(v) = end_override {
        ctx.end_ts = v.clone();
        ctx.end_ds = v.chars().take(10).collect();
    }

    if doris_profile.is_none() {
        doris_profile = project
            .config
            .environments
            .get(&env_name)
            .and_then(|e| e.doris_profile.clone());
    }

    let plugin_set = load_plugin_set(&plugin_paths, &mut project, &env_name);
    let plugin_eval: Option<&dyn ExternalMacroEvaluator> = plugin_set
        .as_ref()
        .map(|s| s as &dyn ExternalMacroEvaluator);

    let mut plan_opts = PlanOptions {
        evict_hot_before,
        model_selectors,
        ..PlanOptions::default()
    };
    plan_mode.apply_to(&env_name, &mut plan_opts);
    let mut expected_env_epoch: i64 = 0;
    if let Some(ref spec) = state_path {
        let store = open_state_store(spec).unwrap_or_else(|e| {
            eprintln!("state error: {e}");
            process::exit(1);
        });
        expected_env_epoch = store
            .get_environment(&env_name)
            .unwrap_or_else(|e| {
                eprintln!("state error: {e}");
                process::exit(1);
            })
            .map_or(0, |e| e.env_epoch);
        if let Err(e) = populate_state_plan_options(
            &project,
            &env_name,
            &ctx,
            plugin_eval,
            store.as_ref(),
            restate,
            &mut plan_opts,
        ) {
            eprintln!("plan state error: {e}");
            process::exit(1);
        }
    }
    if let Some(ref c) = cutoff_override {
        plan_opts.view_cutoffs.insert("*".to_string(), c.clone());
    }
    let cutoff = cutoff_override.unwrap_or_else(|| {
        plan_opts
            .view_cutoffs
            .values()
            .next()
            .cloned()
            .unwrap_or_else(|| "2026-10-31 00:00:00".to_string())
    });
    if let Some(ref dir) = live_ddl_dir {
        apply_live_ddl_dir_alters(
            &project,
            &env_name,
            &ctx,
            plugin_eval,
            Path::new(dir),
            &mut plan_opts,
        );
    }

    let plan = build_dry_run_plan_with_options(&project, &env_name, &ctx, plugin_eval, &plan_opts)
        .unwrap_or_else(|errs| {
            for e in errs {
                eprintln!("plan error: {e}");
            }
            process::exit(1);
        });

    let steps = extract_temporal_step_requests(
        &project,
        &plan,
        &workflow_id,
        expected_env_epoch,
        &cutoff,
        &task_queue,
        doris_profile.as_deref(),
    );

    println!("[");
    for (idx, req) in steps.iter().enumerate() {
        let comma = if idx + 1 < steps.len() { "," } else { "" };
        println!("  {}{comma}", req.to_json());
    }
    println!("]");
}

pub(crate) fn cmd_exec_step(flags: &[String]) {
    let mut payload_path: Option<String> = None;
    let mut project_path: Option<String> = None;
    let mut state_path: Option<String> = None;
    let mut env_override: Option<String> = None;
    let mut vars: BTreeMap<String, String> = BTreeMap::new();
    let mut dry_run = false;
    let mut emit_events = false;
    let mut doris = DorisCliOpts::default();

    let mut i = 0;
    while i < flags.len() {
        let flag = flags[i].as_str();
        if let Some(consumed) = doris.try_consume(flag, &flags[i..]) {
            i += consumed;
            continue;
        }
        match flag {
            "--payload" => {
                if let Some(v) = flags.get(i + 1) {
                    payload_path = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--payload` requires a value");
                    process::exit(2);
                }
            }
            "--project" => {
                if let Some(v) = flags.get(i + 1) {
                    project_path = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--project` requires a value");
                    process::exit(2);
                }
            }
            "--env" => {
                if let Some(v) = flags.get(i + 1) {
                    env_override = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--env` requires a value");
                    process::exit(2);
                }
            }
            "--var" => {
                if let Some(pair) = flags.get(i + 1) {
                    parse_var_arg(pair, &mut vars);
                    i += 2;
                } else {
                    eprintln!("error: `--var` requires `KEY=VAL`");
                    process::exit(2);
                }
            }
            "--state" => {
                if let Some(v) = flags.get(i + 1) {
                    state_path = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--state` requires a value");
                    process::exit(2);
                }
            }
            "--dry-run" => {
                dry_run = true;
                i += 1;
            }
            "--emit-events" => {
                emit_events = true;
                i += 1;
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }

    let Some(path) = payload_path else {
        eprintln!("error: `exec-step` requires `--payload <json_file>`");
        process::exit(2);
    };
    if !dry_run && doris.host.is_none() {
        eprintln!("error: `exec-step` requires `--dry-run` or `--doris-host <host>`");
        process::exit(2);
    }

    let raw = fs::read_to_string(&path).unwrap_or_else(|e| {
        eprintln!("error reading `{path}`: {e}");
        process::exit(1);
    });
    let req = TemporalStepRequest::from_json(&raw).unwrap_or_else(|e| {
        eprintln!("invalid step payload: {e}");
        process::exit(1);
    });

    let effective_env = env_override.unwrap_or_else(|| req.env_name.clone());
    let custom_audits = project_path
        .map(|dir| {
            load_project_with_vars(Path::new(&dir), Some(&effective_env), &vars)
                .unwrap_or_else(|errs| {
                    eprintln!("project load error `{dir}`: {}", errs.join("; "));
                    process::exit(1);
                })
                .audits
        })
        .unwrap_or_default();

    let store = state_path.map(|p| {
        open_state_store(&p).unwrap_or_else(|e| {
            eprintln!("state error: {e}");
            process::exit(1);
        })
    });
    let now_ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);

    let mut exec = open_executor(dry_run, &doris);
    if emit_events {
        let query_tag = query_attribution_comment(
            &req.plan_id,
            &req.model,
            &req.step_id,
            Some(&req.workflow_id),
        );
        eprintln!(
            "KARST_EVENT {}",
            format_connected_event(&req.step_id, exec.connection_id(), &query_tag)
        );
        let _ = io::stderr().flush();
    }
    let resp = execute_temporal_step(
        &req,
        exec.as_mut(),
        store.as_deref(),
        &custom_audits,
        now_ts,
    );
    println!("{}", resp.to_json());
    if resp.status != "ok" {
        process::exit(1);
    }
}

pub(crate) fn cmd_stream_load(file_path: &Path, flags: &[String]) {
    let mut database: Option<String> = None;
    let mut table: Option<String> = None;
    let mut format = StreamLoadFormat::Csv;
    let mut column_separator = ",".to_string();
    let mut columns: Vec<String> = Vec::new();
    let mut label: Option<String> = None;
    let mut fe_host: Option<String> = None;
    let mut fe_port: u16 = 8030;
    let mut user = "root".to_string();
    let mut password = String::new();
    let mut token: Option<String> = None;
    let mut tls_mode = TlsMode::Disable;
    let mut ca_cert: Option<String> = None;
    let mut timeout_secs: u64 = 60;
    let mut dry_run = false;

    let mut i = 0;
    while i < flags.len() {
        match flags[i].as_str() {
            "--database" => {
                if let Some(v) = flags.get(i + 1) {
                    database = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--database` requires a value");
                    process::exit(2);
                }
            }
            "--table" => {
                if let Some(v) = flags.get(i + 1) {
                    table = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--table` requires a value");
                    process::exit(2);
                }
            }
            "--format" => {
                if let Some(v) = flags.get(i + 1) {
                    format = match v.to_ascii_lowercase().as_str() {
                        "csv" => StreamLoadFormat::Csv,
                        "json" => StreamLoadFormat::Json,
                        other => {
                            eprintln!(
                                "error: unknown stream-load format `{other}` (expected csv|json)"
                            );
                            process::exit(2);
                        }
                    };
                    i += 2;
                } else {
                    eprintln!("error: `--format` requires a value");
                    process::exit(2);
                }
            }
            "--separator" => {
                if let Some(v) = flags.get(i + 1) {
                    column_separator = v.clone();
                    i += 2;
                } else {
                    eprintln!("error: `--separator` requires a value");
                    process::exit(2);
                }
            }
            "--columns" => {
                if let Some(v) = flags.get(i + 1) {
                    columns = v
                        .split(',')
                        .map(str::trim)
                        .filter(|c| !c.is_empty())
                        .map(str::to_string)
                        .collect();
                    i += 2;
                } else {
                    eprintln!("error: `--columns` requires a value");
                    process::exit(2);
                }
            }
            "--label" => {
                if let Some(v) = flags.get(i + 1) {
                    label = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--label` requires a value");
                    process::exit(2);
                }
            }
            "--fe-host" => {
                if let Some(v) = flags.get(i + 1) {
                    fe_host = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--fe-host` requires a value");
                    process::exit(2);
                }
            }
            "--fe-port" => {
                if let Some(v) = flags.get(i + 1) {
                    fe_port = v.parse::<u16>().unwrap_or_else(|_| {
                        eprintln!("error: invalid `--fe-port` `{v}`");
                        process::exit(2);
                    });
                    i += 2;
                } else {
                    eprintln!("error: `--fe-port` requires a value");
                    process::exit(2);
                }
            }
            "--user" => {
                if let Some(v) = flags.get(i + 1) {
                    user = v.clone();
                    i += 2;
                } else {
                    eprintln!("error: `--user` requires a value");
                    process::exit(2);
                }
            }
            "--password" => {
                if let Some(v) = flags.get(i + 1) {
                    password = v.clone();
                    i += 2;
                } else {
                    eprintln!("error: `--password` requires a value");
                    process::exit(2);
                }
            }
            "--token" => {
                if let Some(v) = flags.get(i + 1) {
                    token = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--token` requires a value");
                    process::exit(2);
                }
            }
            "--tls-mode" => {
                if let Some(v) = flags.get(i + 1) {
                    tls_mode = TlsMode::parse(v).unwrap_or_else(|e| {
                        eprintln!("error: invalid `--tls-mode`: {e}");
                        process::exit(2);
                    });
                    i += 2;
                } else {
                    eprintln!("error: `--tls-mode` requires a value");
                    process::exit(2);
                }
            }
            "--ca-cert" => {
                if let Some(v) = flags.get(i + 1) {
                    ca_cert = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--ca-cert` requires a value");
                    process::exit(2);
                }
            }
            "--timeout" => {
                if let Some(v) = flags.get(i + 1) {
                    timeout_secs = v.parse::<u64>().unwrap_or_else(|_| {
                        eprintln!("error: invalid `--timeout` `{v}`");
                        process::exit(2);
                    });
                    i += 2;
                } else {
                    eprintln!("error: `--timeout` requires a value");
                    process::exit(2);
                }
            }
            "--dry-run" => {
                dry_run = true;
                i += 1;
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }

    let Some(db) = database else {
        eprintln!("error: `stream-load` requires `--database <db>`");
        process::exit(2);
    };
    let Some(tbl) = table else {
        eprintln!("error: `stream-load` requires `--table <tbl>`");
        process::exit(2);
    };
    let resolved_host = match (fe_host, dry_run) {
        (Some(h), _) => h,
        (None, true) => "127.0.0.1".to_string(),
        (None, false) => {
            eprintln!("error: `stream-load` requires `--dry-run` or `--fe-host <host>`");
            process::exit(2);
        }
    };

    let payload = fs::read(file_path).unwrap_or_else(|e| {
        eprintln!("error reading `{}`: {e}", file_path.display());
        process::exit(1);
    });
    let now_ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let resolved_label = label.unwrap_or_else(|| format!("karst_sl_{now_ts}"));
    let format_str = match format {
        StreamLoadFormat::Csv => "csv",
        StreamLoadFormat::Json => "json",
    };

    let cfg = StreamLoadConfig {
        fe_host: resolved_host,
        fe_port,
        user,
        password,
        bearer_token: token,
        database: db,
        table: tbl,
        label: resolved_label,
        column_separator,
        columns,
        format,
        timeout_secs,
        tls: TlsConfig {
            mode: tls_mode,
            ca_cert_path: ca_cert,
            ..TlsConfig::default()
        },
        redirect_host_override: None,
    };

    if dry_run {
        let scheme = if cfg.tls.mode != TlsMode::Disable {
            "https"
        } else {
            "http"
        };
        let mut map = BTreeMap::new();
        map.insert(
            "status".to_string(),
            JsonValue::String("dry_run".to_string()),
        );
        map.insert(
            "url".to_string(),
            JsonValue::String(format!(
                "{scheme}://{}:{}/api/{}/{}/_stream_load",
                cfg.fe_host, cfg.fe_port, cfg.database, cfg.table
            )),
        );
        map.insert("database".to_string(), JsonValue::String(cfg.database));
        map.insert("table".to_string(), JsonValue::String(cfg.table));
        map.insert("label".to_string(), JsonValue::String(cfg.label));
        map.insert(
            "format".to_string(),
            JsonValue::String(format_str.to_string()),
        );
        map.insert(
            "column_separator".to_string(),
            JsonValue::String(cfg.column_separator),
        );
        map.insert(
            "columns".to_string(),
            JsonValue::Array(cfg.columns.into_iter().map(JsonValue::String).collect()),
        );
        map.insert(
            "bytes".to_string(),
            JsonValue::Int(i64::try_from(payload.len()).unwrap_or(i64::MAX)),
        );
        println!("{}", JsonValue::Object(map).to_json_string());
        return;
    }

    match stream_load(&cfg, &payload) {
        Ok(resp) => {
            let mut map = BTreeMap::new();
            map.insert("status".to_string(), JsonValue::String(resp.status.clone()));
            map.insert(
                "txn_id".to_string(),
                match resp.txn_id {
                    Some(id) => JsonValue::Int(id),
                    None => JsonValue::Null,
                },
            );
            map.insert("label".to_string(), JsonValue::String(resp.label));
            map.insert("message".to_string(), JsonValue::String(resp.message));
            map.insert(
                "number_loaded_rows".to_string(),
                JsonValue::Int(i64::try_from(resp.number_loaded_rows).unwrap_or(i64::MAX)),
            );
            map.insert(
                "number_filtered_rows".to_string(),
                JsonValue::Int(i64::try_from(resp.number_filtered_rows).unwrap_or(i64::MAX)),
            );
            println!("{}", JsonValue::Object(map).to_json_string());
            if !resp.status.eq_ignore_ascii_case("success") {
                process::exit(1);
            }
        }
        Err(e) => {
            eprintln!("stream-load error: {e}");
            process::exit(1);
        }
    }
}

pub(crate) fn cmd_gc(flags: &[String]) {
    let mut state_path: Option<String> = None;
    let mut keep_recent: usize = 3;
    let mut dry_run = false;
    let mut doris = DorisCliOpts::default();

    let mut i = 0;
    while i < flags.len() {
        let flag = flags[i].as_str();
        if let Some(consumed) = doris.try_consume(flag, &flags[i..]) {
            i += consumed;
            continue;
        }
        match flag {
            "--state" => {
                if let Some(v) = flags.get(i + 1) {
                    state_path = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--state` requires a value");
                    process::exit(2);
                }
            }
            "--keep-recent" => {
                if let Some(v) = flags.get(i + 1).and_then(|s| s.parse::<usize>().ok()) {
                    keep_recent = v;
                    i += 2;
                } else {
                    eprintln!("error: `--keep-recent` requires a non-negative integer");
                    process::exit(2);
                }
            }
            "--dry-run" => {
                dry_run = true;
                i += 1;
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }

    let Some(db_spec) = state_path else {
        eprintln!("error: `gc` requires `--state <db|postgres://...>`");
        process::exit(2);
    };
    if !dry_run && doris.host.is_none() {
        eprintln!("error: `gc` requires either `--dry-run` or `--doris-host <host>`");
        process::exit(2);
    }

    let store = open_state_store(&db_spec).unwrap_or_else(|e| {
        eprintln!("state error: {e}");
        process::exit(1);
    });
    let now_ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);

    let req = TemporalStepRequest {
        plan_id: format!("gc-{now_ts}"),
        workflow_id: "cli-gc".to_string(),
        env_name: "global".to_string(),
        expected_env_epoch: 0,
        step_id: format!("gc-sweep-{now_ts}"),
        step_kind: "gc_sweep".to_string(),
        model: String::new(),
        doris_profile: None,
        compute_group: None,
        concurrency_group: None,
        task_queue: "karst-env-apply".to_string(),
        depends_on: Vec::new(),
        write_semantics: "ddl".to_string(),
        retry_safe: true,
        sql: String::new(),
        physical_table: None,
        audit_expr: None,
        tier: Some(keep_recent.to_string()),
        start_ts: None,
        end_ts: None,
        snapshot_id: None,
        plan_json: None,
    };

    let mut exec = open_executor(dry_run, &doris);
    let resp = execute_temporal_step(&req, exec.as_mut(), Some(store.as_ref()), &[], now_ts);
    println!("{}", resp.to_json());
    if resp.status != "ok" {
        process::exit(1);
    }
}

pub(crate) fn cmd_cancel_step(flags: &[String]) {
    let mut connection_id: Option<u32> = None;
    let mut query_tag: Option<String> = None;
    let mut dry_run = false;
    let mut doris = DorisCliOpts::default();

    let mut i = 0;
    while i < flags.len() {
        let flag = flags[i].as_str();
        if let Some(consumed) = doris.try_consume(flag, &flags[i..]) {
            i += consumed;
            continue;
        }
        match flag {
            "--connection-id" => {
                if let Some(v) = flags.get(i + 1).and_then(|s| s.parse::<u32>().ok()) {
                    connection_id = Some(v);
                    i += 2;
                } else {
                    eprintln!("error: `--connection-id` requires a valid u32 integer");
                    process::exit(2);
                }
            }
            "--query-tag" => {
                if let Some(v) = flags.get(i + 1) {
                    query_tag = Some(v.clone());
                    i += 2;
                } else {
                    eprintln!("error: `--query-tag` requires a value");
                    process::exit(2);
                }
            }
            "--dry-run" => {
                dry_run = true;
                i += 1;
            }
            other => {
                eprintln!("error: unknown flag `{other}`");
                process::exit(2);
            }
        }
    }

    if connection_id.is_none() && query_tag.is_none() {
        eprintln!("error: `cancel-step` requires `--connection-id <id>` or `--query-tag <tag>`");
        process::exit(2);
    }
    if !dry_run && doris.host.is_none() {
        eprintln!("error: `cancel-step` requires either `--dry-run` or `--doris-host <host>`");
        process::exit(2);
    }

    let mut exec = open_executor(dry_run, &doris);
    let mode_label = if dry_run { "dry-run" } else { "live" };
    if let Some(conn_id) = connection_id {
        if let Err(e) = cancel_temporal_step(exec.as_mut(), conn_id) {
            eprintln!("cancel-step error: {e}");
            process::exit(1);
        }
        println!("Cancelled query connection {conn_id} ({mode_label})");
    } else if let Some(tag) = query_tag {
        match cancel_temporal_step_by_tag(exec.as_mut(), &tag) {
            Ok(ids) => {
                println!(
                    "Cancelled {} matching query connection(s) for tag `{tag}` ({mode_label}): {:?}",
                    ids.len(),
                    ids
                );
            }
            Err(e) => {
                eprintln!("cancel-step error: {e}");
                process::exit(1);
            }
        }
    }
}
