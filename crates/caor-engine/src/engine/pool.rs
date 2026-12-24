use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::Result;
use rusqlite::{Connection, OpenFlags};

use crate::history::{History, HistoryId};

const MAX_IDLE_CONNECTIONS: usize = 8;

pub struct CachedConnection {
    conn: Connection,
    data_version: Option<u32>,
}

pub type ConnectionPool = Arc<Mutex<Vec<CachedConnection>>>;

pub struct PooledConnection {
    pool: ConnectionPool,
    conn: Option<Connection>,
    data_version: Option<u32>,
}

impl std::ops::Deref for PooledConnection {
    type Target = Connection;

    fn deref(&self) -> &Self::Target {
        self.conn.as_ref().expect("pooled connection active")
    }
}

impl std::ops::DerefMut for PooledConnection {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.conn.as_mut().expect("pooled connection active")
    }
}

impl Drop for PooledConnection {
    fn drop(&mut self) {
        let Some(conn) = self.conn.take() else {
            return;
        };
        if !conn.is_autocommit() {
            return;
        }
        let mut pool = self.pool.lock().unwrap_or_else(PoisonError::into_inner);
        if pool.len() < MAX_IDLE_CONNECTIONS {
            pool.push(CachedConnection {
                conn,
                data_version: self.data_version,
            });
        }
    }
}

pub fn database_file_identity(path: &Path) -> Result<(u64, u64)> {
    let meta = std::fs::symlink_metadata(path)?;
    anyhow::ensure!(
        meta.file_type().is_file(),
        "database path must be a regular file"
    );
    Ok((meta.dev(), meta.ino()))
}

pub(super) fn checkout(
    pool: &ConnectionPool,
    db_path: &Path,
    db_file: (u64, u64),
    read_only: bool,
    bound_history: Option<&HistoryId>,
) -> Result<PooledConnection> {
    anyhow::ensure!(
        database_file_identity(db_path)? == db_file,
        "database file replaced while engine was running"
    );
    let cached = pool.lock().unwrap_or_else(PoisonError::into_inner).pop();
    let (conn, cached_version) = match cached {
        Some(entry) => (entry.conn, entry.data_version),
        None => {
            let flags = if read_only {
                OpenFlags::SQLITE_OPEN_READ_ONLY
            } else {
                OpenFlags::SQLITE_OPEN_READ_WRITE
            };
            let conn = Connection::open_with_flags(db_path, flags)?;
            anyhow::ensure!(
                database_file_identity(db_path)? == db_file,
                "database file replaced while opening connection"
            );
            conn.busy_timeout(Duration::from_secs(2))?;
            conn.pragma_update(None, "foreign_keys", true)?;
            conn.pragma_update(None, "synchronous", "FULL")?;
            (conn, None)
        }
    };
    let current_version: Option<u32> = conn
        .pragma_query_value(None, "data_version", |r| r.get(0))
        .ok();
    let needs_history_check =
        bound_history.is_some() && (current_version.is_none() || cached_version != current_version);
    if needs_history_check && let Some(bound) = bound_history {
        anyhow::ensure!(
            History::load(&conn)?.id == *bound,
            "database history changed while engine was running"
        );
    }
    Ok(PooledConnection {
        pool: Arc::clone(pool),
        conn: Some(conn),
        data_version: current_version,
    })
}
