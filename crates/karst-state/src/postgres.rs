//! PostgreSQL `StateStore` implementation sharing the exact 5-table schema with SQLite.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use crate::intervals::{IntervalSet, TimeInterval};
use crate::pg_wire::{pg_opt_i64, pg_opt_str, pg_quote_str, PgConfig, PgConn};
use crate::store::{
    EnvBindingRecord, EnvironmentRecord, PlanRecord, SnapshotRecord, StateError, StateStore,
};

pub const PG_SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS karst_schema_migrations (
    version               INTEGER PRIMARY KEY,
    applied_at            BIGINT NOT NULL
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
    created_at            BIGINT NOT NULL,
    change_category       TEXT,
    parent_snapshot_id    TEXT,
    storage_header_sql    TEXT
);

CREATE TABLE IF NOT EXISTS environments (
    env_name              TEXT PRIMARY KEY,
    env_epoch             BIGINT NOT NULL DEFAULT 0,
    active_plan_id        TEXT,
    expires_at            BIGINT,
    updated_at            BIGINT NOT NULL
);

CREATE TABLE IF NOT EXISTS environment_bindings (
    env_name                TEXT NOT NULL,
    model_name              TEXT NOT NULL,
    snapshot_id             TEXT NOT NULL REFERENCES snapshots(snapshot_id),
    virtual_ref             TEXT NOT NULL,
    view_cutoff_ts          BIGINT,
    physical_table_override TEXT,
    PRIMARY KEY (env_name, model_name)
);

CREATE TABLE IF NOT EXISTS intervals (
    snapshot_id           TEXT NOT NULL REFERENCES snapshots(snapshot_id),
    tier                  TEXT NOT NULL DEFAULT 'primary',
    start_ts              BIGINT NOT NULL,
    end_ts                BIGINT NOT NULL,
    plan_id               TEXT NOT NULL,
    filled_at             BIGINT NOT NULL,
    PRIMARY KEY (snapshot_id, tier, start_ts, end_ts)
);

CREATE TABLE IF NOT EXISTS plans (
    plan_id               TEXT PRIMARY KEY,
    env_name              TEXT NOT NULL,
    base_env_epoch        BIGINT NOT NULL,
    status                TEXT NOT NULL,
    plan_json             TEXT NOT NULL,
    catalog_snapshot_json TEXT NOT NULL,
    temporal_workflow_id  TEXT,
    created_at            BIGINT NOT NULL,
    completed_at          BIGINT
);

ALTER TABLE snapshots ADD COLUMN IF NOT EXISTS change_category TEXT;
ALTER TABLE snapshots ADD COLUMN IF NOT EXISTS parent_snapshot_id TEXT;
ALTER TABLE snapshots ADD COLUMN IF NOT EXISTS storage_header_sql TEXT;
ALTER TABLE environment_bindings ADD COLUMN IF NOT EXISTS physical_table_override TEXT;
INSERT INTO karst_schema_migrations (version, applied_at) VALUES (1, 0) ON CONFLICT (version) DO NOTHING;
INSERT INTO karst_schema_migrations (version, applied_at) VALUES (2, 0) ON CONFLICT (version) DO NOTHING;
"#;

pub struct PostgresStateStore {
    conn: RefCell<PgConn>,
}

impl PostgresStateStore {
    pub fn connect(cfg: &PgConfig) -> Result<Self, StateError> {
        let mut conn = PgConn::connect(cfg).map_err(StateError::Db)?;
        conn.exec(PG_SCHEMA_SQL).map_err(StateError::Db)?;
        Ok(Self {
            conn: RefCell::new(conn),
        })
    }

    pub fn schema_version(&self) -> Result<i64, StateError> {
        let res = self
            .conn
            .borrow_mut()
            .query("SELECT COALESCE(MAX(version), 0) FROM karst_schema_migrations")
            .map_err(StateError::Db)?;
        let version = res
            .rows
            .first()
            .and_then(|r| r.first())
            .and_then(|c| c.as_deref())
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(0);
        Ok(version)
    }

