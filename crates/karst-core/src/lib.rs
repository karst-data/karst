//! Core `karst` transformation engine: project loader, Tier-1 AST macro expander,
//! topological DAG & safety validators, 3-way SHA-256 fingerprinting, and dry-run `ExecutionPlan`.

pub mod atlas_hcl;
pub mod catalog_file;
pub mod config;
pub mod contract_drift;
pub mod dag;
pub mod fingerprint;
pub mod lineage;
pub mod loader;
pub mod macros;
pub mod plan;
pub mod proto_schema;
pub mod render;
pub mod seed;

pub use atlas_hcl::{
    sync_catalog_from_atlas_hcl_dir, sync_catalog_from_atlas_hcl_dirs,
    sync_catalog_from_atlas_hcl_str, AtlasHclSyncOptions,
};
pub use catalog_file::{parse_catalog_toml, render_catalog_toml};
pub use config::{
    parse_karst_toml, DorisProfileConfig, EnvConfig, GravitinoProfileConfig, ProjectConfig,
};
pub use contract_drift::{
    diff_catalog_snapshots, diff_catalog_snapshots_with_ignore, diff_table_against_contract,
    matches_table_pattern, ColumnNullabilityMismatch, ColumnTypeMismatch, ContractDriftReport,
    TableContractDiff,
};
pub use dag::{build_dag, parse_duration_hours, validate_project, ModelNode, ProjectDag};
pub use fingerprint::{
    compute_fingerprints, compute_fingerprints_with_plugins, sha256_hex,
    strip_execution_only_hints, ModelFingerprints,
};
pub use lineage::{
    build_project_lineage, trace_column_lineage, trace_downstream_column_lineage,
    validate_bound_output_types, LineageHop, ModelLineage, ProjectLineage,
};
pub use loader::{
    inject_virtual_model, load_project, load_project_with_vars, LoadedModel, LoadedProject,
};
pub use macros::{
    expand_query, expand_query_with_plugins, ExternalMacroEvaluator, MacroContext, MacroRegistry,
};
pub use plan::{
    build_dry_run_plan, build_dry_run_plan_with_options, build_dry_run_plan_with_plugins,
    parse_batch_size_secs, ExecutionPlan, FullRefreshStep, IntervalBatchStep, PhysicalTarget,
    PlanOptions, PlanStep, PlannedColumn, PlannedModel, WriteSemantics,
};
pub use proto_schema::{
    sync_catalog_from_proto_dir, sync_catalog_from_proto_dirs, sync_catalog_from_proto_sources,
    ProtoCatalogSyncOptions,
};
pub use render::{render_plan_sql, RenderedStepSql};
pub use seed::{parse_csv_seed, render_seed_insert_sql, resolve_seed_path, SeedData};
