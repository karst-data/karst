use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process;

use karst_adapter_doris::{
    DorisAuthMethod, DorisMysqlConfig, DorisMysqlExecutor, IcebergBranchWapEnv, MockSqlExecutor,
    SqlExecutor, TlsConfig, TlsMode,
};
use karst_catalog_gravitino::{parse_json, JsonValue};
use karst_core::{
    build_dry_run_plan_with_options, inject_virtual_model, ExternalMacroEvaluator, LoadedProject,
    MacroContext, PlanOptions, PlannedModel,
};
use karst_exec::{populate_online_alters_from_ddl_dir, EnvStrategyKind};
use karst_semantics::{parse_data_type, ColumnMeta, DataType, StorageTarget};
use karst_syntax::ast::{Expr, StorageSpec};
use karst_syntax::{Diagnostic, Severity};
use karst_wasm::{WasmPlugin, WasmPluginCache, WasmPluginSet};

#[derive(Default)]
pub(crate) struct DorisCliOpts {
    pub(crate) host: Option<String>,
    pub(crate) port: Option<u16>,
    pub(crate) user: Option<String>,
    pub(crate) password: Option<String>,
    pub(crate) database: Option<String>,
    pub(crate) tls_mode: Option<String>,
    pub(crate) ca_cert: Option<String>,
    pub(crate) auth_method: Option<String>,
    pub(crate) token: Option<String>,
}

impl DorisCliOpts {
    pub(crate) fn try_consume(&mut self, flag: &str, slice: &[String]) -> Option<usize> {
        let val = || {
            slice.get(1).cloned().unwrap_or_else(|| {
                eprintln!("error: `{flag}` requires a value");
                process::exit(2);
            })
        };
        match flag {
            "--doris-host" => {
                self.host = Some(val());
                Some(2)
            }
            "--doris-port" => {
                let p = val().parse::<u16>().unwrap_or_else(|_| {
                    eprintln!("error: invalid `--doris-port`");
                    process::exit(2);
                });
                self.port = Some(p);
                Some(2)
            }
            "--doris-user" => {
                self.user = Some(val());
                Some(2)
            }
            "--doris-password" => {
                self.password = Some(val());
                Some(2)
            }
            "--doris-db" => {
                self.database = Some(val());
                Some(2)
            }
            "--doris-tls" => {
                let v = val();
                if let Err(e) = TlsMode::parse(&v) {
                    eprintln!("error: invalid `--doris-tls`: {e}");
                    process::exit(2);
                }
                self.tls_mode = Some(v);
                Some(2)
            }
            "--doris-ca-cert" => {
                self.ca_cert = Some(val());
                Some(2)
            }
            "--doris-auth" => {
                let v = val();
                if let Err(e) = DorisAuthMethod::parse(&v) {
                    eprintln!("error: invalid `--doris-auth`: {e}");
                    process::exit(2);
                }
                self.auth_method = Some(v);
                Some(2)
            }
            "--doris-token" => {
                self.token = Some(val());
                Some(2)
            }
            _ => None,
        }
    }
}

pub(crate) struct PlanModeCliOpts {
    pub(crate) forward_only: bool,
    pub(crate) effective_from: Option<String>,
    pub(crate) dev_preview_intervals: Option<usize>,
    pub(crate) strategy: EnvStrategyKind,
}

impl Default for PlanModeCliOpts {
    fn default() -> Self {
        Self {
            forward_only: false,
            effective_from: None,
            dev_preview_intervals: None,
            strategy: EnvStrategyKind::DorisView,
        }
    }
}

impl PlanModeCliOpts {
    pub(crate) fn try_consume(&mut self, flag: &str, slice: &[String]) -> Option<usize> {
        let val = || {
            slice.get(1).cloned().unwrap_or_else(|| {
                eprintln!("error: `{flag}` requires a value");
                process::exit(2);
            })
        };
        match flag {
            "--forward-only" => {
                self.forward_only = true;
                Some(1)
            }
            "--effective-from" => {
                self.effective_from = Some(val());
                Some(2)
            }
            "--dev-preview-intervals" => {
                let raw = val();
                let n = raw.parse::<usize>().unwrap_or_else(|_| {
                    eprintln!("error: `--dev-preview-intervals` requires a non-negative integer");
                    process::exit(2);
                });
                self.dev_preview_intervals = Some(n);
                Some(2)
            }
            "--strategy" => {
                let v = val();
                self.strategy = match v.to_ascii_lowercase().as_str() {
                    "doris_view" => EnvStrategyKind::DorisView,
                    "iceberg_wap" | "iceberg_branch_wap" => EnvStrategyKind::IcebergBranchWap {
                        branch_prefix: "wap".to_string(),
                    },
                    other => {
                        eprintln!(
                            "error: unknown strategy `{other}` (expected doris_view or iceberg_wap)"
                        );
                        process::exit(2);
                    }
                };
                Some(2)
            }
            _ => None,
        }
    }

