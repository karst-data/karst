//! Thin, safe RAII wrapper over `libsqlite3`.

use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_int, c_void};
use std::ptr;

const SQLITE_OK: c_int = 0;
const SQLITE_ROW: c_int = 100;
const SQLITE_DONE: c_int = 101;
const SQLITE_NULL: c_int = 5;
const SQLITE_TRANSIENT: isize = -1;

#[repr(C)]
struct sqlite3 {
    _private: [u8; 0],
}

#[repr(C)]
struct sqlite3_stmt {
    _private: [u8; 0],
}

extern "C" {
    fn sqlite3_open(filename: *const c_char, pp_db: *mut *mut sqlite3) -> c_int;
    fn sqlite3_close_v2(db: *mut sqlite3) -> c_int;
    fn sqlite3_busy_timeout(db: *mut sqlite3, ms: c_int) -> c_int;
    fn sqlite3_exec(
        db: *mut sqlite3,
        sql: *const c_char,
        callback: Option<
            unsafe extern "C" fn(*mut c_void, c_int, *mut *mut c_char, *mut *mut c_char) -> c_int,
        >,
        arg: *mut c_void,
        errmsg: *mut *mut c_char,
    ) -> c_int;
    fn sqlite3_free(ptr: *mut c_void);
    fn sqlite3_errmsg(db: *mut sqlite3) -> *const c_char;
    fn sqlite3_prepare_v2(
        db: *mut sqlite3,
        z_sql: *const c_char,
        n_byte: c_int,
        pp_stmt: *mut *mut sqlite3_stmt,
        pz_tail: *mut *const c_char,
    ) -> c_int;
    fn sqlite3_step(stmt: *mut sqlite3_stmt) -> c_int;
    fn sqlite3_finalize(stmt: *mut sqlite3_stmt) -> c_int;
    fn sqlite3_bind_text(
        stmt: *mut sqlite3_stmt,
        idx: c_int,
        val: *const c_char,
        n_bytes: c_int,
        destructor: isize,
    ) -> c_int;
    fn sqlite3_bind_int64(stmt: *mut sqlite3_stmt, idx: c_int, val: i64) -> c_int;
    fn sqlite3_bind_null(stmt: *mut sqlite3_stmt, idx: c_int) -> c_int;
    fn sqlite3_column_type(stmt: *mut sqlite3_stmt, col: c_int) -> c_int;
    fn sqlite3_column_text(stmt: *mut sqlite3_stmt, col: c_int) -> *const u8;
    fn sqlite3_column_bytes(stmt: *mut sqlite3_stmt, col: c_int) -> c_int;
    fn sqlite3_column_int64(stmt: *mut sqlite3_stmt, col: c_int) -> i64;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepStatus {
    Row,
    Done,
}

pub struct SqliteConn {
    db: *mut sqlite3,
}

impl SqliteConn {
    pub fn open(path: &str) -> Result<Self, String> {
        let c_path = CString::new(path).map_err(|_| "invalid SQLite path".to_string())?;
        let mut db: *mut sqlite3 = ptr::null_mut();
        let rc = unsafe { sqlite3_open(c_path.as_ptr(), &mut db) };
        if rc != SQLITE_OK {
            let msg = if db.is_null() {
                format!("sqlite3_open failed with code {rc}")
            } else {
                let err = unsafe { last_error(db) };
                unsafe { sqlite3_close_v2(db) };
                err
            };
            return Err(msg);
        }
        unsafe { sqlite3_busy_timeout(db, 5000) };
        Ok(Self { db })
    }

    pub fn open_in_memory() -> Result<Self, String> {
        Self::open(":memory:")
    }

    pub fn exec_batch(&self, sql: &str) -> Result<(), String> {
        let c_sql = CString::new(sql).map_err(|_| "SQL contains NUL byte".to_string())?;
        let mut errmsg: *mut c_char = ptr::null_mut();
        let rc =
            unsafe { sqlite3_exec(self.db, c_sql.as_ptr(), None, ptr::null_mut(), &mut errmsg) };
        if rc != SQLITE_OK {
            let msg = if !errmsg.is_null() {
                let s = unsafe { CStr::from_ptr(errmsg).to_string_lossy().into_owned() };
                unsafe { sqlite3_free(errmsg.cast::<c_void>()) };
                s
            } else {
                unsafe { last_error(self.db) }
            };
            return Err(msg);
        }
        Ok(())
    }

    pub fn prepare(&self, sql: &str) -> Result<SqliteStmt<'_>, String> {
        let bytes = sql.as_bytes();
        let len =
            c_int::try_from(bytes.len()).map_err(|_| "SQL statement too large".to_string())?;
        let mut stmt: *mut sqlite3_stmt = ptr::null_mut();
        let rc = unsafe {
            sqlite3_prepare_v2(
                self.db,
                bytes.as_ptr().cast::<c_char>(),
                len,
                &mut stmt,
                ptr::null_mut(),
            )
        };
        if rc != SQLITE_OK {
            return Err(unsafe { last_error(self.db) });
        }
        Ok(SqliteStmt { conn: self, stmt })
    }

    pub fn with_transaction<T, E, F>(&self, f: F) -> Result<T, E>
    where
        F: FnOnce(&Self) -> Result<T, E>,
        E: From<String>,
    {
        self.exec_batch("BEGIN IMMEDIATE;").map_err(E::from)?;
        match f(self) {
            Ok(val) => {
                self.exec_batch("COMMIT;").map_err(E::from)?;
                Ok(val)
            }
            Err(err) => {
                let _ = self.exec_batch("ROLLBACK;");
                Err(err)
            }
        }
    }
}

