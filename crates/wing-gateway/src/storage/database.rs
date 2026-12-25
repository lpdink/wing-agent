//! Connection owners for the process database and the independent Memory database.

use std::{
    path::PathBuf,
    sync::{
        Arc, Mutex,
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
    pub audit_writer: Arc<dyn Database>,
    pub audit_witness: Arc<dyn Database>,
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

/// Opens the Main, Usage and Audit connections before returning.
/// Memory starts on demand. A degraded port returns its own error when used.
pub async fn open(core: PathBuf, stop: CancellationToken) -> Result<Databases> {
    check_cancelled(&stop)?;
    let stop = stop.child_token();
    let startup = stop.clone().drop_guard();
    let mut joiner = worker::Joiner::start()?;
    let path = core.join("wing.db");
    let writer_close = Arc::new(Mutex::new(()));
    let reader_stop = stop.child_token();
    let witness_stop = reader_stop.child_token();
    let witness_closed = CancellationToken::new();
    let close_witness = witness_closed.clone().drop_guard();
    let reader_closed = CancellationToken::new();
    let close_reader = reader_closed.clone().drop_guard();
    let (main, main_thread, main_started) = worker::start(
        path.clone(),
        connection::Kind::Main,
        stop.clone(),
        worker::CloseOrder::Writer {
            reader_stop: reader_stop.clone(),
            readers_closed: vec![reader_closed, witness_closed.clone()],
            writer_close: writer_close.clone(),
        },
    )?;
    joiner.main = Some(main_thread);
    let readiness = main.database_readiness();
    let memory = Arc::new(worker::Memory::new(
        core.join("memory").join("memory.db"),
        stop.clone(),
    ));
    let main_started = main_started.await.is_ok();
    let ready = readiness.is_ready();
    let usage_reads = start_lane(
        &path,
        connection::Kind::UsageReads,
        reader_stop,
        worker::CloseOrder::Reader {
            _closed: close_reader,
        },
        ready,
        &mut joiner.reader,
    )
    .await;
    let audit_writer = start_lane(
        &path,
        connection::Kind::AuditWriter,
        stop.child_token(),
        worker::CloseOrder::Writer {
            reader_stop: witness_stop.clone(),
            readers_closed: vec![witness_closed],
            writer_close,
        },
        ready,
        &mut joiner.audit_writer,
    )
    .await;
    let audit_witness = start_lane(
        &path,
        connection::Kind::AuditWitness,
        witness_stop,
        worker::CloseOrder::Reader {
            _closed: close_witness,
        },
        ready,
        &mut joiner.audit_witness,
    )
    .await;
    let shutdown = Arc::new(worker::Owners::new(
        stop.clone(),
        readiness.clone(),
        joiner,
        memory.clone(),
    ));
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
        audit_writer,
        audit_witness,
        memory_reads: memory.reads.clone(),
        memory,
        shutdown,
        readiness,
    })
}

async fn start_lane(
    path: &std::path::Path,
    kind: connection::Kind,
    stop: CancellationToken,
    close_order: worker::CloseOrder,
    main_ready: bool,
    thread_slot: &mut Option<std::thread::JoinHandle<Result<()>>>,
) -> Arc<dyn Database> {
    let result = if main_ready && !stop.is_cancelled() {
        worker::start(path.to_path_buf(), kind, stop.clone(), close_order)
    } else {
        drop(close_order);
        let detail = match kind {
            connection::Kind::UsageReads => "Usage reads require the main database to be ready",
            connection::Kind::AuditWriter => {
                "The Audit writer requires the main database to be ready"
            }
            connection::Kind::AuditWitness => {
                "The Audit witness requires the main database to be ready"
            }
            _ => unreachable!("only auxiliary lanes depend on Main"),
        };
        Err(GatewayError::new(ErrorKind::Unavailable, detail))
    };
    match result {
        Ok((port, thread, started)) => {
            *thread_slot = Some(thread);
            if started.await.is_err() && !stop.is_cancelled() {
                tracing::error!(database = kind.name(), "SQLite owner exited during startup");
            }
            port
        }
        Err(error) => {
            if main_ready && !stop.is_cancelled() {
                tracing::error!(
                    database = kind.name(),
                    ?error,
                    "SQLite owner could not start"
                );
            }
            Arc::new(worker::FailedPort(Arc::new(error)))
        }
    }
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
