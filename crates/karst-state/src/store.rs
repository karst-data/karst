//! `StateStore` trait and `SqliteStateStore` with epoch fencing & watermark invariants.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::path::Path;

use crate::intervals::{IntervalSet, TimeInterval};
use crate::schema::SCHEMA_SQL;
use crate::sqlite_ffi::{SqliteConn, StepStatus};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StateError {
    EpochMismatch {
        env: String,
        expected: i64,
        actual: i64,
    },
    NotFound(String),
    WatermarkViolation(String),
    Db(String),
}

impl fmt::Display for StateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EpochMismatch {
                env,
                expected,
                actual,
            } => write!(
                f,
                "environment `{env}` epoch mismatch: expected {expected}, found {actual}"
            ),
            Self::NotFound(msg) => write!(f, "not found: {msg}"),
            Self::WatermarkViolation(msg) => write!(f, "watermark invariant violation: {msg}"),
            Self::Db(msg) => write!(f, "state db error: {msg}"),
        }
    }
}

impl std::error::Error for StateError {}

impl From<String> for StateError {
    fn from(value: String) -> Self {
        Self::Db(value)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotRecord {
    pub snapshot_id: String,
    pub model_name: String,
    pub data_hash: String,
    pub physical_hash: String,
    pub meta_hash: String,
    pub storage_kind: String,
    pub physical_targets_json: String,
    pub schema_json: String,
    pub upstream_ids_json: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvironmentRecord {
    pub env_name: String,
    pub env_epoch: i64,
    pub active_plan_id: Option<String>,
    pub expires_at: Option<i64>,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvBindingRecord {
    pub env_name: String,
    pub model_name: String,
    pub snapshot_id: String,
    pub virtual_ref: String,
    pub view_cutoff_ts: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanRecord {
    pub plan_id: String,
    pub env_name: String,
    pub base_env_epoch: i64,
    pub status: String,
    pub plan_json: String,
    pub catalog_snapshot_json: String,
    pub temporal_workflow_id: Option<String>,
    pub created_at: i64,
    pub completed_at: Option<i64>,
}

pub trait StateStore {
    fn put_snapshot(&self, snap: &SnapshotRecord) -> Result<(), StateError>;
    fn get_snapshot(&self, snapshot_id: &str) -> Result<Option<SnapshotRecord>, StateError>;
    fn get_environment(&self, env_name: &str) -> Result<Option<EnvironmentRecord>, StateError>;
    fn list_environments(&self) -> Result<Vec<EnvironmentRecord>, StateError>;
    fn expire_environment(
        &self,
        env_name: &str,
        expires_at: i64,
        now_ts: i64,
    ) -> Result<(), StateError>;
    fn get_environment_bindings(&self, env_name: &str)
        -> Result<Vec<EnvBindingRecord>, StateError>;
    fn record_plan(&self, plan: &PlanRecord) -> Result<(), StateError>;
    fn get_plan(&self, plan_id: &str) -> Result<Option<PlanRecord>, StateError>;
    fn list_plans(&self, env_name: &str, limit: usize) -> Result<Vec<PlanRecord>, StateError>;
    fn get_intervals(&self, snapshot_id: &str, tier: &str) -> Result<IntervalSet, StateError>;
    fn record_intervals(
        &self,
        snapshot_id: &str,
        tier: &str,
        new_intervals: &[TimeInterval],
        plan_id: &str,
        now_ts: i64,
    ) -> Result<IntervalSet, StateError>;
    fn promote_environment(
        &self,
        env_name: &str,
        expected_epoch: i64,
        plan_id: &str,
        bindings: &[EnvBindingRecord],
        expires_at: Option<i64>,
        now_ts: i64,
    ) -> Result<i64, StateError>;
    fn can_evict_hot_partitions(
        &self,
        env_name: &str,
        model_name: &str,
        before_ts: i64,
    ) -> Result<(), StateError>;
    fn find_gc_candidates(
        &self,
        keep_recent_plans: usize,
        now_ts: i64,
    ) -> Result<Vec<SnapshotRecord>, StateError>;
    fn set_snapshot_change_meta(
        &self,
        snapshot_id: &str,
        change_category: &str,
        parent_snapshot_id: Option<&str>,
    ) -> Result<(), StateError>;
    fn get_snapshot_change_meta(
        &self,
        snapshot_id: &str,
    ) -> Result<(Option<String>, Option<String>), StateError>;
    fn carry_forward_intervals(
        &self,
        from_snapshot_id: &str,
        to_snapshot_id: &str,
        tier: &str,
        plan_id: &str,
        filled_at: i64,
    ) -> Result<usize, StateError>;
    fn set_snapshot_storage_header(
        &self,
        snapshot_id: &str,
        storage_header_sql: &str,
    ) -> Result<(), StateError>;
    fn get_snapshot_storage_header(&self, snapshot_id: &str) -> Result<Option<String>, StateError>;
}

pub struct SqliteStateStore {
    conn: SqliteConn,
}

impl SqliteStateStore {
    pub fn open(path: &Path) -> Result<Self, StateError> {
        let path_str = path
            .to_str()
            .ok_or_else(|| StateError::Db("non-UTF-8 state path".to_string()))?;
        let conn = SqliteConn::open(path_str)?;
        conn.exec_batch("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON;")?;
        conn.exec_batch(SCHEMA_SQL)?;
        ensure_sqlite_v2_columns(&conn)?;
        Ok(Self { conn })
    }

    pub fn open_in_memory() -> Result<Self, StateError> {
        let conn = SqliteConn::open_in_memory()?;
        conn.exec_batch("PRAGMA foreign_keys = ON;")?;
        conn.exec_batch(SCHEMA_SQL)?;
        ensure_sqlite_v2_columns(&conn)?;
        Ok(Self { conn })
    }

    pub fn schema_version(&self) -> Result<i64, StateError> {
        let mut stmt = self
            .conn
            .prepare("SELECT COALESCE(MAX(version), 0) FROM karst_schema_migrations")?;
        if stmt.step()? == StepStatus::Row {
            Ok(stmt.col_i64(0))
        } else {
            Ok(0)
        }
    }

    fn load_intervals_on(
        conn: &SqliteConn,
        snapshot_id: &str,
        tier: &str,
    ) -> Result<IntervalSet, StateError> {
        let mut stmt = conn.prepare(
            "SELECT start_ts, end_ts FROM intervals WHERE snapshot_id = ?1 AND tier = ?2 ORDER BY start_ts ASC",
        )?;
        stmt.bind_text(1, snapshot_id)?;
        stmt.bind_text(2, tier)?;
        let mut ranges = Vec::new();
        while stmt.step()? == StepStatus::Row {
            if let Some(iv) = TimeInterval::new(stmt.col_i64(0), stmt.col_i64(1)) {
                ranges.push(iv);
            }
        }
        Ok(IntervalSet::from_ranges(ranges))
    }
}

impl StateStore for SqliteStateStore {
    fn put_snapshot(&self, snap: &SnapshotRecord) -> Result<(), StateError> {
        let mut stmt = self.conn.prepare(
            "INSERT INTO snapshots \
             (snapshot_id, model_name, data_hash, physical_hash, meta_hash, storage_kind, physical_targets_json, schema_json, upstream_ids_json, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10) \
             ON CONFLICT(snapshot_id) DO UPDATE SET \
               model_name = CASE WHEN excluded.model_name != '' THEN excluded.model_name ELSE snapshots.model_name END, \
               data_hash = CASE WHEN excluded.data_hash != '' THEN excluded.data_hash ELSE snapshots.data_hash END, \
               physical_hash = CASE WHEN excluded.physical_hash != '' THEN excluded.physical_hash ELSE snapshots.physical_hash END, \
               meta_hash = CASE WHEN excluded.meta_hash != '' THEN excluded.meta_hash ELSE snapshots.meta_hash END, \
               storage_kind = CASE WHEN excluded.storage_kind != '' THEN excluded.storage_kind ELSE snapshots.storage_kind END, \
               physical_targets_json = CASE WHEN excluded.physical_targets_json != '' THEN excluded.physical_targets_json ELSE snapshots.physical_targets_json END, \
               schema_json = CASE WHEN excluded.schema_json != '' THEN excluded.schema_json ELSE snapshots.schema_json END, \
               upstream_ids_json = CASE WHEN excluded.upstream_ids_json != '' THEN excluded.upstream_ids_json ELSE snapshots.upstream_ids_json END",
        )?;
        stmt.bind_text(1, &snap.snapshot_id)?;
        stmt.bind_text(2, &snap.model_name)?;
        stmt.bind_text(3, &snap.data_hash)?;
        stmt.bind_text(4, &snap.physical_hash)?;
        stmt.bind_text(5, &snap.meta_hash)?;
        stmt.bind_text(6, &snap.storage_kind)?;
        stmt.bind_text(7, &snap.physical_targets_json)?;
        stmt.bind_text(8, &snap.schema_json)?;
        stmt.bind_text(9, &snap.upstream_ids_json)?;
        stmt.bind_i64(10, snap.created_at)?;
        stmt.step()?;
        Ok(())
    }

    fn get_snapshot(&self, snapshot_id: &str) -> Result<Option<SnapshotRecord>, StateError> {
        let mut stmt = self.conn.prepare(
            "SELECT snapshot_id, model_name, data_hash, physical_hash, meta_hash, storage_kind, \
             physical_targets_json, schema_json, upstream_ids_json, created_at \
             FROM snapshots WHERE snapshot_id = ?1",
        )?;
        stmt.bind_text(1, snapshot_id)?;
        if stmt.step()? == StepStatus::Row {
            Ok(Some(SnapshotRecord {
                snapshot_id: stmt.col_text(0),
                model_name: stmt.col_text(1),
                data_hash: stmt.col_text(2),
                physical_hash: stmt.col_text(3),
                meta_hash: stmt.col_text(4),
                storage_kind: stmt.col_text(5),
                physical_targets_json: stmt.col_text(6),
                schema_json: stmt.col_text(7),
                upstream_ids_json: stmt.col_text(8),
                created_at: stmt.col_i64(9),
            }))
        } else {
            Ok(None)
        }
    }

    fn get_environment(&self, env_name: &str) -> Result<Option<EnvironmentRecord>, StateError> {
        let mut stmt = self.conn.prepare(
            "SELECT env_name, env_epoch, active_plan_id, expires_at, updated_at \
             FROM environments WHERE env_name = ?1",
        )?;
        stmt.bind_text(1, env_name)?;
        if stmt.step()? == StepStatus::Row {
            Ok(Some(EnvironmentRecord {
                env_name: stmt.col_text(0),
                env_epoch: stmt.col_i64(1),
                active_plan_id: stmt.col_opt_text(2),
                expires_at: stmt.col_opt_i64(3),
                updated_at: stmt.col_i64(4),
            }))
        } else {
            Ok(None)
        }
    }

    fn list_environments(&self) -> Result<Vec<EnvironmentRecord>, StateError> {
        let mut stmt = self.conn.prepare(
            "SELECT env_name, env_epoch, active_plan_id, expires_at, updated_at \
             FROM environments ORDER BY env_name ASC",
        )?;
        let mut out = Vec::new();
        while stmt.step()? == StepStatus::Row {
            out.push(EnvironmentRecord {
                env_name: stmt.col_text(0),
                env_epoch: stmt.col_i64(1),
                active_plan_id: stmt.col_opt_text(2),
                expires_at: stmt.col_opt_i64(3),
                updated_at: stmt.col_i64(4),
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
        let mut stmt = self.conn.prepare(
            "UPDATE environments SET expires_at = ?1, updated_at = ?2 WHERE env_name = ?3",
        )?;
        stmt.bind_i64(1, expires_at)?;
        stmt.bind_i64(2, now_ts)?;
        stmt.bind_text(3, env_name)?;
        stmt.step()?;
        Ok(())
    }

    fn get_environment_bindings(
        &self,
        env_name: &str,
    ) -> Result<Vec<EnvBindingRecord>, StateError> {
        let mut stmt = self.conn.prepare(
            "SELECT env_name, model_name, snapshot_id, virtual_ref, view_cutoff_ts \
             FROM environment_bindings WHERE env_name = ?1 ORDER BY model_name ASC",
        )?;
        stmt.bind_text(1, env_name)?;
        let mut out = Vec::new();
        while stmt.step()? == StepStatus::Row {
            out.push(EnvBindingRecord {
                env_name: stmt.col_text(0),
                model_name: stmt.col_text(1),
                snapshot_id: stmt.col_text(2),
                virtual_ref: stmt.col_text(3),
                view_cutoff_ts: stmt.col_opt_i64(4),
            });
        }
        Ok(out)
    }

    fn record_plan(&self, plan: &PlanRecord) -> Result<(), StateError> {
        let mut stmt = self.conn.prepare(
            "INSERT OR REPLACE INTO plans \
             (plan_id, env_name, base_env_epoch, status, plan_json, catalog_snapshot_json, temporal_workflow_id, created_at, completed_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )?;
        stmt.bind_text(1, &plan.plan_id)?;
        stmt.bind_text(2, &plan.env_name)?;
        stmt.bind_i64(3, plan.base_env_epoch)?;
        stmt.bind_text(4, &plan.status)?;
        stmt.bind_text(5, &plan.plan_json)?;
        stmt.bind_text(6, &plan.catalog_snapshot_json)?;
        stmt.bind_opt_text(7, plan.temporal_workflow_id.as_deref())?;
        stmt.bind_i64(8, plan.created_at)?;
        stmt.bind_opt_i64(9, plan.completed_at)?;
        stmt.step()?;
        Ok(())
    }

    fn get_plan(&self, plan_id: &str) -> Result<Option<PlanRecord>, StateError> {
        let mut stmt = self.conn.prepare(
            "SELECT plan_id, env_name, base_env_epoch, status, plan_json, catalog_snapshot_json, \
             temporal_workflow_id, created_at, completed_at \
             FROM plans WHERE plan_id = ?1",
        )?;
        stmt.bind_text(1, plan_id)?;
        if stmt.step()? == StepStatus::Row {
            Ok(Some(PlanRecord {
                plan_id: stmt.col_text(0),
                env_name: stmt.col_text(1),
                base_env_epoch: stmt.col_i64(2),
                status: stmt.col_text(3),
                plan_json: stmt.col_text(4),
                catalog_snapshot_json: stmt.col_text(5),
                temporal_workflow_id: stmt.col_opt_text(6),
                created_at: stmt.col_i64(7),
                completed_at: stmt.col_opt_i64(8),
            }))
        } else {
            Ok(None)
        }
    }

    fn list_plans(&self, env_name: &str, limit: usize) -> Result<Vec<PlanRecord>, StateError> {
        let mut stmt = self.conn.prepare(
            "SELECT plan_id, env_name, base_env_epoch, status, plan_json, catalog_snapshot_json, \
             temporal_workflow_id, created_at, completed_at \
             FROM plans WHERE env_name = ?1 \
             ORDER BY created_at DESC, base_env_epoch DESC, plan_id DESC LIMIT ?2",
        )?;
        stmt.bind_text(1, env_name)?;
        stmt.bind_i64(2, limit as i64)?;
        let mut out = Vec::new();
        while stmt.step()? == StepStatus::Row {
            out.push(PlanRecord {
                plan_id: stmt.col_text(0),
                env_name: stmt.col_text(1),
                base_env_epoch: stmt.col_i64(2),
                status: stmt.col_text(3),
                plan_json: stmt.col_text(4),
                catalog_snapshot_json: stmt.col_text(5),
                temporal_workflow_id: stmt.col_opt_text(6),
                created_at: stmt.col_i64(7),
                completed_at: stmt.col_opt_i64(8),
            });
        }
        Ok(out)
    }

    fn get_intervals(&self, snapshot_id: &str, tier: &str) -> Result<IntervalSet, StateError> {
        Self::load_intervals_on(&self.conn, snapshot_id, tier)
    }

    fn record_intervals(
        &self,
        snapshot_id: &str,
        tier: &str,
        new_intervals: &[TimeInterval],
        plan_id: &str,
        now_ts: i64,
    ) -> Result<IntervalSet, StateError> {
        self.conn.with_transaction(|conn| {
            let existing = Self::load_intervals_on(conn, snapshot_id, tier)?;
            let incoming = IntervalSet::from_ranges(new_intervals.to_vec());
            let merged = existing.union(&incoming);

            {
                let mut del = conn.prepare(
                    "DELETE FROM intervals WHERE snapshot_id = ?1 AND tier = ?2",
                )?;
                del.bind_text(1, snapshot_id)?;
                del.bind_text(2, tier)?;
                del.step()?;
            }

            for iv in merged.ranges() {
                let mut ins = conn.prepare(
                    "INSERT INTO intervals (snapshot_id, tier, start_ts, end_ts, plan_id, filled_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                )?;
                ins.bind_text(1, snapshot_id)?;
                ins.bind_text(2, tier)?;
                ins.bind_i64(3, iv.start_ts)?;
                ins.bind_i64(4, iv.end_ts)?;
                ins.bind_text(5, plan_id)?;
                ins.bind_i64(6, now_ts)?;
                ins.step()?;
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
        self.conn.with_transaction(|conn| {
            let current_epoch = {
                let mut stmt = conn
                    .prepare("SELECT env_epoch FROM environments WHERE env_name = ?1")?;
                stmt.bind_text(1, env_name)?;
                if stmt.step()? == StepStatus::Row {
                    stmt.col_i64(0)
                } else {
                    0
                }
            };

            if current_epoch != expected_epoch {
                return Err(StateError::EpochMismatch {
                    env: env_name.to_string(),
                    expected: expected_epoch,
                    actual: current_epoch,
                });
            }

            // Read existing cutoffs before replacing bindings to enforce HYBRID_TIERED invariant #1
            let mut old_cutoffs: BTreeMap<String, Option<i64>> = BTreeMap::new();
            {
                let mut stmt = conn.prepare(
                    "SELECT model_name, view_cutoff_ts FROM environment_bindings WHERE env_name = ?1",
                )?;
                stmt.bind_text(1, env_name)?;
                while stmt.step()? == StepStatus::Row {
                    old_cutoffs.insert(stmt.col_text(0), stmt.col_opt_i64(1));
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
            {
                let mut up = conn.prepare(
                    "INSERT INTO environments (env_name, env_epoch, active_plan_id, expires_at, updated_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5) \
                     ON CONFLICT(env_name) DO UPDATE SET \
                       env_epoch = excluded.env_epoch, \
                       active_plan_id = excluded.active_plan_id, \
                       expires_at = excluded.expires_at, \
                       updated_at = excluded.updated_at",
                )?;
                up.bind_text(1, env_name)?;
                up.bind_i64(2, next_epoch)?;
                up.bind_text(3, plan_id)?;
                up.bind_opt_i64(4, expires_at)?;
                up.bind_i64(5, now_ts)?;
                up.step()?;
            }

            {
                let mut del = conn.prepare(
                    "DELETE FROM environment_bindings WHERE env_name = ?1",
                )?;
                del.bind_text(1, env_name)?;
                del.step()?;
            }

            for b in bindings {
                let mut ins = conn.prepare(
                    "INSERT INTO environment_bindings (env_name, model_name, snapshot_id, virtual_ref, view_cutoff_ts) \
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                )?;
                ins.bind_text(1, env_name)?;
                ins.bind_text(2, &b.model_name)?;
                ins.bind_text(3, &b.snapshot_id)?;
                ins.bind_text(4, &b.virtual_ref)?;
                ins.bind_opt_i64(5, b.view_cutoff_ts)?;
                ins.step()?;
            }

            {
                let mut upd_plan = conn.prepare(
                    "UPDATE plans SET status = 'applied', completed_at = ?1 WHERE plan_id = ?2",
                )?;
                upd_plan.bind_i64(1, now_ts)?;
                upd_plan.bind_text(2, plan_id)?;
                upd_plan.step()?;
            }

            Ok(next_epoch)
        })
    }

    fn can_evict_hot_partitions(
        &self,
        env_name: &str,
        model_name: &str,
        before_ts: i64,
    ) -> Result<(), StateError> {
        let mut stmt = self.conn.prepare(
            "SELECT snapshot_id, view_cutoff_ts FROM environment_bindings WHERE env_name = ?1 AND model_name = ?2",
        )?;
        stmt.bind_text(1, env_name)?;
        stmt.bind_text(2, model_name)?;

        if stmt.step()? != StepStatus::Row {
            return Err(StateError::NotFound(format!(
                "binding `{env_name}`.`{model_name}`"
            )));
        }

        let snapshot_id = stmt.col_text(0);
        let cutoff = stmt.col_opt_i64(1).ok_or_else(|| {
            StateError::WatermarkViolation(format!(
                "model `{model_name}` in `{env_name}` has no view_cutoff_ts"
            ))
        })?;

        if before_ts > cutoff {
            return Err(StateError::WatermarkViolation(format!(
                "cannot evict hot partitions before {before_ts}: exceeds view_cutoff_ts ({cutoff})"
            )));
        }

        let cold = Self::load_intervals_on(&self.conn, &snapshot_id, "cold")?;
        let covered_to_before = cold
            .ranges()
            .iter()
            .any(|r| r.start_ts < before_ts && r.end_ts >= before_ts);
        if !covered_to_before {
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
        let mut pinned_ids: BTreeSet<String> = BTreeSet::new();

        // 1. Pin all snapshots referenced by non-expired environments
        {
            let mut stmt = self.conn.prepare(
                "SELECT eb.snapshot_id \
                 FROM environment_bindings eb \
                 JOIN environments e ON eb.env_name = e.env_name \
                 WHERE e.expires_at IS NULL OR e.expires_at > ?1",
            )?;
            stmt.bind_i64(1, now_ts)?;
            while stmt.step()? == StepStatus::Row {
                pinned_ids.insert(stmt.col_text(0));
            }
        }

        // 2. Pin snapshots mentioned in the most recent N applied plans (for rollback retention)
        let mut recent_plan_jsons = Vec::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT plan_json FROM plans WHERE status = 'applied' ORDER BY completed_at DESC, created_at DESC LIMIT ?1",
            )?;
            stmt.bind_i64(1, keep_recent_plans as i64)?;
            while stmt.step()? == StepStatus::Row {
                recent_plan_jsons.push(stmt.col_text(0));
            }
        }

        let mut all_snaps = Vec::new();
        {
            let mut stmt = self.conn.prepare(
                "SELECT snapshot_id, model_name, data_hash, physical_hash, meta_hash, storage_kind, \
                 physical_targets_json, schema_json, upstream_ids_json, created_at \
                 FROM snapshots ORDER BY created_at ASC",
            )?;
            while stmt.step()? == StepStatus::Row {
                all_snaps.push(SnapshotRecord {
                    snapshot_id: stmt.col_text(0),
                    model_name: stmt.col_text(1),
                    data_hash: stmt.col_text(2),
                    physical_hash: stmt.col_text(3),
                    meta_hash: stmt.col_text(4),
                    storage_kind: stmt.col_text(5),
                    physical_targets_json: stmt.col_text(6),
                    schema_json: stmt.col_text(7),
                    upstream_ids_json: stmt.col_text(8),
                    created_at: stmt.col_i64(9),
                });
            }
        }

        let candidates = all_snaps
            .into_iter()
            .filter(|snap| {
                if pinned_ids.contains(&snap.snapshot_id) {
                    return false;
                }
                !recent_plan_jsons
                    .iter()
                    .any(|pj| pj.contains(&snap.snapshot_id))
            })
            .collect();

        Ok(candidates)
    }

    fn set_snapshot_change_meta(
        &self,
        snapshot_id: &str,
        change_category: &str,
        parent_snapshot_id: Option<&str>,
    ) -> Result<(), StateError> {
        let mut stmt = self.conn.prepare(
            "UPDATE snapshots SET change_category = ?1, parent_snapshot_id = ?2 WHERE snapshot_id = ?3",
        )?;
        stmt.bind_text(1, change_category)?;
        stmt.bind_opt_text(2, parent_snapshot_id)?;
        stmt.bind_text(3, snapshot_id)?;
        stmt.step()?;
        Ok(())
    }

    fn get_snapshot_change_meta(
        &self,
        snapshot_id: &str,
    ) -> Result<(Option<String>, Option<String>), StateError> {
        let mut stmt = self.conn.prepare(
            "SELECT change_category, parent_snapshot_id FROM snapshots WHERE snapshot_id = ?1",
        )?;
        stmt.bind_text(1, snapshot_id)?;
        if stmt.step()? == StepStatus::Row {
            Ok((stmt.col_opt_text(0), stmt.col_opt_text(1)))
        } else {
            Ok((None, None))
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
        let prev = Self::load_intervals_on(&self.conn, from_snapshot_id, tier)?;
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
        let mut stmt = self
            .conn
            .prepare("UPDATE snapshots SET storage_header_sql = ?1 WHERE snapshot_id = ?2")?;
        stmt.bind_text(1, storage_header_sql)?;
        stmt.bind_text(2, snapshot_id)?;
        stmt.step()?;
        Ok(())
    }

    fn get_snapshot_storage_header(&self, snapshot_id: &str) -> Result<Option<String>, StateError> {
        let mut stmt = self
            .conn
            .prepare("SELECT storage_header_sql FROM snapshots WHERE snapshot_id = ?1")?;
        stmt.bind_text(1, snapshot_id)?;
        if stmt.step()? == StepStatus::Row {
            Ok(stmt.col_opt_text(0))
        } else {
            Ok(None)
        }
    }
}

fn ensure_sqlite_v2_columns(conn: &SqliteConn) -> Result<(), StateError> {
    let has_col = |table: &str, col: &str| -> Result<bool, StateError> {
        let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
        while stmt.step()? == StepStatus::Row {
            if stmt.col_text(1).eq_ignore_ascii_case(col) {
                return Ok(true);
            }
        }
        Ok(false)
    };
    if !has_col("snapshots", "change_category")? {
        conn.exec_batch("ALTER TABLE snapshots ADD COLUMN change_category TEXT;")?;
    }
    if !has_col("snapshots", "parent_snapshot_id")? {
        conn.exec_batch("ALTER TABLE snapshots ADD COLUMN parent_snapshot_id TEXT;")?;
    }
    if !has_col("snapshots", "storage_header_sql")? {
        conn.exec_batch("ALTER TABLE snapshots ADD COLUMN storage_header_sql TEXT;")?;
    }
    if !has_col("environment_bindings", "physical_table_override")? {
        conn.exec_batch(
            "ALTER TABLE environment_bindings ADD COLUMN physical_table_override TEXT;",
        )?;
    }
    Ok(())
}
