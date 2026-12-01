//! SQL execution trait and deterministic `MockSqlExecutor` for testing.

use std::collections::VecDeque;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<Option<String>>>,
    pub affected_rows: u64,
    pub connection_id: Option<u32>,
}

pub trait SqlExecutor {
    fn execute(&mut self, sql: &str) -> Result<QueryResult, String>;

    fn query_rows(&mut self, sql: &str) -> Result<Vec<Vec<Option<String>>>, String> {
        Ok(self.execute(sql)?.rows)
    }

    fn kill_query(&mut self, connection_id: u32) -> Result<(), String>;

    fn connection_id(&self) -> Option<u32> {
        None
    }
}

#[derive(Debug, Default)]
pub struct MockSqlExecutor {
    queued: VecDeque<Result<QueryResult, String>>,
    prefix_handlers: Vec<(String, QueryResult)>,
    executed: Vec<String>,
    killed: Vec<u32>,
    conn_id: Option<u32>,
}

impl MockSqlExecutor {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_connection_id(mut self, conn_id: u32) -> Self {
        self.conn_id = Some(conn_id);
        self
    }

    pub fn push_response(&mut self, resp: QueryResult) {
        self.queued.push_back(Ok(resp));
    }

    pub fn push_error(&mut self, err: impl Into<String>) {
        self.queued.push_back(Err(err.into()));
    }

    pub fn on_prefix(&mut self, prefix: impl Into<String>, resp: QueryResult) {
        self.prefix_handlers.push((prefix.into(), resp));
    }

    #[must_use]
    pub fn executed_sql(&self) -> &[String] {
        &self.executed
    }

    #[must_use]
    pub fn killed_ids(&self) -> &[u32] {
        &self.killed
    }
}

impl SqlExecutor for MockSqlExecutor {
    fn execute(&mut self, sql: &str) -> Result<QueryResult, String> {
        self.executed.push(sql.to_string());
        if let Some(next) = self.queued.pop_front() {
            return next;
        }
        let upper = sql.trim_start().to_ascii_uppercase();
        for (pfx, res) in &self.prefix_handlers {
            if upper.starts_with(&pfx.to_ascii_uppercase()) {
                return Ok(res.clone());
            }
        }
        Ok(QueryResult {
            connection_id: self.conn_id,
            ..QueryResult::default()
        })
    }

    fn kill_query(&mut self, connection_id: u32) -> Result<(), String> {
        self.killed.push(connection_id);
        Ok(())
    }

    fn connection_id(&self) -> Option<u32> {
        self.conn_id
    }
}