    pub(crate) fn apply_to(&self, env_name: &str, opts: &mut PlanOptions) {
        opts.forward_only = self.forward_only;
        opts.effective_from.clone_from(&self.effective_from);
        opts.dev_preview_intervals = self.dev_preview_intervals;
        if let EnvStrategyKind::IcebergBranchWap { ref branch_prefix } = self.strategy {
            let env_strategy = IcebergBranchWapEnv {
                branch_prefix: branch_prefix.clone(),
            };
            opts.wap_branch = Some(env_strategy.branch_name(env_name));
        }
    }
}

pub(crate) fn open_executor(dry_run: bool, doris: &DorisCliOpts) -> Box<dyn SqlExecutor> {
    if dry_run {
        return Box::new(MockSqlExecutor::new());
    }
    let host = doris
        .host
        .clone()
        .unwrap_or_else(|| "127.0.0.1".to_string());
    let tls_raw = doris
        .tls_mode
        .clone()
        .or_else(|| env::var("KARST_DORIS_TLS").ok().filter(|s| !s.is_empty()));
    let tls_mode = match tls_raw {
        Some(raw) => TlsMode::parse(&raw).unwrap_or_else(|e| {
            eprintln!("error: {e}");
            process::exit(2);
        }),
        None => TlsMode::Disable,
    };
    let ca_cert_path = doris.ca_cert.clone().or_else(|| {
        env::var("KARST_DORIS_CA_CERT")
            .ok()
            .filter(|s| !s.is_empty())
    });

    let token = doris
        .token
        .clone()
        .or_else(|| env::var("KARST_DORIS_TOKEN").ok().filter(|s| !s.is_empty()));
    let password = doris
        .password
        .clone()
        .or_else(|| {
            env::var("KARST_DORIS_PASSWORD")
                .ok()
                .filter(|s| !s.is_empty())
        })
        .or_else(|| token.clone())
        .unwrap_or_default();

    let auth_raw = doris
        .auth_method
        .clone()
        .or_else(|| env::var("KARST_DORIS_AUTH").ok().filter(|s| !s.is_empty()));
    let auth_method = match auth_raw {
        Some(raw) => DorisAuthMethod::parse(&raw).unwrap_or_else(|e| {
            eprintln!("error: {e}");
            process::exit(2);
        }),
        None if token.is_some() => DorisAuthMethod::ClearPasswordJwt,
        None => DorisAuthMethod::Auto,
    };

    let cfg = DorisMysqlConfig {
        host,
        port: doris.port.unwrap_or(9030),
        user: doris.user.clone().unwrap_or_else(|| "root".to_string()),
        password,
        database: doris.database.clone(),
        timeout_secs: 60,
        tls: TlsConfig {
            mode: tls_mode,
            ca_cert_path,
            ..TlsConfig::default()
        },
        auth_method,
        ..DorisMysqlConfig::default()
    };
    let conn = DorisMysqlExecutor::connect(cfg).unwrap_or_else(|e| {
        eprintln!("doris connection error: {e}");
        process::exit(1);
    });
    Box::new(conn)
}

pub(crate) fn apply_live_ddl_dir_alters(
    project: &LoadedProject,
    env_name: &str,
    ctx: &MacroContext,
    plugin_eval: Option<&dyn ExternalMacroEvaluator>,
    ddl_dir: &Path,
    plan_opts: &mut PlanOptions,
) {
    let baseline = build_dry_run_plan_with_options(project, env_name, ctx, plugin_eval, plan_opts)
        .unwrap_or_else(|errs| {
            for e in errs {
                eprintln!("plan error: {e}");
            }
            process::exit(1);
        });
    let warnings = populate_online_alters_from_ddl_dir(project, &baseline, ddl_dir, plan_opts)
        .unwrap_or_else(|e| {
            eprintln!("drift error: {e}");
            process::exit(1);
        });
    for w in warnings {
        eprintln!("warning: {w}");
    }
}

pub(crate) fn load_plugin_set(
    plugin_paths: &[String],
    project: &mut karst_core::LoadedProject,
    env_name: &str,
) -> Option<WasmPluginSet> {
    if plugin_paths.is_empty() {
        return None;
    }
    let cache = WasmPluginCache::for_project_root(&project.root);
    let mut plugins = Vec::with_capacity(plugin_paths.len());
    for path in plugin_paths {
        let p = Path::new(path);
        let plugin = match cache.load_or_cache_file(p) {
            Ok((loaded, _, _)) => loaded,
            Err(cache_err) => {
                // Fall back to direct read if the project directory is read-only (while still
                // surfacing invalid binary / ABI errors directly).
                if p.exists() && cache_err.to_string().contains("cache directory") {
                    WasmPlugin::from_file(p).unwrap_or_else(|e| {
                        eprintln!("plugin error ({path}): {e}");
                        process::exit(1);
                    })
                } else {
                    eprintln!("plugin error ({path}): {cache_err}");
                    process::exit(1);
                }
            }
        };
        plugins.push(plugin);
    }
    let set = WasmPluginSet::new(plugins);
    let generated = set
        .generate_all(&project.config.project_name, env_name, "{}")
        .unwrap_or_else(|e| {
            eprintln!("plugin generate_models error: {e}");
            process::exit(1);
        });
    for gm in generated {
        if let Err(errs) = inject_virtual_model(project, &gm.virtual_path, &gm.sql) {
            for err in errs {
                eprintln!("generated model error: {err}");
            }
            process::exit(1);
        }
    }
    Some(set)
}