    fn load_intervals_on(
        conn: &mut PgConn,
        snapshot_id: &str,
        tier: &str,
    ) -> Result<IntervalSet, StateError> {
        let sql = format!(
            "SELECT start_ts, end_ts FROM intervals WHERE snapshot_id = {} AND tier = {} ORDER BY start_ts ASC",
            pg_quote_str(snapshot_id),
            pg_quote_str(tier)
        );
        let res = conn.query(&sql).map_err(StateError::Db)?;
        let mut ranges = Vec::with_capacity(res.rows.len());
        for row in &res.rows {
            if let (Some(s), Some(e)) = (
                row.first()
                    .and_then(|c| c.as_deref())
                    .and_then(|v| v.parse().ok()),
                row.get(1)
                    .and_then(|c| c.as_deref())
                    .and_then(|v| v.parse().ok()),
            ) {
                if let Some(iv) = TimeInterval::new(s, e) {
                    ranges.push(iv);
                }
            }
        }
        Ok(IntervalSet::from_ranges(ranges))
    }

    fn with_tx<T, F>(&self, f: F) -> Result<T, StateError>
    where
        F: FnOnce(&mut PgConn) -> Result<T, StateError>,
    {
        let mut conn = self.conn.borrow_mut();
        conn.exec("BEGIN").map_err(StateError::Db)?;
        match f(&mut conn) {
            Ok(v) => {
                conn.exec("COMMIT").map_err(StateError::Db)?;
                Ok(v)
            }
            Err(err) => {
                let _ = conn.exec("ROLLBACK");
                Err(err)
            }
        }
    }
}

impl StateStore for PostgresStateStore {
    fn put_snapshot(&self, snap: &SnapshotRecord) -> Result<(), StateError> {
        let sql = format!(
            "INSERT INTO snapshots (snapshot_id, model_name, data_hash, physical_hash, meta_hash, storage_kind, physical_targets_json, schema_json, upstream_ids_json, created_at) \
             VALUES ({}, {}, {}, {}, {}, {}, {}, {}, {}, {}) \
             ON CONFLICT (snapshot_id) DO UPDATE SET \
               model_name = CASE WHEN EXCLUDED.model_name != '' THEN EXCLUDED.model_name ELSE snapshots.model_name END, \
               data_hash = CASE WHEN EXCLUDED.data_hash != '' THEN EXCLUDED.data_hash ELSE snapshots.data_hash END, \
               physical_hash = CASE WHEN EXCLUDED.physical_hash != '' THEN EXCLUDED.physical_hash ELSE snapshots.physical_hash END, \
               meta_hash = CASE WHEN EXCLUDED.meta_hash != '' THEN EXCLUDED.meta_hash ELSE snapshots.meta_hash END, \
               storage_kind = CASE WHEN EXCLUDED.storage_kind != '' THEN EXCLUDED.storage_kind ELSE snapshots.storage_kind END, \
               physical_targets_json = CASE WHEN EXCLUDED.physical_targets_json != '' THEN EXCLUDED.physical_targets_json ELSE snapshots.physical_targets_json END, \
               schema_json = CASE WHEN EXCLUDED.schema_json != '' THEN EXCLUDED.schema_json ELSE snapshots.schema_json END, \
               upstream_ids_json = CASE WHEN EXCLUDED.upstream_ids_json != '' THEN EXCLUDED.upstream_ids_json ELSE snapshots.upstream_ids_json END",
            pg_quote_str(&snap.snapshot_id),
            pg_quote_str(&snap.model_name),
            pg_quote_str(&snap.data_hash),
            pg_quote_str(&snap.physical_hash),
            pg_quote_str(&snap.meta_hash),
            pg_quote_str(&snap.storage_kind),
            pg_quote_str(&snap.physical_targets_json),
            pg_quote_str(&snap.schema_json),
            pg_quote_str(&snap.upstream_ids_json),
            snap.created_at
        );
        self.conn.borrow_mut().exec(&sql).map_err(StateError::Db)
    }

