//! Durable shared memory, backed by the dedicated Memory SQLite database.

mod analyzer;
mod dream;
mod request;
mod routes;
mod schema;
mod schema_sql;
mod sql;
mod unicode15;

pub use dream::DreamMemory;
pub(super) use dream::{DreamNote, DreamOrigin, NoteText};
pub use routes::routes;

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use rusqlite::Connection;
use serde_json::Value;
use tokio::sync::{Mutex, Semaphore, oneshot};
use tokio_util::task::TaskTracker;

use crate::boundary::{
    CancellationToken, Document, ErrorKind, GatewayError, Managed, Result, Shutdown,
    config::ConfigSource, services::MemoryAccess, storage::Database,
};

const CAPACITY: usize = 32;
const READ_TIMEOUT: Duration = Duration::from_secs(10);
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const CHECK_BEFORE_RETRY: &str =
    "The write may have committed. Check by ID or search before retrying.";

#[derive(Debug, thiserror::Error)]
enum StorageFailure {
    #[error("incompatible memory schema")]
    Schema,
    #[error("memory database is busy")]
    Busy,
}

fn marked(kind: ErrorKind, detail: &'static str, failure: StorageFailure) -> GatewayError {
    let mut error = GatewayError::new(kind, detail);
    error.source = Some(failure.into());
    error
}

fn schema_error() -> GatewayError {
    marked(
        ErrorKind::Unavailable,
        "Incompatible memory database schema. Stop the gateway, back up the entire memory database directory, \
        then move the old database and its sidecars out of that directory before starting the gateway again.",
        StorageFailure::Schema,
    )
}

fn unavailable() -> GatewayError {
    GatewayError::new(ErrorKind::Unavailable, "Memory storage is unavailable.")
}

fn busy() -> GatewayError {
    marked(
        ErrorKind::Unavailable,
        "Memory storage is busy. Retry shortly.",
        StorageFailure::Busy,
    )
}

fn cancelled() -> GatewayError {
    GatewayError::new(ErrorKind::Cancelled, "Memory operation was cancelled.")
}

fn unconfirmed() -> GatewayError {
    GatewayError::new(ErrorKind::WriteUncertain, CHECK_BEFORE_RETRY)
}

fn not_found(paused: bool) -> GatewayError {
    if paused {
        return sql::missing_with_pause();
    }
    GatewayError::new(ErrorKind::NotFound, "Memory not found.")
}

fn failure(error: &GatewayError) -> Option<&StorageFailure> {
    error.source.as_ref()?.downcast_ref()
}

fn public_error(error: GatewayError, operation: &'static str, writing: bool) -> GatewayError {
    match failure(&error) {
        Some(StorageFailure::Schema) => return error,
        Some(StorageFailure::Busy) => {
            let detail = if writing {
                "Memory storage is busy. This write did not commit. Retry shortly."
            } else {
                "Memory storage is busy. Retry shortly."
            };
            return marked(ErrorKind::Unavailable, detail, StorageFailure::Busy);
        }
        None => {}
    }
    match error.kind {
        ErrorKind::InvalidInput | ErrorKind::NotFound | ErrorKind::Conflict => error,
        ErrorKind::Cancelled => GatewayError::new(
            ErrorKind::Cancelled,
            if writing {
                format!("Memory operation was cancelled. {CHECK_BEFORE_RETRY}")
            } else {
                error.detail
            },
        ),
        ErrorKind::Overloaded => GatewayError::new(
            ErrorKind::Overloaded,
            "Memory storage is overloaded. Retry shortly.",
        ),
        ErrorKind::WriteUncertain if writing => GatewayError::new(
            ErrorKind::WriteUncertain,
            format!("Memory {operation} could not be confirmed. {CHECK_BEFORE_RETRY}"),
        ),
        ErrorKind::TimedOut => GatewayError::new(
            ErrorKind::TimedOut,
            if writing {
                format!("Memory operation timed out. {CHECK_BEFORE_RETRY}")
            } else {
                "Memory operation timed out.".into()
            },
        ),
        _ => unavailable(),
    }
}

fn report_failure(operation: &'static str, phase: &'static str, error: &GatewayError) {
    if matches!(
        error.kind,
        ErrorKind::Unavailable
            | ErrorKind::Internal
            | ErrorKind::WriteUncertain
            | ErrorKind::TimedOut
    ) && !matches!(failure(error), Some(StorageFailure::Busy))
    {
        tracing::warn!(operation, phase, kind = ?error.kind, "shared memory operation failed");
    }
}

struct Memory {
    db: Arc<dyn Database>,
    index_history: bool,
    ready: Mutex<bool>,
    admission: Mutex<()>,
    slots: Arc<Semaphore>,
    jobs: TaskTracker,
    stopping: CancellationToken,
}

/// Opens the Memory port with startup settings. The first operation prepares the SQLite schema.
pub async fn open_memory(
    config: Arc<dyn ConfigSource>,
    db: Arc<dyn Database>,
) -> Result<Managed<dyn MemoryAccess>> {
    Ok(open_memory_with_dream(config, db).await?.0)
}

