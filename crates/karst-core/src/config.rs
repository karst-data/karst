//! Project configuration (`karst.toml`) parser.

use std::collections::BTreeMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvConfig {
    pub virtual_strategy: String,
    pub doris_profile: Option<String>,
    pub gravitino_profile: Option<String>,
    pub vars: BTreeMap<String, String>,
}

impl Default for EnvConfig {
    fn default() -> Self {
        Self {
            virtual_strategy: "doris_view".to_string(),
            doris_profile: None,
            gravitino_profile: None,
            vars: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DorisProfileConfig {
    pub host: Option<String>,
    pub port: Option<u16>,
    pub user: Option<String>,
    pub database: Option<String>,
    pub tls_mode: Option<String>,
    pub ca_cert: Option<String>,
    pub auth_method: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GravitinoProfileConfig {
    pub url: Option<String>,
    pub tls_mode: Option<String>,
    pub ca_cert: Option<String>,
    pub auth_mode: Option<String>,
    pub oauth_token_url: Option<String>,
    pub oauth_scope: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BundleConfig {
    pub name: Option<String>,
    pub tier: Option<String>,
    pub plane: Option<String>,
    pub api_version: Option<String>,
    pub preserve_vars: Vec<String>,
    pub upstream_manifests: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LintConfig {
    pub tenant_schema_pattern: Option<String>,
    pub allowed_global_schemas: Vec<String>,
    pub ignore_files: Vec<String>,
    pub ignore_rules: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectConfig {
    pub project_name: String,
    pub default_metalake: Option<String>,
    pub default_catalog: Option<String>,
    pub default_schema: Option<String>,
    pub models_dir: String,
    pub macros_dir: String,
    pub audits_dir: String,
    pub default_env: String,
    pub environments: BTreeMap<String, EnvConfig>,
    pub vars: BTreeMap<String, String>,
    pub doris_profiles: BTreeMap<String, DorisProfileConfig>,
    pub gravitino_profiles: BTreeMap<String, GravitinoProfileConfig>,
    pub bundle: BundleConfig,
    pub lint: LintConfig,
}

impl Default for ProjectConfig {
    fn default() -> Self {
        let mut environments = BTreeMap::new();
        environments.insert("dev".to_string(), EnvConfig::default());
        Self {
            project_name: "karst_project".to_string(),
            default_metalake: None,
            default_catalog: None,
            default_schema: None,
            models_dir: "models".to_string(),
            macros_dir: "macros".to_string(),
            audits_dir: "audits".to_string(),
            default_env: "dev".to_string(),
            environments,
            vars: BTreeMap::new(),
            doris_profiles: BTreeMap::new(),
            gravitino_profiles: BTreeMap::new(),
            bundle: BundleConfig::default(),
            lint: LintConfig::default(),
        }
    }
}

impl ProjectConfig {
    /// Merge `[vars]`, `[environments.<env>.vars]`, and CLI `--var` overrides in precedence order.
    #[must_use]
    pub fn effective_vars(
        &self,
        env_name: &str,
        cli_vars: &BTreeMap<String, String>,
    ) -> BTreeMap<String, String> {
        let mut merged = self.vars.clone();
        if let Some(env_cfg) = self.environments.get(env_name) {
            for (k, v) in &env_cfg.vars {
                merged.insert(k.clone(), v.clone());
            }
        }
        for (k, v) in cli_vars {
            merged.insert(k.clone(), v.clone());
        }
        merged
    }
}

/// Parse a `karst.toml` configuration file.
pub fn parse_karst_toml(source: &str) -> Result<ProjectConfig, String> {
    let mut cfg = ProjectConfig {
        environments: BTreeMap::new(),
        ..ProjectConfig::default()
    };
    let mut section = String::new();

    for (line_idx, raw_line) in source.lines().enumerate() {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            section = line[1..line.len() - 1].trim().to_string();
            if let Some(rest) = section.strip_prefix("environments.") {
                let env_name = rest.strip_suffix(".vars").unwrap_or(rest);
                cfg.environments.entry(env_name.to_string()).or_default();
            } else if let Some(profile_name) = section.strip_prefix("profiles.doris.") {
                cfg.doris_profiles
                    .entry(profile_name.trim().to_string())
                    .or_default();
            } else if let Some(profile_name) = section.strip_prefix("profiles.gravitino.") {
                cfg.gravitino_profiles
                    .entry(profile_name.trim().to_string())
                    .or_default();
            }
            continue;
        }
        let Some((raw_key, raw_val)) = line.split_once('=') else {
            return Err(format!(
                "karst.toml line {}: expected `key = value` or `[section]`",
                line_idx + 1
            ));
        };
        let key = raw_key.trim();
        let val = parse_toml_string(raw_val.trim())
            .map_err(|e| format!("karst.toml line {} (`{key}`): {e}", line_idx + 1))?;

        match section.as_str() {
            "project" => match key {
                "name" => cfg.project_name = val,
                "default_env" => cfg.default_env = val,
                _ => {}
            },
            "defaults" => match key {
                "metalake" => cfg.default_metalake = Some(val),
                "catalog" => cfg.default_catalog = Some(val),
                "schema" => cfg.default_schema = Some(val),
                _ => {}
            },
            "paths" => match key {
                "models" => cfg.models_dir = val,
                "macros" => cfg.macros_dir = val,
                "audits" => cfg.audits_dir = val,
                _ => {}
            },
            "vars" => {
                cfg.vars.insert(key.to_string(), val);
            }
            s if s.starts_with("environments.") && s.ends_with(".vars") => {
                let env_name = &s["environments.".len()..s.len() - ".vars".len()];
                let env_cfg = cfg.environments.entry(env_name.to_string()).or_default();
                env_cfg.vars.insert(key.to_string(), val);
            }
            s if s.starts_with("environments.") => {
                let env_name = &s["environments.".len()..];
                let env_cfg = cfg.environments.entry(env_name.to_string()).or_default();
                match key {
                    "virtual_strategy" => env_cfg.virtual_strategy = val,
                    "doris_profile" => env_cfg.doris_profile = Some(val),
                    "gravitino_profile" => env_cfg.gravitino_profile = Some(val),
                    _ => {}
                }
            }
            s if s.starts_with("profiles.doris.") => {
                let name = s["profiles.doris.".len()..].trim();
                let prof = cfg.doris_profiles.entry(name.to_string()).or_default();
                match key {
                    "password" | "token" | "client_secret" => {
                        return Err(format!(
                            "karst.toml line {} (`{key}`): secrets are forbidden in profiles; pass via worker env vars or CLI flags",
                            line_idx + 1
                        ));
                    }
                    "host" => prof.host = Some(val),
                    "port" => {
                        let p = val.parse::<u16>().map_err(|_| {
                            format!(
                                "karst.toml line {} (`port`): invalid u16 `{val}`",
                                line_idx + 1
                            )
                        })?;
                        prof.port = Some(p);
                    }
                    "user" => prof.user = Some(val),
                    "database" => prof.database = Some(val),
                    "tls_mode" => prof.tls_mode = Some(val),
                    "ca_cert" => prof.ca_cert = Some(val),
                    "auth_method" => prof.auth_method = Some(val),
                    _ => {}
                }
            }
            s if s.starts_with("profiles.gravitino.") => {
                let name = s["profiles.gravitino.".len()..].trim();
                let prof = cfg.gravitino_profiles.entry(name.to_string()).or_default();
                match key {
                    "password" | "token" | "client_secret" => {
                        return Err(format!(
                            "karst.toml line {} (`{key}`): secrets are forbidden in profiles; pass via worker env vars or CLI flags",
                            line_idx + 1
                        ));
                    }
                    "url" => prof.url = Some(val),
                    "tls_mode" => prof.tls_mode = Some(val),
                    "ca_cert" => prof.ca_cert = Some(val),
                    "auth_mode" => prof.auth_mode = Some(val),
                    "oauth_token_url" => prof.oauth_token_url = Some(val),
                    "oauth_scope" => prof.oauth_scope = Some(val),
                    _ => {}
                }
            }
            "bundle" => match key {
                "name" => cfg.bundle.name = Some(val),
                "tier" => cfg.bundle.tier = Some(val),
                "plane" => cfg.bundle.plane = Some(val),
                "api_version" => cfg.bundle.api_version = Some(val),
                "preserve_vars" => {
                    cfg.bundle.preserve_vars = parse_csv_list(&val);
                }
                "upstream_manifests" => {
                    cfg.bundle.upstream_manifests = parse_csv_list(&val);
                }
                _ => {}
            },
            "lint" => match key {
                "tenant_schema_pattern" => cfg.lint.tenant_schema_pattern = Some(val),
                "allowed_global_schemas" => {
                    cfg.lint.allowed_global_schemas = parse_csv_list(&val);
                }
                "ignore_files" => {
                    cfg.lint.ignore_files = parse_csv_list(&val);
                }
                "ignore_rules" => {
                    cfg.lint.ignore_rules = parse_csv_list(&val);
                }
                _ => {}
            },
            _ => {}
        }
    }

    if cfg.environments.is_empty() {
        cfg.environments
            .insert(cfg.default_env.clone(), EnvConfig::default());
    }

    Ok(cfg)
}

fn parse_csv_list(raw: &str) -> Vec<String> {
    let inner = raw.trim().trim_start_matches('[').trim_end_matches(']');
    inner
        .split(',')
        .map(|s| {
            let trimmed = s.trim();
            if trimmed.len() >= 2
                && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
                    || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
            {
                trimmed[1..trimmed.len() - 1].trim().to_string()
            } else {
                trimmed.to_string()
            }
        })
        .filter(|s| !s.is_empty())
        .collect()
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_single = false;
    let mut in_double = false;
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if in_double => {
                i += 2;
                continue;
            }
            b'"' if !in_single => in_double = !in_double,
            b'\'' if !in_double => in_single = !in_single,
            b'#' if !in_single && !in_double => return &line[..i],
            _ => {}
        }
        i += 1;
    }
    line
}

fn parse_toml_string(raw: &str) -> Result<String, String> {
    if raw.len() >= 2
        && ((raw.starts_with('"') && raw.ends_with('"'))
            || (raw.starts_with('\'') && raw.ends_with('\'')))
    {
        Ok(raw[1..raw.len() - 1].to_string())
    } else if !raw.is_empty() {
        Ok(raw.to_string())
    } else {
        Err("empty value".to_string())
    }
}