    fn get_snapshot(&self, snapshot_id: &str) -> Result<Option<SnapshotRecord>, StateError> {
        let sql = format!(
            "SELECT snapshot_id, model_name, data_hash, physical_hash, meta_hash, storage_kind, physical_targets_json, schema_json, upstream_ids_json, created_at \
             FROM snapshots WHERE snapshot_id = {}",
            pg_quote_str(snapshot_id)
        );
        let res = self.conn.borrow_mut().query(&sql).map_err(StateError::Db)?;
        let Some(row) = res.rows.first() else {
            return Ok(None);
        };
        Ok(Some(row_to_snapshot(row)?))
    }

    fn get_environment(&self, env_name: &str) -> Result<Option<EnvironmentRecord>, StateError> {
        let sql = format!(
            "SELECT env_name, env_epoch, active_plan_id, expires_at, updated_at FROM environments WHERE env_name = {}",
            pg_quote_str(env_name)
        );
        let res = self.conn.borrow_mut().query(&sql).map_err(StateError::Db)?;
        let Some(row) = res.rows.first() else {
            return Ok(None);
        };
        Ok(Some(EnvironmentRecord {
            env_name: req_col(row, 0)?,
            env_epoch: req_i64(row, 1)?,
            active_plan_id: opt_col(row, 2),
            expires_at: opt_i64(row, 3),
            updated_at: req_i64(row, 4)?,
        }))
    }

    fn list_environments(&self) -> Result<Vec<EnvironmentRecord>, StateError> {
        let res = self
            .conn
            .borrow_mut()
            .query(
                "SELECT env_name, env_epoch, active_plan_id, expires_at, updated_at \
                 FROM environments ORDER BY env_name ASC",
            )
            .map_err(StateError::Db)?;
        let mut out = Vec::with_capacity(res.rows.len());
        for row in &res.rows {
            out.push(EnvironmentRecord {
                env_name: req_col(row, 0)?,
                env_epoch: req_i64(row, 1)?,
                active_plan_id: opt_col(row, 2),
                expires_at: opt_i64(row, 3),
                updated_at: req_i64(row, 4)?,
            });
        }
        Ok(out)
    }

    fn expire_environment(
        &self,
        env_name: &str,
        expires_at: i64,
        now_ts: i64,
    ) -> Result<(), StateError> {
        if self.get_environment(env_name)?.is_none() {
            return Err(StateError::NotFound(format!("environment `{env_name}`")));
        }
        let sql = format!(
            "UPDATE environments SET expires_at = {expires_at}, updated_at = {now_ts} WHERE env_name = {}",
            pg_quote_str(env_name)
        );
        self.conn.borrow_mut().exec(&sql).map_err(StateError::Db)
    }

    fn get_environment_bindings(
        &self,
        env_name: &str,
    ) -> Result<Vec<EnvBindingRecord>, StateError> {
        let sql = format!(
            "SELECT env_name, model_name, snapshot_id, virtual_ref, view_cutoff_ts FROM environment_bindings WHERE env_name = {} ORDER BY model_name ASC",
            pg_quote_str(env_name)
        );
        let res = self.conn.borrow_mut().query(&sql).map_err(StateError::Db)?;
        let mut out = Vec::with_capacity(res.rows.len());
        for row in &res.rows {
            out.push(EnvBindingRecord {
                env_name: req_col(row, 0)?,
                model_name: req_col(row, 1)?,
                snapshot_id: req_col(row, 2)?,
                virtual_ref: req_col(row, 3)?,
                view_cutoff_ts: opt_i64(row, 4),
            });
        }
        Ok(out)
    }

