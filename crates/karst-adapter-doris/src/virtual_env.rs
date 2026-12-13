//! Pluggable `VirtualEnvStrategy`: `DorisViewEnv` (views + HYBRID_TIERED `UNION ALL`)
//! and `IcebergBranchWapEnv` (Iceberg branch writes + release tags).

use std::fmt::Write;

use crate::executor::SqlExecutor;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VirtualEnvBinding {
    pub env_name: String,
    pub model_name: String,
    pub virtual_view_fqn: String,
    pub primary_table_fqn: String,
    pub cold_table_fqn: Option<String>,
    pub watermark_column: Option<String>,
    pub view_cutoff_ts: Option<String>,
    pub columns: Vec<String>,
    pub rollback_tag: Option<String>,
}

pub trait VirtualEnvStrategy {
    fn name(&self) -> &'static str;

    fn render_promote_sql(&self, binding: &VirtualEnvBinding) -> Vec<String>;

    fn render_cleanup_sql(&self, binding: &VirtualEnvBinding) -> Vec<String>;

    fn promote(
        &self,
        exec: &mut dyn SqlExecutor,
        bindings: &[VirtualEnvBinding],
    ) -> Result<Vec<String>, String> {
        let mut executed = Vec::new();
        for b in bindings {
            for sql in self.render_promote_sql(b) {
                exec.execute(&sql)?;
                executed.push(sql);
            }
        }
        Ok(executed)
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct DorisViewEnv;

impl VirtualEnvStrategy for DorisViewEnv {
    fn name(&self) -> &'static str {
        "DorisViewEnv"
    }

    fn render_promote_sql(&self, binding: &VirtualEnvBinding) -> Vec<String> {
        let cols = select_cols_or_star(&binding.columns);
        if let (Some(cold_tbl), Some(wm), Some(cutoff)) = (
            binding.cold_table_fqn.as_deref(),
            binding.watermark_column.as_deref(),
            binding.view_cutoff_ts.as_deref(),
        ) {
            vec![format!(
                "CREATE OR REPLACE VIEW {} AS\n\
                 SELECT {cols}\nFROM {}\nWHERE {wm} >= '{cutoff}'\n\
                 UNION ALL\n\
                 SELECT {cols}\nFROM {cold_tbl}\nWHERE {wm} < '{cutoff}';",
                binding.virtual_view_fqn, binding.primary_table_fqn
            )]
        } else {
            vec![format!(
                "CREATE OR REPLACE VIEW {} AS\nSELECT {cols}\nFROM {};",
                binding.virtual_view_fqn, binding.primary_table_fqn
            )]
        }
    }

    fn render_cleanup_sql(&self, binding: &VirtualEnvBinding) -> Vec<String> {
        vec![format!("DROP VIEW IF EXISTS {};", binding.virtual_view_fqn)]
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IcebergBranchWapEnv {
    pub branch_prefix: String,
}

impl Default for IcebergBranchWapEnv {
    fn default() -> Self {
        Self {
            branch_prefix: "wap".to_string(),
        }
    }
}

impl IcebergBranchWapEnv {
    #[must_use]
    pub fn branch_name(&self, env_name: &str) -> String {
        let sanitized: String = env_name
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        format!("{}_{sanitized}", self.branch_prefix)
    }

    #[must_use]
    pub fn render_prepare_branch_sql(&self, table_fqn: &str, env_name: &str) -> String {
        let branch = self.branch_name(env_name);
        format!("ALTER TABLE {table_fqn} CREATE OR REPLACE BRANCH {branch};")
    }

    #[must_use]
    pub fn render_rollback_sql(&self, table_fqn: &str, tag: &str) -> String {
        format!("ALTER TABLE {table_fqn} FAST FORWARD 'main' TO '{tag}';")
    }
}

impl VirtualEnvStrategy for IcebergBranchWapEnv {
    fn name(&self) -> &'static str {
        "IcebergBranchWapEnv"
    }

    fn render_promote_sql(&self, binding: &VirtualEnvBinding) -> Vec<String> {
        let cols = select_cols_or_star(&binding.columns);
        let target_table = binding
            .cold_table_fqn
            .as_deref()
            .unwrap_or(binding.primary_table_fqn.as_str());

        if binding.env_name.eq_ignore_ascii_case("prod") {
            let branch = self.branch_name(&binding.env_name);
            let default_tag = format!("{}_prod_latest", self.branch_prefix);
            let tag = binding.rollback_tag.as_deref().unwrap_or(&default_tag);
            let mut view_sql = String::new();
            let _ = write!(
                view_sql,
                "CREATE OR REPLACE VIEW {} AS\nSELECT {cols}\nFROM {target_table};",
                binding.virtual_view_fqn
            );
            vec![
                format!("ALTER TABLE {target_table} FAST FORWARD 'main' TO '{branch}';"),
                format!("ALTER TABLE {target_table} CREATE OR REPLACE TAG {tag};"),
                view_sql,
            ]
        } else {
            let branch = self.branch_name(&binding.env_name);
            vec![
                self.render_prepare_branch_sql(target_table, &binding.env_name),
                format!(
                    "CREATE OR REPLACE VIEW {} AS\nSELECT {cols}\nFROM {target_table}@branch({branch});",
                    binding.virtual_view_fqn
                ),
            ]
        }
    }

    fn render_cleanup_sql(&self, binding: &VirtualEnvBinding) -> Vec<String> {
        let target_table = binding
            .cold_table_fqn
            .as_deref()
            .unwrap_or(binding.primary_table_fqn.as_str());
        if binding.env_name.eq_ignore_ascii_case("prod") {
            vec![format!("DROP VIEW IF EXISTS {};", binding.virtual_view_fqn)]
        } else {
            let branch = self.branch_name(&binding.env_name);
            vec![
                format!("ALTER TABLE {target_table} DROP BRANCH IF EXISTS {branch};"),
                format!("DROP VIEW IF EXISTS {};", binding.virtual_view_fqn),
            ]
        }
    }
}

fn select_cols_or_star(columns: &[String]) -> String {
    if columns.is_empty() {
        "*".to_string()
    } else {
        columns.join(", ")
    }
}
