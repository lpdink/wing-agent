//! Durable shared memory, backed by the dedicated Memory SQLite database.

mod analyzer;
mod dream;
mod request;
mod routes;
mod schema;
mod schema_sql;
mod sql;
mod trace;
mod unicode15;

pub use dream::DreamMemory;
pub(super) use dream::{DreamNote, DreamOrigin, NoteText};
pub(super) use routes::observed_routes;
pub use routes::routes;
pub use trace::{TraceIndexer, TraceMetrics};

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use rusqlite::Connection;
use serde_json::Value;
use tokio::sync::{Mutex, oneshot};
use tokio_util::task::TaskTracker;

use crate::boundary::{
    CancellationToken, Document, ErrorKind, GatewayError, Managed, Result, Shutdown,
    config::ConfigSource,
    services::MemoryAccess,
    storage::{Database, HistorySource},
};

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
    config: Arc<dyn ConfigSource>,
    db: Arc<dyn Database>,
    reads: Arc<dyn Database>,
    counters: ReadCounters,
    index_history: bool,
    trace_status: trace::Status,
    trace_running: Mutex<()>,
    assembled: AtomicBool,
    ready: Mutex<bool>,
    admission: Mutex<()>,
    jobs: TaskTracker,
    stopping: CancellationToken,
}

/// Opens the Memory port with startup settings. The first operation prepares the SQLite schema.
pub async fn open_memory(
    config: Arc<dyn ConfigSource>,
    db: Arc<dyn Database>,
    reads: Arc<dyn Database>,
) -> Result<Managed<dyn MemoryAccess>> {
    open_memory_with_handle(config, db, reads)
        .await
        .map(|(managed, _)| managed)
}

/// Creates the explicit and Dream capabilities over one Memory owner.
pub async fn open_memory_with_dream(
    config: Arc<dyn ConfigSource>,
    db: Arc<dyn Database>,
    reads: Arc<dyn Database>,
) -> Result<(Managed<dyn MemoryAccess>, DreamMemory)> {
    let (managed, handle) = open_memory_with_handle(config, db, reads).await?;
    Ok((managed, handle.dream()))
}

/// A domain handle for background work using the same durable Memory object as the tools.
#[derive(Clone)]
pub struct MemoryHandle(Arc<Memory>, Arc<dyn MemoryAccess>);

impl MemoryHandle {
    pub(super) fn dream(&self) -> DreamMemory {
        DreamMemory(self.0.clone())
    }

    pub(super) fn matches(
        &self,
        config: &Arc<dyn ConfigSource>,
        db: &Arc<dyn Database>,
        reads: &Arc<dyn Database>,
        port: &Arc<dyn MemoryAccess>,
    ) -> bool {
        Arc::ptr_eq(&self.1, port)
            && Arc::ptr_eq(&self.0.config, config)
            && Arc::ptr_eq(&self.0.db, db)
            && Arc::ptr_eq(&self.0.reads, reads)
    }

    pub(super) fn reserve_assembly(&self) -> Result<()> {
        if self.0.stopping.is_cancelled() {
            return Err(unavailable());
        }
        if self.0.assembled.swap(true, Ordering::AcqRel) {
            return Err(GatewayError::new(
                ErrorKind::Conflict,
                "Memory already assembled",
            ));
        }
        Ok(())
    }

    pub(super) fn undo_assembly(&self) {
        self.0.assembled.store(false, Ordering::Release);
    }

    pub(super) fn read_metrics(&self) -> ReadMetrics {
        self.0.counters.snapshot()
    }

    /// Use the file session root corresponding to the injected S2 history source.
    pub async fn history_index(
        &self,
        history: Arc<dyn HistorySource>,
        sessions_root: PathBuf,
    ) -> Result<Option<Arc<TraceIndexer>>> {
        self.observed_history_index(history, sessions_root, None)
            .await
    }

    pub(super) async fn observed_history_index(
        &self,
        history: Arc<dyn HistorySource>,
        sessions_root: PathBuf,
        metrics: Option<Arc<super::ops::Metrics>>,
    ) -> Result<Option<Arc<TraceIndexer>>> {
        if !self.0.index_history {
            return Ok(None);
        }
        let root = tokio::fs::canonicalize(sessions_root)
            .await
            .map_err(|error| GatewayError {
                kind: ErrorKind::Unavailable,
                detail: "Cannot resolve the trace sessions root.".into(),
                source: Some(error.into()),
            })?;
        let root = root
            .to_str()
            .filter(|root| request::check_text("history_root", root, None).is_ok())
            .ok_or_else(|| request::invalid("Trace sessions root must be a UTF-8 path."))?;
        Ok(Some(Arc::new(TraceIndexer::new(
            self.0.clone(),
            Arc::from(root),
            history,
            metrics,
        ))))
    }
}