    fn record_plan(&self, plan: &PlanRecord) -> Result<(), StateError> {
        let sql = format!(
            "INSERT INTO plans (plan_id, env_name, base_env_epoch, status, plan_json, catalog_snapshot_json, temporal_workflow_id, created_at, completed_at) \
             VALUES ({}, {}, {}, {}, {}, {}, {}, {}, {}) \
             ON CONFLICT (plan_id) DO UPDATE SET \
               status = EXCLUDED.status, \
               plan_json = EXCLUDED.plan_json, \
               catalog_snapshot_json = EXCLUDED.catalog_snapshot_json, \
               temporal_workflow_id = EXCLUDED.temporal_workflow_id, \
               completed_at = EXCLUDED.completed_at",
            pg_quote_str(&plan.plan_id),
            pg_quote_str(&plan.env_name),
            plan.base_env_epoch,
            pg_quote_str(&plan.status),
            pg_quote_str(&plan.plan_json),
            pg_quote_str(&plan.catalog_snapshot_json),
            pg_opt_str(plan.temporal_workflow_id.as_deref()),
            plan.created_at,
            pg_opt_i64(plan.completed_at)
        );
        self.conn.borrow_mut().exec(&sql).map_err(StateError::Db)
    }

    fn get_plan(&self, plan_id: &str) -> Result<Option<PlanRecord>, StateError> {
        let sql = format!(
            "SELECT plan_id, env_name, base_env_epoch, status, plan_json, catalog_snapshot_json, temporal_workflow_id, created_at, completed_at \
             FROM plans WHERE plan_id = {}",
            pg_quote_str(plan_id)
        );
        let res = self.conn.borrow_mut().query(&sql).map_err(StateError::Db)?;
        let Some(row) = res.rows.first() else {
            return Ok(None);
        };
        Ok(Some(PlanRecord {
            plan_id: req_col(row, 0)?,
            env_name: req_col(row, 1)?,
            base_env_epoch: req_i64(row, 2)?,
            status: req_col(row, 3)?,
            plan_json: req_col(row, 4)?,
            catalog_snapshot_json: req_col(row, 5)?,
            temporal_workflow_id: opt_col(row, 6),
            created_at: req_i64(row, 7)?,
            completed_at: opt_i64(row, 8),
        }))
    }

    fn list_plans(&self, env_name: &str, limit: usize) -> Result<Vec<PlanRecord>, StateError> {
        let sql = format!(
            "SELECT plan_id, env_name, base_env_epoch, status, plan_json, catalog_snapshot_json, temporal_workflow_id, created_at, completed_at \
             FROM plans WHERE env_name = {} \
             ORDER BY created_at DESC, base_env_epoch DESC, plan_id DESC LIMIT {limit}",
            pg_quote_str(env_name)
        );
        let res = self.conn.borrow_mut().query(&sql).map_err(StateError::Db)?;
        let mut out = Vec::with_capacity(res.rows.len());
        for row in &res.rows {
            out.push(PlanRecord {
                plan_id: req_col(row, 0)?,
                env_name: req_col(row, 1)?,
                base_env_epoch: req_i64(row, 2)?,
                status: req_col(row, 3)?,
                plan_json: req_col(row, 4)?,
                catalog_snapshot_json: req_col(row, 5)?,
                temporal_workflow_id: opt_col(row, 6),
                created_at: req_i64(row, 7)?,
                completed_at: opt_i64(row, 8),
            });
        }
        Ok(out)
    }

    fn get_intervals(&self, snapshot_id: &str, tier: &str) -> Result<IntervalSet, StateError> {
        let mut conn = self.conn.borrow_mut();
        Self::load_intervals_on(&mut conn, snapshot_id, tier)
    }

    fn record_intervals(
        &self,
        snapshot_id: &str,
        tier: &str,
        new_intervals: &[TimeInterval],
        plan_id: &str,
        now_ts: i64,
    ) -> Result<IntervalSet, StateError> {
        self.with_tx(|conn| {
            let existing = Self::load_intervals_on(conn, snapshot_id, tier)?;
            let incoming = IntervalSet::from_ranges(new_intervals.to_vec());
            let merged = existing.union(&incoming);

            let del_sql = format!(
                "DELETE FROM intervals WHERE snapshot_id = {} AND tier = {}",
                pg_quote_str(snapshot_id),
                pg_quote_str(tier)
            );
            conn.exec(&del_sql).map_err(StateError::Db)?;

            if !merged.is_empty() {
                let mut ins = String::from(
                    "INSERT INTO intervals (snapshot_id, tier, start_ts, end_ts, plan_id, filled_at) VALUES ",
                );
                for (i, iv) in merged.ranges().iter().enumerate() {
                    if i > 0 {
                        ins.push_str(", ");
                    }
                    let _ = write!(
                        ins,
                        "({}, {}, {}, {}, {}, {})",
                        pg_quote_str(snapshot_id),
                        pg_quote_str(tier),
                        iv.start_ts,
                        iv.end_ts,
                        pg_quote_str(plan_id),
                        now_ts
                    );
                }
                conn.exec(&ins).map_err(StateError::Db)?;
            }

            Ok(merged)
        })
    }

