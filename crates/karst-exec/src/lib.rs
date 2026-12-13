//! `karst-exec`: Local DAG execution engine, Temporal activity `exec-step` runner,
//! SQL audit compiler/runner, and CTE-injected model unit tests.

pub mod audit;
pub mod cte_test;
pub mod local;
pub mod temporal;

pub use audit::{compile_audit_sql, run_audit, AuditOutcome};
pub use cte_test::{
    load_project_tests, load_project_tests_with_vars, parse_test_toml, render_model_test_sql,
    rewrite_query_with_mock_ctes, run_model_test, ExpectedOutput, MockInputColumn, MockInputTable,
    ModelTestSpec, TestOutcome,
};
pub use local::{
    execute_plan_locally, populate_online_alters_from_ddl_dir, populate_online_alters_live,
    populate_state_plan_options, query_attribution_comment, rollback_environment, EnvStrategyKind,
    ExecutionConfig, ExecutionReport, RollbackConfig, RollbackReport, StepExecutionLog, StepStatus,
};
pub use temporal::{
    cancel_temporal_step, cancel_temporal_step_by_tag, execute_temporal_step,
    extract_temporal_step_requests, format_connected_event, is_retry_safe, task_queue_for_step,
    TemporalStepRequest, TemporalStepResponse,
};
