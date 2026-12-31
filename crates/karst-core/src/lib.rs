//! Core `karst` transformation engine: project loader, Tier-1 AST macro expander,
//! topological DAG & safety validators, 3-way SHA-256 fingerprinting, and dry-run `ExecutionPlan`.

pub mod atlas_hcl;
pub mod bundle;
pub mod catalog_file;
pub mod catalog_graph;
pub mod config;
pub mod contract;
pub mod contract_drift;
pub mod dag;
pub mod fingerprint;
pub mod json;
pub mod lineage;
pub mod lint;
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
pub use bundle::{
    compare_migration_versions, compile_bundle, extract_model_annotations,
    load_upstream_manifest_file, load_upstream_manifest_json, parse_retired_toml,
    transform_kind_str, write_bundle_to_dir, BundleColumn, BundleCompileOptions, BundleManifest,
    BundleObject, ColumnLineageOrigin, CompiledBundle, CompiledSqlFile, MigrationProvenance,
    ModelCatalogAnnotations, MtmvProperties, QueryRewriterFn, RetiredObject,
    TableMigrationProvenance, UpstreamManifestImport, BUNDLE_API_VERSION_V1,
};
pub use catalog_file::{parse_catalog_toml, render_catalog_toml};
pub use catalog_graph::{
    build_catalog_graph, export_openlineage_json, extract_inferred_joins, InferredJoinEdge,
    CATALOG_GRAPH_API_VERSION_V1,
};
pub use config::{
    parse_karst_toml, BundleConfig, DorisProfileConfig, EnvConfig, GravitinoProfileConfig,
    LintConfig, ProjectConfig,
};
pub use contract::{
    check_contract, parse_contract_lock_json, ContractCheckReport, ContractColumn, ContractFinding,
    ContractLock, ContractNotice, ContractObject, ContractViolationKind,
    CONTRACT_LOCK_API_VERSION_V1,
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
pub use json::{parse_json as parse_core_json, JsonValue as CoreJsonValue};
pub use lineage::{
    build_project_lineage, trace_column_lineage, trace_downstream_column_lineage,
    validate_bound_output_types, LineageHop, ModelLineage, ProjectLineage,
};
pub use lint::{
    auto_detect_tenant_schema_pattern, is_lint_diagnostic_ignored, lint_file_doris_policy,
    lint_model_doris_policy, matches_file_glob, parse_lint_rule_ignore, DorisPolicyConfig,
    LintRuleIgnore, PolicyDiagnostic,
};
pub use loader::{
    inject_virtual_model, load_project, load_project_with_cli_var_precedence,
    load_project_with_options, load_project_with_vars, LoadedModel, LoadedProject,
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