pub(crate) fn collect_sql_files_recursive(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
    paths.sort();
    for p in paths {
        if p.is_dir() {
            collect_sql_files_recursive(&p, out);
        } else if p.extension().is_some_and(|e| e == "sql") {
            out.push(p);
        }
    }
}

pub(crate) fn deserialize_schema_tsv(raw: &str) -> Vec<ColumnMeta> {
    raw.lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|line| {
            let mut parts = line.split('|');
            let name = parts.next()?.to_string();
            let ty_str = parts.next()?;
            let nullable = parts.next().is_some_and(|v| v == "true");
            let data_type = parse_data_type(ty_str).unwrap_or(DataType::String);
            Some(ColumnMeta {
                name,
                data_type,
                nullable,
                comment: None,
                field_id: None,
            })
        })
        .collect()
}

pub(crate) fn planned_to_column_metas(m: &PlannedModel) -> Vec<ColumnMeta> {
    m.output_columns
        .iter()
        .map(|c| ColumnMeta {
            name: c.name.clone(),
            data_type: c
                .data_type
                .as_deref()
                .and_then(parse_data_type)
                .unwrap_or(DataType::String),
            nullable: c.nullable,
            comment: None,
            field_id: None,
        })
        .collect()
}

pub(crate) fn report_diagnostics(path: &str, source: &str, diags: &[Diagnostic]) -> bool {
    let mut has_errors = false;
    for d in diags {
        if d.severity == Severity::Error {
            has_errors = true;
        }
        eprintln!("{}\n", d.render(path, source));
    }
    has_errors
}

pub(crate) fn first_physical_table_fqn(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('[') {
        if let Ok(JsonValue::Array(items)) = parse_json(trimmed) {
            for item in items {
                let tbl = item
                    .get("table_fqn")
                    .or_else(|| item.get("table_ref"))
                    .and_then(JsonValue::as_str);
                if let Some(t) = tbl.map(str::trim).filter(|s| !s.is_empty()) {
                    return Some(t.to_string());
                }
            }
        }
        return None;
    }
    for entry in trimmed.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let mut parts = entry.splitn(3, ':');
        let _tier = parts.next();
        let _kind = parts.next();
        let fqn = parts.next().unwrap_or(entry).trim();
        if !fqn.is_empty() {
            return Some(fqn.to_string());
        }
    }
    None
}

pub(crate) fn render_audit_expr(expr: &Expr) -> String {
    match expr {
        Expr::Function {
            name, args, filter, ..
        } => {
            let rendered_args: Vec<String> = args.iter().map(render_audit_expr).collect();
            let base = format!("{}({})", name.display_name(), rendered_args.join(", "));
            if let Some(pred) = filter {
                format!("{base} FILTER (WHERE {})", render_audit_expr(pred))
            } else {
                base
            }
        }
        Expr::Ident(id) => id.value.clone(),
        Expr::CompoundIdent(parts) => parts
            .iter()
            .map(|p| p.value.as_str())
            .collect::<Vec<_>>()
            .join("."),
        Expr::String(s) => format!("'{s}'"),
        Expr::Number(n) => n.clone(),
        _ => format!("{expr:?}"),
    }
}

pub(crate) fn fnv1a_64_hex(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

pub(crate) fn storage_target(spec: &StorageSpec) -> StorageTarget {
    match spec {
        StorageSpec::Doris(_) => StorageTarget::DorisInternal,
        StorageSpec::Iceberg(ice) => StorageTarget::Iceberg {
            format_version: iceberg_format_version(&ice.properties),
        },
        StorageSpec::HybridTiered(hyb) => StorageTarget::HybridTiered {
            iceberg_format_version: iceberg_format_version(&hyb.cold.properties),
        },
    }
}

fn iceberg_format_version(props: &[(String, String)]) -> u8 {
    props
        .iter()
        .find(|(k, _)| k == "format-version")
        .and_then(|(_, v)| v.parse::<u8>().ok())
        .unwrap_or(2)
}

pub(crate) fn parse_var_arg(pair: &str, vars: &mut std::collections::BTreeMap<String, String>) {
    let Some((k, v)) = pair.split_once('=') else {
        eprintln!("error: `--var` expects `KEY=VAL`, got `{pair}`");
        process::exit(2);
    };
    if k.trim().is_empty() {
        eprintln!("error: `--var` key must not be empty");
        process::exit(2);
    }
    vars.insert(k.trim().to_string(), v.to_string());
}
