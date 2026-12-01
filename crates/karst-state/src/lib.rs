//! Persistent 5-table SQLite & PostgreSQL `StateStore` and coalesced UTC interval algebra for `karst`.

pub mod intervals;
pub mod pg_wire;
pub mod postgres;
pub mod schema;
pub mod sqlite_ffi;
pub mod store;

pub use intervals::{
    compute_missing_batches, format_utc_timestamp, parse_utc_timestamp, IntervalSet, TimeInterval,
};
pub use pg_wire::{md5_hex, PgConfig, PgConn, PgQueryResult};
pub use postgres::{PostgresStateStore, PG_SCHEMA_SQL};
pub use schema::SCHEMA_SQL;
pub use store::{
    EnvBindingRecord, EnvironmentRecord, PlanRecord, SnapshotRecord, SqliteStateStore, StateError,
    StateStore,
};