    fn promote_environment(
        &self,
        env_name: &str,
        expected_epoch: i64,
        plan_id: &str,
        bindings: &[EnvBindingRecord],
        expires_at: Option<i64>,
        now_ts: i64,
    ) -> Result<i64, StateError> {
        self.with_tx(|conn| {
            let epoch_res = conn
                .query(&format!(
                    "SELECT env_epoch FROM environments WHERE env_name = {} FOR UPDATE",
                    pg_quote_str(env_name)
                ))
                .map_err(StateError::Db)?;
            let current_epoch = epoch_res
                .rows
                .first()
                .and_then(|r| req_i64(r, 0).ok())
                .unwrap_or(0);

            if current_epoch != expected_epoch {
                return Err(StateError::EpochMismatch {
                    env: env_name.to_string(),
                    expected: expected_epoch,
                    actual: current_epoch,
                });
            }

            let cutoff_res = conn
                .query(&format!(
                    "SELECT model_name, view_cutoff_ts FROM environment_bindings WHERE env_name = {}",
                    pg_quote_str(env_name)
                ))
                .map_err(StateError::Db)?;
            let mut old_cutoffs: BTreeMap<String, Option<i64>> = BTreeMap::new();
            for row in &cutoff_res.rows {
                if let Ok(m) = req_col(row, 0) {
                    old_cutoffs.insert(m, opt_i64(row, 1));
                }
            }

            for b in bindings {
                if let Some(new_cutoff) = b.view_cutoff_ts {
                    if let Some(Some(old_cutoff)) = old_cutoffs.get(&b.model_name) {
                        if new_cutoff > *old_cutoff {
                            if let Some(req_range) = TimeInterval::new(*old_cutoff, new_cutoff) {
                                let cold = Self::load_intervals_on(conn, &b.snapshot_id, "cold")?;
                                if !cold.covers(req_range) {
                                    return Err(StateError::WatermarkViolation(format!(
                                        "cannot advance view_cutoff_ts for `{}` from {old_cutoff} to {new_cutoff} without cold Iceberg interval coverage",
                                        b.model_name
                                    )));
                                }
                            }
                        }
                    }
                }
            }

            let next_epoch = expected_epoch + 1;
            let up_sql = format!(
                "INSERT INTO environments (env_name, env_epoch, active_plan_id, expires_at, updated_at) \
                 VALUES ({}, {next_epoch}, {}, {}, {now_ts}) \
                 ON CONFLICT (env_name) DO UPDATE SET \
                   env_epoch = EXCLUDED.env_epoch, \
                   active_plan_id = EXCLUDED.active_plan_id, \
                   expires_at = EXCLUDED.expires_at, \
                   updated_at = EXCLUDED.updated_at",
                pg_quote_str(env_name),
                pg_quote_str(plan_id),
                pg_opt_i64(expires_at)
            );
            conn.exec(&up_sql).map_err(StateError::Db)?;

            conn.exec(&format!(
                "DELETE FROM environment_bindings WHERE env_name = {}",
                pg_quote_str(env_name)
            ))
            .map_err(StateError::Db)?;

            for b in bindings {
                let ins_sql = format!(
                    "INSERT INTO environment_bindings (env_name, model_name, snapshot_id, virtual_ref, view_cutoff_ts) \
                     VALUES ({}, {}, {}, {}, {})",
                    pg_quote_str(env_name),
                    pg_quote_str(&b.model_name),
                    pg_quote_str(&b.snapshot_id),
                    pg_quote_str(&b.virtual_ref),
                    pg_opt_i64(b.view_cutoff_ts)
                );
                conn.exec(&ins_sql).map_err(StateError::Db)?;
            }

            conn.exec(&format!(
                "UPDATE plans SET status = 'applied', completed_at = {now_ts} WHERE plan_id = {}",
                pg_quote_str(plan_id)
            ))
            .map_err(StateError::Db)?;

            Ok(next_epoch)
        })
    }

