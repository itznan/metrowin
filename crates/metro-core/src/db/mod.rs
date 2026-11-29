pub mod history;
pub mod importer;
pub mod library;

use crate::error::{MetroError, MetroResult};
use crate::fs_util::sqlite_escape_literal;
use rusqlite::{Connection, OpenFlags};
use std::path::Path;
use std::sync::{Arc, Mutex};

/// Matches Metrolist Room schema version `68` (`MusicDatabase.kt`).
pub const CURRENT_SCHEMA_VERSION: i32 = 68;
const ROOM68_BASELINE_SQL: &str = include_str!("../../migrations/0001_room68_baseline.sql");

/// Thread-safe handle wrapping the local Room-68-compatible SQLite database.
/// shortcut: Single serialized WAL Connection behind Mutex (+ spawn_blocking async helpers);
/// upgrade to separate read pool + writer channel only if concurrent UI read latency shows contention.
#[derive(Clone)]
pub struct MetroDb {
    conn: Arc<Mutex<Connection>>,
}

impl std::fmt::Debug for MetroDb {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("MetroDb(..)")
    }
}

impl MetroDb {
    pub fn open(path: &Path) -> MetroResult<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| MetroError::Storage(format!("create db dir failed: {e}")))?;
        }
        let conn = Connection::open(path)
            .map_err(|e| MetroError::Storage(format!("open sqlite db failed: {e}")))?;
        Self::init_connection(conn, false)
    }

    pub fn open_in_memory() -> MetroResult<Self> {
        let conn = Connection::open_in_memory()
            .map_err(|e| MetroError::Storage(format!("open in-memory db failed: {e}")))?;
        Self::init_connection(conn, true)
    }

    fn init_connection(conn: Connection, in_memory: bool) -> MetroResult<Self> {
        if !in_memory {
            conn.pragma_update(None, "journal_mode", "WAL")
                .map_err(|e| MetroError::Storage(format!("enable WAL failed: {e}")))?;
        }
        conn.pragma_update(None, "foreign_keys", "ON")
            .map_err(|e| MetroError::Storage(format!("enable foreign_keys failed: {e}")))?;
        conn.pragma_update(None, "busy_timeout", 15_000i64)
            .map_err(|e| MetroError::Storage(format!("set busy_timeout failed: {e}")))?;

        let user_version: i32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .map_err(|e| MetroError::Storage(format!("read user_version failed: {e}")))?;

        if user_version > CURRENT_SCHEMA_VERSION {
            return Err(MetroError::Storage(format!(
                "database schema version {user_version} is newer than supported version {CURRENT_SCHEMA_VERSION}"
            )));
        }

        if user_version == 0 {
            conn.execute_batch(ROOM68_BASELINE_SQL)
                .map_err(|e| MetroError::Storage(format!("apply Room-68 baseline failed: {e}")))?;
            conn.pragma_update(None, "user_version", CURRENT_SCHEMA_VERSION)
                .map_err(|e| MetroError::Storage(format!("set user_version failed: {e}")))?;
        } else if user_version != CURRENT_SCHEMA_VERSION {
            return Err(MetroError::Storage(format!(
                "cannot open unmigrated schema version {user_version}; import via read-only importer instead"
            )));
        }

        let db = Self {
            conn: Arc::new(Mutex::new(conn)),
        };
        db.verify_integrity()?;
        Ok(db)
    }

    pub fn with_conn<T>(&self, f: impl FnOnce(&Connection) -> MetroResult<T>) -> MetroResult<T> {
        let guard = self
            .conn
            .lock()
            .map_err(|_| MetroError::Storage("database mutex poisoned".to_owned()))?;
        f(&guard)
    }

    pub fn with_tx<T>(
        &self,
        f: impl FnOnce(&rusqlite::Transaction<'_>) -> MetroResult<T>,
    ) -> MetroResult<T> {
        let mut guard = self
            .conn
            .lock()
            .map_err(|_| MetroError::Storage("database mutex poisoned".to_owned()))?;
        let tx = guard
            .transaction()
            .map_err(|e| MetroError::Storage(format!("begin transaction failed: {e}")))?;
        let result = f(&tx)?;
        tx.commit()
            .map_err(|e| MetroError::Storage(format!("commit transaction failed: {e}")))?;
        Ok(result)
    }

    pub async fn read_async<T, F>(&self, f: F) -> MetroResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> MetroResult<T> + Send + 'static,
    {
        let db = self.clone();
        tokio::task::spawn_blocking(move || db.with_conn(f))
            .await
            .map_err(|e| MetroError::Storage(format!("db read task failed: {e}")))?
    }

    pub async fn write_async<T, F>(&self, f: F) -> MetroResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&rusqlite::Transaction<'_>) -> MetroResult<T> + Send + 'static,
    {
        let db = self.clone();
        tokio::task::spawn_blocking(move || db.with_tx(f))
            .await
            .map_err(|e| MetroError::Storage(format!("db write task failed: {e}")))?
    }

    pub fn verify_integrity(&self) -> MetroResult<()> {
        self.with_conn(|conn| {
            let integrity: String = conn
                .pragma_query_value(None, "integrity_check", |r| r.get(0))
                .map_err(|e| MetroError::Storage(format!("integrity_check failed: {e}")))?;
            if integrity != "ok" {
                return Err(MetroError::Storage(format!(
                    "database integrity check failed: {integrity}"
                )));
            }
            let mut fk = conn
                .prepare("PRAGMA foreign_key_check")
                .map_err(|e| MetroError::Storage(format!("foreign_key_check failed: {e}")))?;
            let mut rows = fk
                .query([])
                .map_err(|e| MetroError::Storage(format!("foreign_key_check query failed: {e}")))?;
            if rows
                .next()
                .map_err(|e| MetroError::Storage(format!("foreign_key_check step failed: {e}")))?
                .is_some()
            {
                return Err(MetroError::Storage(
                    "database contains foreign key constraint violations".to_owned(),
                ));
            }
            Ok(())
        })
    }

    /// Creates a consistent single-file snapshot of the live database (flushing WAL safely).
    pub fn snapshot_to(&self, destination: &Path) -> MetroResult<()> {
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| MetroError::Storage(format!("create snapshot dir failed: {e}")))?;
        }
        if destination.exists() {
            std::fs::remove_file(destination)
                .map_err(|e| MetroError::Storage(format!("remove old snapshot failed: {e}")))?;
        }
        let escaped = sqlite_escape_literal(&destination.to_string_lossy());
        self.with_conn(|conn| {
            conn.execute_batch(&format!("VACUUM main INTO '{escaped}'"))
                .map_err(|e| MetroError::Storage(format!("VACUUM INTO failed: {e}")))?;
            Ok(())
        })
    }

    pub fn schema_version(&self) -> MetroResult<i32> {
        self.with_conn(|conn| {
            conn.pragma_query_value(None, "user_version", |r| r.get(0))
                .map_err(|e| MetroError::Storage(format!("read user_version failed: {e}")))
        })
    }
}

/// Opens an arbitrary SQLite file strictly read-only with `PRAGMA query_only = ON`.
pub fn open_readonly_sqlite(path: &Path) -> MetroResult<Connection> {
    if !path.is_file() {
        return Err(MetroError::InvalidInput(format!(
            "SQLite file does not exist: {}",
            path.display()
        )));
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let conn = Connection::open_with_flags(path, flags)
        .map_err(|e| MetroError::Storage(format!("open read-only sqlite failed: {e}")))?;
    conn.pragma_update(None, "query_only", "ON")
        .map_err(|e| MetroError::Storage(format!("set query_only failed: {e}")))?;
    Ok(conn)
}
