//! Core `karst` transformation engine: project loader, Tier-1 AST macro expander,
//! topological DAG & safety validators, 3-way SHA-256 fingerprinting, and dry-run `ExecutionPlan`.

pub mod catalog_file;
pub mod config;
pub mod dag;
pub mod fingerprint;
pub mod lineage;
pub mod loader;
pub mod macros;
pub mod plan;
pub mod render;

pub use catalog_file::{parse_catalog_toml, render_catalog_toml};
pub use config::{parse_karst_toml, EnvConfig, ProjectConfig};
pub use dag::{build_dag, parse_duration_hours, validate_project, ModelNode, ProjectDag};
pub use fingerprint::{
    compute_fingerprints, sha256_hex, strip_execution_only_hints, ModelFingerprints,
};
pub use lineage::{
    build_project_lineage, trace_column_lineage, validate_bound_output_types, LineageHop,
    ModelLineage, ProjectLineage,
};
pub use loader::{load_project, LoadedModel, LoadedProject};
pub use macros::{expand_query, MacroContext, MacroRegistry};
pub use plan::{
    build_dry_run_plan, ExecutionPlan, FullRefreshStep, IntervalBatchStep, PhysicalTarget,
    PlanStep, PlannedColumn, PlannedModel, WriteSemantics,
};
pub use render::{render_plan_sql, RenderedStepSql};