    fn can_evict_hot_partitions(
        &self,
        env_name: &str,
        model_name: &str,
        before_ts: i64,
    ) -> Result<(), StateError> {
        let mut conn = self.conn.borrow_mut();
        let res = conn
            .query(&format!(
                "SELECT snapshot_id, view_cutoff_ts FROM environment_bindings WHERE env_name = {} AND model_name = {}",
                pg_quote_str(env_name),
                pg_quote_str(model_name)
            ))
            .map_err(StateError::Db)?;
        let Some(row) = res.rows.first() else {
            return Err(StateError::NotFound(format!(
                "binding `{env_name}`.`{model_name}`"
            )));
        };
        let snapshot_id = req_col(row, 0)?;
        let cutoff = opt_i64(row, 1).ok_or_else(|| {
            StateError::WatermarkViolation(format!(
                "model `{model_name}` in `{env_name}` has no view_cutoff_ts"
            ))
        })?;

        if before_ts > cutoff {
            return Err(StateError::WatermarkViolation(format!(
                "cannot evict hot partitions before {before_ts}: exceeds view_cutoff_ts ({cutoff})"
            )));
        }

        let cold = Self::load_intervals_on(&mut conn, &snapshot_id, "cold")?;
        let covered = cold
            .ranges()
            .iter()
            .any(|r| r.start_ts < before_ts && r.end_ts >= before_ts);
        if !covered {
            return Err(StateError::WatermarkViolation(format!(
                "cannot evict hot partitions for `{model_name}` before {before_ts}: cold Iceberg intervals do not cover up to {before_ts}"
            )));
        }
        Ok(())
    }

    fn find_gc_candidates(
        &self,
        keep_recent_plans: usize,
        now_ts: i64,
    ) -> Result<Vec<SnapshotRecord>, StateError> {
        let mut conn = self.conn.borrow_mut();
        let pinned_res = conn
            .query(&format!(
                "SELECT eb.snapshot_id \
                 FROM environment_bindings eb \
                 JOIN environments e ON eb.env_name = e.env_name \
                 WHERE e.expires_at IS NULL OR e.expires_at > {now_ts}"
            ))
            .map_err(StateError::Db)?;
        let mut pinned_ids = BTreeSet::new();
        for row in &pinned_res.rows {
            if let Ok(id) = req_col(row, 0) {
                pinned_ids.insert(id);
            }
        }

        let plans_res = conn
            .query(&format!(
                "SELECT plan_json FROM plans WHERE status = 'applied' ORDER BY completed_at DESC, created_at DESC LIMIT {keep_recent_plans}"
            ))
            .map_err(StateError::Db)?;
        let recent_plan_jsons: Vec<String> = plans_res
            .rows
            .iter()
            .filter_map(|r| req_col(r, 0).ok())
            .collect();

        let snaps_res = conn
            .query(
                "SELECT snapshot_id, model_name, data_hash, physical_hash, meta_hash, storage_kind, physical_targets_json, schema_json, upstream_ids_json, created_at \
                 FROM snapshots ORDER BY created_at ASC",
            )
            .map_err(StateError::Db)?;

        let mut candidates = Vec::new();
        for row in &snaps_res.rows {
            let snap = row_to_snapshot(row)?;
            if !pinned_ids.contains(&snap.snapshot_id)
                && !recent_plan_jsons
                    .iter()
                    .any(|pj| pj.contains(&snap.snapshot_id))
            {
                candidates.push(snap);
            }
        }
        Ok(candidates)
    }