/// Creates both capabilities over the same Memory owner and database.
pub async fn open_memory_with_dream(
    config: Arc<dyn ConfigSource>,
    db: Arc<dyn Database>,
) -> Result<(Managed<dyn MemoryAccess>, DreamMemory)> {
    let snapshot = config.snapshot()?;
    let index_history = match snapshot.effective().get("memory") {
        None => false,
        Some(Value::Object(memory)) => match memory.get("index_history") {
            None => false,
            Some(Value::Bool(enabled)) => *enabled,
            _ => return Err(request::invalid("memory.index_history must be a boolean.")),
        },
        Some(_) => return Err(request::invalid("memory configuration must be an object.")),
    };
    let handle = Arc::new(Memory {
        db,
        index_history,
        ready: Mutex::new(false),
        admission: Mutex::new(()),
        slots: Arc::new(Semaphore::new(CAPACITY)),
        jobs: TaskTracker::new(),
        stopping: CancellationToken::new(),
    });
    let managed: Managed<dyn MemoryAccess> = Managed {
        port: Arc::new(Port(Arc::clone(&handle))),
        shutdown: handle.clone(),
    };
    Ok((managed, DreamMemory(handle)))
}

impl Memory {
    async fn ensure_ready(&self, cancel: &CancellationToken) -> Result<()> {
        let mut ready = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(cancelled()),
            ready = self.ready.lock() => ready,
        };
        if !*ready {
            schema::initialize(self, &self.stopping).await?;
            *ready = true;
        }
        Ok(())
    }

    async fn execute<T: Send + 'static>(
        &self,
        cancel: &CancellationToken,
        job: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        let (send, receive) = oneshot::channel();
        let before_start = cancel.clone();
        let started = Arc::new(AtomicBool::new(false));
        let job_started = Arc::clone(&started);
        // The dedicated worker owns accepted jobs through COMMIT, even after the caller goes away.
        self.db
            .execute(
                Box::new(move |conn| {
                    if before_start.is_cancelled() {
                        return Err(cancelled());
                    }
                    job_started.store(true, Ordering::Release);
                    let value = job(conn)?;
                    let _ = send.send(value);
                    Ok(())
                }),
                &CancellationToken::new(),
            )
            .await
            .map_err(|error| {
                if !started.load(Ordering::Acquire)
                    && error
                        .source
                        .as_ref()
                        .and_then(|cause| cause.downcast_ref())
                        .is_some_and(sql::is_busy)
                {
                    return busy();
                }
                error
            })?;
        receive.await.map_err(|_| unconfirmed())
    }

    async fn run<T: Send + 'static>(
        self: &Arc<Self>,
        cancel: &CancellationToken,
        operation: &'static str,
        writing: bool,
        work: impl FnOnce(&mut Connection, CancellationToken) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let timeout = if writing { WRITE_TIMEOUT } else { READ_TIMEOUT };
        let deadline = tokio::time::Instant::now() + timeout;
        let stop = cancel.child_token();
        let _cancel_on_drop = stop.clone().drop_guard();
        let task = self
            .admit(stop.clone(), operation, work)
            .await
            .map_err(|error| {
                if error.kind == ErrorKind::Cancelled {
                    error
                } else {
                    public_error(error, operation, writing)
                }
            })?;
        let outcome = tokio::select! {
            biased;
            result = task => result.unwrap_or_else(|_| Err(if writing { unconfirmed() } else { unavailable() })),
            _ = stop.cancelled() => Err(cancelled()),
            _ = tokio::time::sleep_until(deadline) => Err(GatewayError::new(ErrorKind::TimedOut, "Memory deadline elapsed.")),
        };
        outcome.map_err(|error| public_error(error, operation, writing))
    }

    async fn admit<T: Send + 'static>(
        self: &Arc<Self>,
        cancel: CancellationToken,
        operation: &'static str,
        work: impl FnOnce(&mut Connection, CancellationToken) -> Result<T> + Send + 'static,
    ) -> Result<tokio::task::JoinHandle<Result<T>>> {
        let _admission = self.admission.lock().await;
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        if self.stopping.is_cancelled() {
            return Err(unavailable());
        }
        let slot = Arc::clone(&self.slots)
            .try_acquire_owned()
            .map_err(|_| GatewayError::new(ErrorKind::Overloaded, "Memory capacity reached."))?;
        let owner = Arc::clone(self);
        Ok(self.jobs.spawn(async move {
            let _slot = slot;
            owner.ensure_ready(&cancel).await.map_err(|error| {
                report_failure(operation, "schema", &error);
                if error.kind == ErrorKind::WriteUncertain {
                    unavailable()
                } else {
                    error
                }
            })?;
            let in_sql = cancel.clone();
            owner
                .execute(&cancel, move |conn| work(conn, in_sql))
                .await
                .inspect_err(|error| report_failure(operation, "execute", error))
        }))
    }
}

struct Port(Arc<Memory>);

#[async_trait]
impl MemoryAccess for Port {
    async fn write(
        &self,
        action: &str,
        options: Document,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        let request = request::Write::parse(action, options)?;
        let operation = match request {
            request::Write::Create { .. } => "create",
            request::Write::Update { .. } => "update",
            request::Write::Delete(_) => "delete",
        };
        self.0
            .run(cancel, operation, true, move |conn, cancel| {
                sql::write(conn, request, cancel)
            })
            .await
    }

    async fn query(&self, options: Document, cancel: &CancellationToken) -> Result<Document> {
        let request = request::Query::parse(options)?;
        let index_history = self.0.index_history;
        self.0
            .run(cancel, "query", false, move |conn, cancel| {
                sql::query(conn, request, index_history, cancel)
            })
            .await
    }
}

#[async_trait]
impl Shutdown for Memory {
    async fn shutdown(&self) -> Result<()> {
        {
            let _admission = self.admission.lock().await;
            self.stopping.cancel();
            self.jobs.close();
        }
        self.jobs.wait().await;
        Ok(())
    }
}

#[cfg(test)]
pub(super) mod tests;