impl Drop for SqliteConn {
    fn drop(&mut self) {
        if !self.db.is_null() {
            unsafe { sqlite3_close_v2(self.db) };
            self.db = ptr::null_mut();
        }
    }
}

pub struct SqliteStmt<'conn> {
    conn: &'conn SqliteConn,
    stmt: *mut sqlite3_stmt,
}

impl SqliteStmt<'_> {
    pub fn bind_text(&mut self, idx: usize, val: &str) -> Result<(), String> {
        let idx = c_int::try_from(idx).map_err(|_| "bind index overflow".to_string())?;
        let len = c_int::try_from(val.len()).map_err(|_| "text too large".to_string())?;
        let ptr = if val.is_empty() {
            c"".as_ptr()
        } else {
            val.as_ptr().cast::<c_char>()
        };
        let rc = unsafe { sqlite3_bind_text(self.stmt, idx, ptr, len, SQLITE_TRANSIENT) };
        if rc != SQLITE_OK {
            return Err(unsafe { last_error(self.conn.db) });
        }
        Ok(())
    }

    pub fn bind_i64(&mut self, idx: usize, val: i64) -> Result<(), String> {
        let idx = c_int::try_from(idx).map_err(|_| "bind index overflow".to_string())?;
        let rc = unsafe { sqlite3_bind_int64(self.stmt, idx, val) };
        if rc != SQLITE_OK {
            return Err(unsafe { last_error(self.conn.db) });
        }
        Ok(())
    }

    pub fn bind_opt_text(&mut self, idx: usize, val: Option<&str>) -> Result<(), String> {
        match val {
            Some(s) => self.bind_text(idx, s),
            None => {
                let idx = c_int::try_from(idx).map_err(|_| "bind index overflow".to_string())?;
                let rc = unsafe { sqlite3_bind_null(self.stmt, idx) };
                if rc != SQLITE_OK {
                    return Err(unsafe { last_error(self.conn.db) });
                }
                Ok(())
            }
        }
    }

    pub fn bind_opt_i64(&mut self, idx: usize, val: Option<i64>) -> Result<(), String> {
        match val {
            Some(v) => self.bind_i64(idx, v),
            None => {
                let idx = c_int::try_from(idx).map_err(|_| "bind index overflow".to_string())?;
                let rc = unsafe { sqlite3_bind_null(self.stmt, idx) };
                if rc != SQLITE_OK {
                    return Err(unsafe { last_error(self.conn.db) });
                }
                Ok(())
            }
        }
    }

    pub fn step(&mut self) -> Result<StepStatus, String> {
        let rc = unsafe { sqlite3_step(self.stmt) };
        match rc {
            SQLITE_ROW => Ok(StepStatus::Row),
            SQLITE_DONE => Ok(StepStatus::Done),
            _ => Err(unsafe { last_error(self.conn.db) }),
        }
    }

    #[must_use]
    pub fn col_text(&self, col: usize) -> String {
        self.col_opt_text(col).unwrap_or_default()
    }

    #[must_use]
    pub fn col_opt_text(&self, col: usize) -> Option<String> {
        let col = col as c_int;
        if unsafe { sqlite3_column_type(self.stmt, col) } == SQLITE_NULL {
            return None;
        }
        let ptr = unsafe { sqlite3_column_text(self.stmt, col) };
        if ptr.is_null() {
            return None;
        }
        let len = unsafe { sqlite3_column_bytes(self.stmt, col) } as usize;
        let slice = unsafe { std::slice::from_raw_parts(ptr, len) };
        Some(String::from_utf8_lossy(slice).into_owned())
    }

    #[must_use]
    pub fn col_i64(&self, col: usize) -> i64 {
        unsafe { sqlite3_column_int64(self.stmt, col as c_int) }
    }

    #[must_use]
    pub fn col_opt_i64(&self, col: usize) -> Option<i64> {
        let col = col as c_int;
        if unsafe { sqlite3_column_type(self.stmt, col) } == SQLITE_NULL {
            None
        } else {
            Some(unsafe { sqlite3_column_int64(self.stmt, col) })
        }
    }
}

impl Drop for SqliteStmt<'_> {
    fn drop(&mut self) {
        if !self.stmt.is_null() {
            unsafe { sqlite3_finalize(self.stmt) };
            self.stmt = ptr::null_mut();
        }
    }
}

unsafe fn last_error(db: *mut sqlite3) -> String {
    let ptr = sqlite3_errmsg(db);
    if ptr.is_null() {
        "unknown sqlite error".to_string()
    } else {
        CStr::from_ptr(ptr).to_string_lossy().into_owned()
    }
}