    fn set_snapshot_change_meta(
        &self,
        snapshot_id: &str,
        change_category: &str,
        parent_snapshot_id: Option<&str>,
    ) -> Result<(), StateError> {
        let sql = format!(
            "UPDATE snapshots SET change_category = {}, parent_snapshot_id = {} WHERE snapshot_id = {}",
            pg_quote_str(change_category),
            pg_opt_str(parent_snapshot_id),
            pg_quote_str(snapshot_id)
        );
        self.conn.borrow_mut().exec(&sql).map_err(StateError::Db)?;
        Ok(())
    }

    fn get_snapshot_change_meta(
        &self,
        snapshot_id: &str,
    ) -> Result<(Option<String>, Option<String>), StateError> {
        let sql = format!(
            "SELECT change_category, parent_snapshot_id FROM snapshots WHERE snapshot_id = {}",
            pg_quote_str(snapshot_id)
        );
        let res = self.conn.borrow_mut().query(&sql).map_err(StateError::Db)?;
        match res.rows.first() {
            Some(row) => Ok((opt_col(row, 0), opt_col(row, 1))),
            None => Ok((None, None)),
        }
    }

    fn carry_forward_intervals(
        &self,
        from_snapshot_id: &str,
        to_snapshot_id: &str,
        tier: &str,
        plan_id: &str,
        filled_at: i64,
    ) -> Result<usize, StateError> {
        let prev = {
            let mut conn = self.conn.borrow_mut();
            Self::load_intervals_on(&mut conn, from_snapshot_id, tier)?
        };
        let count = prev.ranges().len();
        if count > 0 {
            self.record_intervals(to_snapshot_id, tier, prev.ranges(), plan_id, filled_at)?;
        }
        Ok(count)
    }

    fn set_snapshot_storage_header(
        &self,
        snapshot_id: &str,
        storage_header_sql: &str,
    ) -> Result<(), StateError> {
        let sql = format!(
            "UPDATE snapshots SET storage_header_sql = {} WHERE snapshot_id = {}",
            pg_quote_str(storage_header_sql),
            pg_quote_str(snapshot_id)
        );
        self.conn.borrow_mut().exec(&sql).map_err(StateError::Db)?;
        Ok(())
    }

    fn get_snapshot_storage_header(&self, snapshot_id: &str) -> Result<Option<String>, StateError> {
        let sql = format!(
            "SELECT storage_header_sql FROM snapshots WHERE snapshot_id = {}",
            pg_quote_str(snapshot_id)
        );
        let res = self.conn.borrow_mut().query(&sql).map_err(StateError::Db)?;
        match res.rows.first() {
            Some(row) => Ok(opt_col(row, 0)),
            None => Ok(None),
        }
    }
}

fn row_to_snapshot(row: &[Option<String>]) -> Result<SnapshotRecord, StateError> {
    Ok(SnapshotRecord {
        snapshot_id: req_col(row, 0)?,
        model_name: req_col(row, 1)?,
        data_hash: req_col(row, 2)?,
        physical_hash: req_col(row, 3)?,
        meta_hash: req_col(row, 4)?,
        storage_kind: req_col(row, 5)?,
        physical_targets_json: req_col(row, 6)?,
        schema_json: req_col(row, 7)?,
        upstream_ids_json: req_col(row, 8)?,
        created_at: req_i64(row, 9)?,
    })
}

fn req_col(row: &[Option<String>], idx: usize) -> Result<String, StateError> {
    row.get(idx)
        .and_then(|c| c.clone())
        .ok_or_else(|| StateError::Db(format!("missing non-null Postgres column at index {idx}")))
}

fn opt_col(row: &[Option<String>], idx: usize) -> Option<String> {
    row.get(idx).and_then(|c| c.clone())
}

fn req_i64(row: &[Option<String>], idx: usize) -> Result<i64, StateError> {
    req_col(row, idx)?
        .parse::<i64>()
        .map_err(|_| StateError::Db(format!("invalid integer at Postgres column {idx}")))
}

fn opt_i64(row: &[Option<String>], idx: usize) -> Option<i64> {
    opt_col(row, idx).and_then(|v| v.parse::<i64>().ok())
}
