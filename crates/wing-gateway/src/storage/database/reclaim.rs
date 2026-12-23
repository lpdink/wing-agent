use std::{
    fs,
    time::{Duration, Instant},
};

use rusqlite::Connection;

use super::{sqlite_error, unavailable};
use crate::boundary::{CancellationToken, ErrorKind, GatewayError, Result, storage::Database};

const MIN_FREE_BYTES: u64 = 64 << 20;
const BUSY_TIMEOUT: Duration = Duration::from_millis(250);

/// Runs one BASE main-database space-reclaim pass on the connection owner.
/// Scheduling and maintenance error reporting belong to the background service.
pub async fn reclaim_main(db: &dyn Database, cancel: &CancellationToken) -> Result<()> {
    db.execute(Box::new(reclaim), cancel).await
}

fn reclaim(conn: &mut Connection) -> Result<()> {
    let path = conn
        .path()
        .ok_or_else(|| GatewayError::new(ErrorKind::Unavailable, "wing.db has no file path"))?;
    let bytes = || {
        fs::metadata(path)
            .map(|meta| meta.len())
            .map_err(|error| unavailable("Cannot stat wing.db", error))
    };
    let bytes_before = bytes()?;
    let pragma = |name| {
        conn.pragma_query_value(None, name, |row| row.get::<_, u32>(0).map(u64::from))
            .map_err(sqlite_error)
    };
    let pages = pragma("page_count")?;
    let page_size = pragma("page_size")?;
    let free = pragma("freelist_count")?;
    let vacuum = free * 4 >= pages && free * page_size >= MIN_FREE_BYTES;
    if !vacuum && bytes_before.saturating_sub(pages * page_size) < MIN_FREE_BYTES {
        return Ok(());
    }
    let started = Instant::now();
    conn.busy_timeout(BUSY_TIMEOUT).map_err(sqlite_error)?;
    if vacuum {
        conn.execute_batch("VACUUM").map_err(sqlite_error)?;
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
    let bytes_after = bytes()?;
    if bytes_after < bytes_before {
        tracing::info!(bytes_before, bytes_after, elapsed = ?started.elapsed(), "wing.db reclaimed");
    }
    Ok(())
}
