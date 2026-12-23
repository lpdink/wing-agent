use std::{
    fs,
    path::PathBuf,
    time::{Duration, Instant},
};

use rusqlite::{Connection, ErrorCode};

use super::{cancelled_error, check_cancelled, sqlite_error};
use crate::boundary::{CancellationToken, ErrorKind, GatewayError, Result, storage::Database};

const MIN_FREE_BYTES: u64 = 64 << 20;
const BUSY_TIMEOUT: Duration = Duration::from_millis(250);

/// Runs one BASE main-database space-reclaim pass on the connection owner.
/// Scheduling and maintenance error reporting belong to the background service.
pub async fn reclaim_main(db: &dyn Database, cancel: &CancellationToken) -> Result<()> {
    let maintenance = cancel.clone();
    db.execute(Box::new(move |conn| reclaim(conn, maintenance)), cancel)
        .await
}

fn reclaim(conn: &mut Connection, cancel: CancellationToken) -> Result<()> {
    check_cancelled(&cancel)?;
    let path = database_path(conn)?;
    let file_bytes = || match fs::metadata(&path) {
        Ok(metadata) => Some(metadata.len()),
        Err(error) => {
            tracing::warn!(path = %path.display(), %error, "wing.db file size unavailable");
            None
        }
    };
    let pragma = |name| {
        conn.pragma_query_value(None, name, |row| row.get::<_, u32>(0).map(u64::from))
            .map_err(sqlite_error)
    };
    let pages = pragma("page_count")?;
    let page_size = pragma("page_size")?;
    let free = pragma("freelist_count")?;
    let bytes_before = file_bytes();
    let vacuum = free * 4 >= pages && free * page_size >= MIN_FREE_BYTES;
    let tail = bytes_before.map_or(0, |size| size.saturating_sub(pages * page_size));
    if !vacuum && tail < MIN_FREE_BYTES {
        return Ok(());
    }
    check_cancelled(&cancel)?;
    let started = Instant::now();
    conn.busy_timeout(BUSY_TIMEOUT).map_err(sqlite_error)?;
    if vacuum {
        let token = cancel.clone();
        conn.progress_handler(1024, Some(move || token.is_cancelled()))
            .map_err(sqlite_error)?;
        let result = conn.execute_batch("VACUUM");
        conn.progress_handler(0, None::<fn() -> bool>)
            .map_err(sqlite_error)?;
        if let Err(error) = result {
            return Err(
                if error.sqlite_error_code() == Some(ErrorCode::OperationInterrupted)
                    && cancel.is_cancelled()
                {
                    cancelled_error()
                } else {
                    sqlite_error(error)
                },
            );
        }
    }
    let busy: bool = conn
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
        .map_err(sqlite_error)?;
    if busy {
        return Err(GatewayError::new(
            ErrorKind::TimedOut,
            "wing.db truncate deferred: WAL checkpoint busy",
        ));
    }
    if let (Some(bytes_before), Some(bytes_after)) = (bytes_before, file_bytes())
        && bytes_after < bytes_before
    {
        tracing::info!(bytes_before, bytes_after, elapsed = ?started.elapsed(), "wing.db reclaimed");
    }
    Ok(())
}

fn database_path(conn: &Connection) -> Result<PathBuf> {
    if let Some(path) = conn.path().filter(|path| !path.is_empty()) {
        return Ok(PathBuf::from(path));
    }
    #[cfg(unix)]
    {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};

        // SQLite text paths on Unix can contain bytes that are not UTF-8.
        let bytes: Vec<u8> = conn
            .query_row(
                "SELECT CAST(file AS BLOB) FROM pragma_database_list WHERE name = 'main'",
                [],
                |row| row.get(0),
            )
            .map_err(sqlite_error)?;
        if !bytes.is_empty() {
            return Ok(PathBuf::from(OsString::from_vec(bytes)));
        }
    }
    Err(GatewayError::new(
        ErrorKind::Unavailable,
        "wing.db has no file path",
    ))
}
