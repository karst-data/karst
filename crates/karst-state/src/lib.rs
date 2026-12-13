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
pub use karst_net::{TlsConfig, TlsMode};
pub use pg_wire::{md5_hex, PgConfig, PgConn, PgQueryResult};
pub use postgres::{PostgresStateStore, PG_SCHEMA_SQL};
pub use schema::{CURRENT_SCHEMA_VERSION, SCHEMA_SQL};
pub use store::{
    EnvBindingRecord, EnvironmentRecord, PlanRecord, SnapshotRecord, SqliteStateStore, StateError,
    StateStore,
};

/// Open a persistent `StateStore` from a SQLite path or a `postgres://` / `postgresql://` URL.
pub fn open_state_store(spec: &str) -> Result<Box<dyn StateStore>, StateError> {
    if spec.starts_with("postgres://") || spec.starts_with("postgresql://") {
        let cfg = PgConfig::from_url(spec).map_err(StateError::Db)?;
        let store = PostgresStateStore::connect(&cfg)?;
        Ok(Box::new(store))
    } else {
        let store = SqliteStateStore::open(std::path::Path::new(spec))?;
        Ok(Box::new(store))
    }
}
