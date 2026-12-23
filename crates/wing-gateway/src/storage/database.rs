//! Connection owners for the process database and the independent Memory database.

use std::{path::PathBuf, sync::Arc};

use rusqlite::{Connection, ErrorCode};

use crate::boundary::{
    CancellationToken, ErrorKind, GatewayError, Result, Shutdown, storage::Database,
};

mod connection;
mod reclaim;
mod worker;

#[cfg(test)]
mod tests;

pub use reclaim::reclaim_main;

pub struct Databases {
    pub main: Arc<dyn Database>,
    pub memory: Arc<dyn Database>,
    pub shutdown: Arc<dyn Shutdown>,
}

/// Opens the main database before returning. Memory initialization starts on its first job.
/// A main database that cannot be opened returns errors through its port.
pub async fn open(core: PathBuf, stop: CancellationToken) -> Result<Databases> {
    check_cancelled(&stop)?;
    let stop = stop.child_token();
    let startup = stop.clone().drop_guard();
    let (main, main_thread, ready) =
        worker::start(core.join("wing.db"), connection::Kind::Main, stop.clone())?;
    let (memory, memory_thread, _) = worker::start(
        core.join("memory").join("memory.db"),
        connection::Kind::Memory,
        stop.clone(),
    )?;
    let shutdown = Arc::new(worker::Owners::new(
        stop.clone(),
        main_thread,
        memory_thread,
    ));
    if ready.await.is_err() || stop.is_cancelled() {
        shutdown.shutdown().await?;
        check_cancelled(&stop)?;
    }
    startup.disarm();
    Ok(Databases {
        main,
        memory,
        shutdown,
    })
}

fn check_cancelled(token: &CancellationToken) -> Result<()> {
    if token.is_cancelled() {
        return Err(GatewayError::new(
            ErrorKind::Cancelled,
            "SQLite operation cancelled",
        ));
    }
    Ok(())
}

fn unavailable(detail: impl Into<String>, source: impl Into<anyhow::Error>) -> GatewayError {
    GatewayError {
        kind: ErrorKind::Unavailable,
        detail: detail.into(),
        source: Some(source.into()),
    }
}

fn is_busy(error: &rusqlite::Error) -> bool {
    matches!(
        error.sqlite_error_code(),
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
    )
}

/// Preserve the SQLite cause while giving callers a stable error classification.
pub fn sqlite_error(error: rusqlite::Error) -> GatewayError {
    if is_busy(&error) {
        return GatewayError {
            kind: ErrorKind::TimedOut,
            detail: "SQLite database is busy".into(),
            source: Some(error.into()),
        };
    }
    unavailable("SQLite operation failed", error)
}

/// Runs an atomic read/modify/write as part of a job. Propagate statement errors immediately.
/// The operation owns neither transaction control nor publication of the result before commit.
pub fn transaction<T>(
    conn: &Connection,
    operation: impl FnOnce(&Connection) -> Result<T>,
) -> Result<T> {
    conn.execute_batch("BEGIN IMMEDIATE")
        .map_err(sqlite_error)?;
    let result = operation(conn);
    let value = match result {
        Ok(value) => value,
        Err(error) => {
            rollback(conn)?;
            return Err(error);
        }
    };
    if conn.is_autocommit() {
        return Err(GatewayError::new(
            ErrorKind::WriteUncertain,
            "SQLite transaction ended inside the job",
        ));
    }
    if let Err(error) = conn.execute_batch("COMMIT") {
        if conn.is_autocommit() {
            return Err(write_uncertain(
                "SQLite commit could not be confirmed",
                error,
            ));
        }
        rollback(conn)?;
        return Err(sqlite_error(error));
    }
    Ok(value)
}

fn rollback(conn: &Connection) -> Result<()> {
    if !conn.is_autocommit() {
        conn.execute_batch("ROLLBACK")
            .map_err(|error| write_uncertain("SQLite rollback failed", error))?;
    }
    Ok(())
}

fn write_uncertain(detail: &str, error: rusqlite::Error) -> GatewayError {
    GatewayError {
        kind: ErrorKind::WriteUncertain,
        detail: detail.into(),
        source: Some(error.into()),
    }
}
