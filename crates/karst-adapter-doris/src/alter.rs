//! Async Doris `SHOW ALTER TABLE COLUMN` job poller.

use std::thread;
use std::time::Duration;

use crate::executor::SqlExecutor;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AlterJobState {
    Pending,
    WaitingTxn,
    Running,
    Finished,
    Cancelled(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AlterPollConfig {
    pub max_attempts: u32,
    pub poll_interval_ms: u64,
}

impl Default for AlterPollConfig {
    fn default() -> Self {
        Self {
            max_attempts: 60,
            poll_interval_ms: 1000,
        }
    }
}

/// Parse a `SHOW ALTER TABLE COLUMN` result row into `AlterJobState`.
pub fn parse_alter_state_row(
    columns: &[String],
    row: &[Option<String>],
) -> Result<AlterJobState, String> {
    let state_idx = columns
        .iter()
        .position(|c| c.eq_ignore_ascii_case("State"))
        .unwrap_or(9);
    let msg_idx = columns
        .iter()
        .position(|c| c.eq_ignore_ascii_case("Msg"))
        .unwrap_or(10);

    let state = row
        .get(state_idx)
        .and_then(|v| v.as_deref())
        .ok_or_else(|| "SHOW ALTER TABLE COLUMN row missing `State` column".to_string())?;
    let msg = row
        .get(msg_idx)
        .and_then(|v| v.as_deref())
        .unwrap_or("")
        .to_string();

    match state.trim().to_ascii_uppercase().as_str() {
        "PENDING" => Ok(AlterJobState::Pending),
        "WAITING_TXN" => Ok(AlterJobState::WaitingTxn),
        "RUNNING" => Ok(AlterJobState::Running),
        "FINISHED" => Ok(AlterJobState::Finished),
        "CANCELLED" => Ok(AlterJobState::Cancelled(msg)),
        other => Err(format!("unrecognized Doris ALTER state `{other}`")),
    }
}

/// Poll `SHOW ALTER TABLE COLUMN` until the latest job for `table` reaches `FINISHED` or `CANCELLED`.
pub fn poll_alter_table_column(
    exec: &mut dyn SqlExecutor,
    table: &str,
    cfg: &AlterPollConfig,
) -> Result<AlterJobState, String> {
    let query = build_show_alter_sql(table);
    for attempt in 0..cfg.max_attempts.max(1) {
        let res = exec.execute(&query)?;
        let Some(row) = res.rows.first() else {
            return Err(format!("no ALTER TABLE COLUMN job found for `{table}`"));
        };
        let state = parse_alter_state_row(&res.columns, row)?;
        match state {
            AlterJobState::Finished | AlterJobState::Cancelled(_) => return Ok(state),
            AlterJobState::Pending | AlterJobState::WaitingTxn | AlterJobState::Running => {
                if attempt + 1 < cfg.max_attempts.max(1) && cfg.poll_interval_ms > 0 {
                    thread::sleep(Duration::from_millis(cfg.poll_interval_ms));
                }
            }
        }
    }

    Err(format!(
        "timed out polling SHOW ALTER TABLE COLUMN for `{table}` after {} attempt(s)",
        cfg.max_attempts.max(1)
    ))
}

fn build_show_alter_sql(table: &str) -> String {
    let parts: Vec<&str> = table.split('.').collect();
    match parts.as_slice() {
        [db, tbl] | [_, db, tbl] | [_, _, db, tbl] => {
            format!("SHOW ALTER TABLE COLUMN FROM {db} WHERE TableName = '{tbl}' ORDER BY CreateTime DESC LIMIT 1;")
        }
        _ => {
            format!("SHOW ALTER TABLE COLUMN WHERE TableName = '{table}' ORDER BY CreateTime DESC LIMIT 1;")
        }
    }
}
