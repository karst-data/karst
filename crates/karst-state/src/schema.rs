//! 5-table `StateStore` DDL + schema migration ledger matching `docs/ARCHITECTURE.md`.

pub const CURRENT_SCHEMA_VERSION: i64 = 2;

pub const SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS karst_schema_migrations (
    version               INTEGER PRIMARY KEY,
    applied_at            INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS snapshots (
    snapshot_id           TEXT PRIMARY KEY,
    model_name            TEXT NOT NULL,
    data_hash             TEXT NOT NULL,
    physical_hash         TEXT NOT NULL,
    meta_hash             TEXT NOT NULL,
    storage_kind          TEXT NOT NULL,
    physical_targets_json TEXT NOT NULL,
    schema_json           TEXT NOT NULL,
    upstream_ids_json     TEXT NOT NULL,
    created_at            INTEGER NOT NULL,
    change_category       TEXT,
    parent_snapshot_id    TEXT,
    storage_header_sql    TEXT
);

CREATE TABLE IF NOT EXISTS environments (
    env_name              TEXT PRIMARY KEY,
    env_epoch             INTEGER NOT NULL DEFAULT 0,
    active_plan_id        TEXT,
    expires_at            INTEGER,
    updated_at            INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS environment_bindings (
    env_name                TEXT NOT NULL,
    model_name              TEXT NOT NULL,
    snapshot_id             TEXT NOT NULL REFERENCES snapshots(snapshot_id),
    virtual_ref             TEXT NOT NULL,
    view_cutoff_ts          INTEGER,
    physical_table_override TEXT,
    PRIMARY KEY (env_name, model_name)
);

CREATE TABLE IF NOT EXISTS intervals (
    snapshot_id           TEXT NOT NULL REFERENCES snapshots(snapshot_id),
    tier                  TEXT NOT NULL DEFAULT 'primary',
    start_ts              INTEGER NOT NULL,
    end_ts                INTEGER NOT NULL,
    plan_id               TEXT NOT NULL,
    filled_at             INTEGER NOT NULL,
    PRIMARY KEY (snapshot_id, tier, start_ts, end_ts)
);

CREATE TABLE IF NOT EXISTS plans (
    plan_id               TEXT PRIMARY KEY,
    env_name              TEXT NOT NULL,
    base_env_epoch        INTEGER NOT NULL,
    status                TEXT NOT NULL,
    plan_json             TEXT NOT NULL,
    catalog_snapshot_json TEXT NOT NULL,
    temporal_workflow_id  TEXT,
    created_at            INTEGER NOT NULL,
    completed_at          INTEGER
);

INSERT OR IGNORE INTO karst_schema_migrations (version, applied_at) VALUES (1, 0);
INSERT OR IGNORE INTO karst_schema_migrations (version, applied_at) VALUES (2, 0);
"#;
