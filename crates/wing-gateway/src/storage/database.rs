//! Connection owners for the process database and the independent Memory database.

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use rusqlite::{Connection, ErrorCode};

use crate::boundary::{
    CancellationToken, ErrorKind, GatewayError, Result, Shutdown, storage::Database,
};

mod connection;
mod reclaim;
mod transaction;
mod worker;

#[cfg(test)]
mod tests;

pub(super) use connection::inspect_cutback_schema;
pub use reclaim::reclaim_main;
pub use transaction::{Transaction, transaction};

pub struct Databases {
    pub main: Arc<dyn Database>,
    pub usage_reads: Arc<dyn Database>,
    pub memory: Arc<dyn Database>,
    pub memory_reads: Arc<dyn Database>,
    pub shutdown: Arc<dyn Shutdown>,
    readiness: DatabaseReadiness,
}

/// Main writer readiness and admission state, independent of reader and Memory failures.
#[derive(Clone)]
pub struct DatabaseReadiness {
    ready: Arc<AtomicBool>,
    stop: CancellationToken,
}

impl DatabaseReadiness {
    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire) && !self.stop.is_cancelled()
    }
}

impl Databases {
    pub fn database_ready(&self) -> bool {
        self.readiness.is_ready()
    }

    pub fn database_readiness(&self) -> DatabaseReadiness {
        self.readiness.clone()
    }
}

/// Opens the main writer and its independent usage reader before returning.
/// Memory starts on demand. A degraded port returns its own error when used.
pub async fn open(core: PathBuf, stop: CancellationToken) -> Result<Databases> {
    check_cancelled(&stop)?;
    let stop = stop.child_token();
    let startup = stop.clone().drop_guard();
    let mut joiner = worker::Joiner::start()?;
    let path = core.join("wing.db");
    let reader_stop = stop.child_token();
    let reader_closed = CancellationToken::new();
    let close_reader = reader_closed.clone().drop_guard();
    let (main, main_thread, main_started) = worker::start(
        path.clone(),
        connection::Kind::Main,
        stop.clone(),
        worker::CloseOrder::Writer {
            reader_stop: reader_stop.clone(),
            reader_closed,
        },
    )?;
    joiner.main = Some(main_thread);
    let readiness = main.database_readiness();
    let memory = Arc::new(worker::Memory::new(
        core.join("memory").join("memory.db"),
        stop.clone(),
    ));
    let main_started = main_started.await.is_ok();
    let reader = if readiness.is_ready() && !stop.is_cancelled() {
        worker::start(
            path,
            connection::Kind::UsageReads,
            reader_stop,
            worker::CloseOrder::Reader {
                _closed: close_reader,
            },
        )
    } else {
        drop(close_reader);
        Err(GatewayError::new(
            ErrorKind::Unavailable,
            "Usage reads require the main database to be ready",
        ))
    };
    let (usage_reads, reader_started): (Arc<dyn Database>, _) = match reader {
        Ok((port, thread, started)) => {
            joiner.reader = Some(thread);
            (port, Some(started))
        }
        Err(error) => {
            if readiness.is_ready() && !stop.is_cancelled() {
                tracing::error!(?error, "SQLite usage owner could not start");
            }
            (Arc::new(worker::FailedPort(Arc::new(error))), None)
        }
    };
    let shutdown = Arc::new(worker::Owners::new(
        stop.clone(),
        readiness.clone(),
        joiner,
        memory.clone(),
    ));
    if let Some(started) = reader_started
        && started.await.is_err()
        && !stop.is_cancelled()
    {
        tracing::error!("SQLite usage owner exited during startup");
    }
    if !main_started || stop.is_cancelled() {
        let cancelled = stop.is_cancelled();
        shutdown.shutdown().await?;
        return Err(if cancelled {
            cancelled_error()
        } else {
            GatewayError::new(
                ErrorKind::Internal,
                "SQLite main owner exited during startup",
            )
        });
    }
    startup.disarm();
    Ok(Databases {
        main,
        usage_reads,
        memory_reads: memory.reads.clone(),
        memory,
        shutdown,
        readiness,
    })
}

fn cancelled_error() -> GatewayError {
    GatewayError::new(ErrorKind::Cancelled, "SQLite operation cancelled")
}

fn check_cancelled(token: &CancellationToken) -> Result<()> {
    if token.is_cancelled() {
        return Err(cancelled_error());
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