pub async fn open_memory_with_handle(
    config: Arc<dyn ConfigSource>,
    db: Arc<dyn Database>,
    reads: Arc<dyn Database>,
) -> Result<(Managed<dyn MemoryAccess>, MemoryHandle)> {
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
        config,
        db,
        reads,
        counters: ReadCounters::default(),
        index_history,
        trace_status: trace::Status::new(index_history),
        trace_running: Mutex::new(()),
        assembled: AtomicBool::new(false),
        ready: Mutex::new(false),
        admission: Mutex::new(()),
        jobs: TaskTracker::new(),
        stopping: CancellationToken::new(),
    });
    let managed: Managed<dyn MemoryAccess> = Managed {
        port: Arc::new(Port(handle.clone())),
        shutdown: handle.clone(),
    };
    let port = managed.port.clone();
    Ok((managed, MemoryHandle(handle, port)))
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
        writing: bool,
        job: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        if writing {
            Self::execute_on(self.db.as_ref(), cancel, true, job).await
        } else {
            self.read_admitted(cancel, move |conn, _| job(conn)).await
        }
    }

    async fn read_admitted<T: Send + 'static>(
        &self,
        observer: &CancellationToken,
        job: impl FnOnce(&mut Connection, CancellationToken) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let reads = self.reads.clone();
        let observer = observer.clone();
        // Admission owns the queue entry. Only cancellation after handoff interrupts SQLite.
        crate::platform::default_executor::run(&CancellationToken::new(), move |_| async move {
            let mut active = observer.child_token();
            if active.is_cancelled() {
                active = CancellationToken::new();
            }
            let in_sql = active.clone();
            Self::execute_on(reads.as_ref(), &active, false, move |conn| {
                job(conn, in_sql)
            })
            .await
        })
        .await
    }

    async fn execute_on<T: Send + 'static>(
        database: &dyn Database,
        cancel: &CancellationToken,
        writing: bool,
        job: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        let (send, receive) = oneshot::channel();
        let before_start = cancel.clone();
        let started = Arc::new(AtomicBool::new(false));
        let job_started = Arc::clone(&started);
        // The writer owns accepted jobs through COMMIT after the caller goes away.
        let admission = if writing {
            CancellationToken::new()
        } else {
            cancel.clone()
        };
        database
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
                &admission,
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
        receive.await.map_err(|_| {
            if writing {
                unconfirmed()
            } else {
                unavailable()
            }
        })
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
            .admit(stop.clone(), operation, writing, work)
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
        writing: bool,
        work: impl FnOnce(&mut Connection, CancellationToken) -> Result<T> + Send + 'static,
    ) -> Result<tokio::task::JoinHandle<Result<T>>> {
        let _admission = self.admission.lock().await;
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        if self.stopping.is_cancelled() {
            return Err(unavailable());
        }
        let owner = Arc::clone(self);
        Ok(self.jobs.spawn(async move {
            let ready = if writing {
                cancel.clone()
            } else {
                CancellationToken::new()
            };
            owner.ensure_ready(&ready).await.map_err(|error| {
                report_failure(operation, "schema", &error);
                if error.kind == ErrorKind::WriteUncertain {
                    unavailable()
                } else {
                    error
                }
            })?;
            let result = if writing {
                let in_sql = cancel.clone();
                owner
                    .execute(&cancel, true, move |conn| work(conn, in_sql))
                    .await
            } else {
                owner.read_admitted(&cancel, work).await
            };
            result.inspect_err(|error| report_failure(operation, "execute", error))
        }))
    }
}

struct Port(Arc<Memory>);

impl Port {
    async fn write_note(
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

    async fn read_memory(&self, options: Document, cancel: &CancellationToken) -> Result<Document> {
        let request = request::Query::parse(options)?;
        let detail = matches!(request, request::Query::Get(_));
        let owner = self.0.clone();
        let result = self
            .0
            .run(cancel, "query", false, move |conn, _| {
                let warnings = owner.trace_status.warnings();
                sql::query(conn, request, owner.index_history, &warnings)
            })
            .await?;
        self.0.counters.record(&result, detail);
        Ok(result)
    }
}

#[async_trait]
impl MemoryAccess for Port {
    async fn write(
        &self,
        action: &str,
        options: Document,
        cancel: &CancellationToken,
    ) -> Result<Value> {
        self.write_note(action, options, cancel).await
    }

    async fn query(&self, options: Document, cancel: &CancellationToken) -> Result<Document> {
        self.read_memory(options, cancel).await
    }
}

pub(super) type ReadMetrics = [(&'static str, u64, u64); request::SOURCES.len()];

#[derive(Default)]
pub(super) struct ReadCounters {
    reads: [AtomicU64; request::SOURCES.len()],
    hits: [AtomicU64; request::SOURCES.len()],
}

impl ReadCounters {
    pub(super) fn record(&self, result: &Document, detail: bool) {
        // Read counts describe successful results, including the final page after lookahead is removed.
        if detail {
            count_read(result.get("source"), &self.reads);
        } else if let Some(Value::Array(items)) = result.get("items") {
            for item in items {
                count_read(item.get("source"), &self.hits);
            }
        }
    }

    pub(super) fn snapshot(&self) -> ReadMetrics {
        std::array::from_fn(|i| {
            (
                request::SOURCES[i],
                self.reads[i].load(Ordering::Relaxed),
                self.hits[i].load(Ordering::Relaxed),
            )
        })
    }
}

fn count_read(source: Option<&Value>, counters: &[AtomicU64; request::SOURCES.len()]) {
    if let Some(index) = request::SOURCES
        .iter()
        .position(|&kind| source.and_then(Value::as_str) == Some(kind))
    {
        counters[index].fetch_add(1, Ordering::Relaxed);
    }
}

impl Memory {
    async fn drain(&self) -> Result<()> {
        {
            let _admission = self.admission.lock().await;
            self.stopping.cancel();
            self.jobs.close();
        }
        self.jobs.wait().await;
        let _trace_finished = self.trace_running.lock().await;
        Ok(())
    }
}

#[async_trait]
impl Shutdown for Memory {
    async fn shutdown(&self) -> Result<()> {
        self.drain().await
    }
}

#[cfg(test)]
pub(super) mod tests;
