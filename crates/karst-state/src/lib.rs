//! Persistent 5-table SQLite `StateStore` and coalesced UTC interval algebra for `karst`.

pub mod intervals;
pub mod schema;
pub mod sqlite_ffi;
pub mod store;

pub use intervals::{
    compute_missing_batches, format_utc_timestamp, parse_utc_timestamp, IntervalSet, TimeInterval,
};
pub use schema::SCHEMA_SQL;
pub use store::{
    EnvBindingRecord, EnvironmentRecord, PlanRecord, SnapshotRecord, SqliteStateStore, StateError,
    StateStore,
};
