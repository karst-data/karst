//! Apache Doris 4.x execution adapter: MySQL wire client, Stream Load,
//! `SHOW CREATE TABLE` drift detection, `SHOW ALTER TABLE` polling, and virtual env strategies.

pub mod alter;
pub mod catalog;
pub mod drift;
pub mod executor;
pub mod mysql_wire;
pub mod stream_load;
pub mod virtual_env;

pub use alter::{parse_alter_state_row, poll_alter_table_column, AlterJobState, AlterPollConfig};
pub use catalog::{
    parse_doris_ddl_to_table_meta, sync_catalog_from_ddl_dir,
    sync_catalog_from_ddl_dir_with_options, sync_catalog_from_ddl_dirs_with_options,
    sync_catalog_from_ddl_str, sync_catalog_from_ddl_str_with_options, sync_doris_schema,
    sync_migrations_root, DdlCatalogSyncOptions,
};
pub use drift::{detect_doris_drift, detect_doris_drift_from_ddl, DriftReport, DriftStatus};
pub use executor::{MockSqlExecutor, QueryResult, SqlExecutor};
pub use karst_net::{TlsConfig, TlsMode};
pub use mysql_wire::{
    caching_sha2_password_scramble, mysql_native_password_scramble, sha1, DorisAuthMethod,
    DorisMysqlConfig, DorisMysqlExecutor,
};
pub use stream_load::{stream_load, StreamLoadConfig, StreamLoadFormat, StreamLoadResponse};
pub use virtual_env::{DorisViewEnv, IcebergBranchWapEnv, VirtualEnvBinding, VirtualEnvStrategy};
