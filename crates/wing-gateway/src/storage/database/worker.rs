use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use async_trait::async_trait;
use futures_util::future::{BoxFuture, FutureExt, Shared};
use rusqlite::Connection;
use tokio::{
    runtime::Handle,
    sync::{mpsc, oneshot},
};

use tokio_util::sync::DropGuard;

use super::{
    DatabaseReadiness, cancelled_error, check_cancelled,
    connection::{self, Kind},
    rollback, sqlite_error, unavailable,
};
use crate::boundary::{
    CancellationToken, ErrorKind, GatewayError, Result, Shutdown,
    storage::{Database, SqliteJob},
};

const READ_INTERRUPT_INTERVAL: Duration = Duration::from_millis(10);

type Thread = JoinHandle<Result<()>>;

struct Work {
    job: SqliteJob,
    reply: oneshot::Sender<Result<()>>,
    read_cancel: Option<CancellationToken>,
}

pub(super) struct Port {
    tx: mpsc::UnboundedSender<Work>,
    stop: CancellationToken,
    kind: Kind,
    readiness: DatabaseReadiness,
}

impl Port {
    pub(super) fn database_readiness(&self) -> DatabaseReadiness {
        self.readiness.clone()
    }
}

#[async_trait]
impl Database for Port {
    fn readiness(&self) -> Option<bool> {
        (self.kind == Kind::Main).then(|| self.readiness.is_ready())
    }

    async fn execute(&self, job: SqliteJob, cancel: &CancellationToken) -> Result<()> {
        check_cancelled(cancel)?;
        if self.stop.is_cancelled() {
            return Err(closed());
        }
        let (reply, result) = oneshot::channel();
        let read_cancel = self.kind.is_reader().then(|| cancel.child_token());
        let _cancel_on_drop = read_cancel.clone().map(CancellationToken::drop_guard);
        self.tx
            .send(Work {
                job,
                reply,
                read_cancel,
            })
            .map_err(|_| closed())?;
        result.await.map_err(|_| {
            GatewayError::new(
                ErrorKind::WriteUncertain,
                "SQLite owner exited without settling an accepted job",
            )
        })?
    }
}

fn closed() -> GatewayError {
    GatewayError::new(ErrorKind::Unavailable, "SQLite owner is closed")
}

pub(super) struct FailedPort(pub(super) Arc<GatewayError>);

#[async_trait]
impl Database for FailedPort {
    async fn execute(&self, _: SqliteJob, cancel: &CancellationToken) -> Result<()> {
        check_cancelled(cancel)?;
        Err(GatewayError {
            kind: self.0.kind,
            detail: self.0.detail.clone(),
            source: Some(anyhow::Error::new(self.0.clone())),
        })
    }
}

pub(super) enum CloseOrder {
    Writer {
        reader_stop: CancellationToken,
        readers_closed: Vec<CancellationToken>,
        writer_close: Arc<Mutex<()>>,
    },
    Reader {
        _closed: DropGuard,
    },
    Independent,
}

pub(super) fn start(
    path: PathBuf,
    kind: Kind,
    stop: CancellationToken,
    close_order: CloseOrder,
) -> Result<(Arc<Port>, Thread, oneshot::Receiver<()>)> {
    let (tx, rx) = mpsc::unbounded_channel();
    let (ready, started) = oneshot::channel();
    let readiness = DatabaseReadiness {
        ready: Arc::new(AtomicBool::new(false)),
        stop: stop.clone(),
    };
    let port = Arc::new(Port {
        tx,
        stop: stop.clone(),
        kind,
        readiness: readiness.clone(),
    });
    let runtime = Handle::current();
    let work = Worker {
        runtime,
        path,
        kind,
        stop,
        readiness,
    };
    let worker = thread::Builder::new()
        .name(kind.name().into())
        .spawn(move || work.run(rx, ready, close_order))
        .map_err(|error| unavailable("Cannot start SQLite owner", error))?;
    Ok((port, worker, started))
}

enum State {
    Active(Option<Connection>),
    Disabled {
        error: Arc<GatewayError>,
        quarantined: Option<Connection>,
    },
}

impl State {
    fn execute(
        &mut self,
        owner: &Worker,
        job: SqliteJob,
        read_cancel: Option<CancellationToken>,
    ) -> Result<()> {
        let slot = match self {
            Self::Active(slot) => slot,
            Self::Disabled { error, .. } => {
                return Err(unavailable(error.detail.clone(), error.clone()));
            }
        };
        let conn = match slot {
            Some(conn) => conn,
            None => {
                let conn = connection::connect(&owner.path, Kind::Memory, &owner.stop)?;
                check_cancelled(&owner.stop)?;
                slot.insert(conn)
            }
        };
        let mut result = match read_cancel {
            Some(cancel) => owner.read(conn, job, cancel),
            None => run_job(conn, job),
        };
        if !conn.is_autocommit() {
            if let Err(error) = rollback(conn) {
                self.disable(owner, error);
                return Err(GatewayError::new(
                    ErrorKind::WriteUncertain,
                    "SQLite rollback failed; connection disabled",
                ));
            }
            if result.is_ok() {
                result = Err(GatewayError::new(
                    ErrorKind::Internal,
                    "SQLite job returned with an uncommitted transaction",
                ));
            }
        }
        if let Err(error) = conn.busy_timeout(owner.kind.busy_timeout()) {
            self.disable(owner, sqlite_error(error));
        }
        result
    }

    fn disable(&mut self, owner: &Worker, error: GatewayError) {
        owner.set_ready(false);
        tracing::error!(path = %owner.path.display(), owner = owner.kind.name(), cause = ?error, "SQLite connection disabled");
        let quarantined = match self {
            Self::Active(connection) => connection.take(),
            Self::Disabled { quarantined, .. } => quarantined.take(),
        };
        *self = Self::Disabled {
            error: Arc::new(error),
            quarantined,
        };
    }
}

fn run_job(conn: &mut Connection, job: SqliteJob) -> Result<()> {
    catch_unwind(AssertUnwindSafe(|| job(conn))).unwrap_or_else(|_| {
        Err(GatewayError::new(
            ErrorKind::WriteUncertain,
            "SQLite job panicked; verify its effects before retrying",
        ))
    })
}

struct Worker {
    runtime: Handle,
    path: PathBuf,
    kind: Kind,
    stop: CancellationToken,
    readiness: DatabaseReadiness,
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.set_ready(false);
    }
}

impl Worker {
    fn set_ready(&self, ready: bool) {
        self.readiness.ready.store(ready, Ordering::Release);
    }

    fn run(
        &self,
        mut rx: mpsc::UnboundedReceiver<Work>,
        ready: oneshot::Sender<()>,
        close_order: CloseOrder,
    ) -> Result<()> {
        let mut state = State::Active(None);
        if self.kind != Kind::Memory {
            match connection::connect(&self.path, self.kind, &self.stop) {
                Ok(conn) => {
                    state = State::Active(Some(conn));
                    self.set_ready(true);
                }
                Err(error) if error.kind == ErrorKind::Cancelled => return Ok(()),
                Err(error) => state.disable(self, error),
            }
        }
        let _ = ready.send(());
        let mut close_failure = None;
        while let Some(work) = self.runtime.block_on(async {
            tokio::select! {
                biased;
                () = self.stop.cancelled() => rx.close(),
                work = rx.recv() => return work,
            }
            rx.recv().await
        }) {
            let result = self.execute(&mut state, work.job, work.read_cancel);
            if let Err(Err(error)) = work.reply.send(result)
                && error.kind != ErrorKind::Cancelled
            {
                tracing::warn!(database = self.kind.name(), cause = %error, "SQLite job failed after the waiter dropped");
            }
            if let State::Disabled { quarantined, .. } = &mut state
                && let Some(conn) = quarantined.take()
                && let Err(error) = self.close(conn, &close_order)
            {
                tracing::error!(?error, "Failed to close quarantined SQLite connection");
                close_failure = Some(error);
            }
        }
        self.set_ready(false);
        if let State::Active(Some(conn)) = state {
            self.close(conn, &close_order)?;
        }
        close_failure.map_or(Ok(()), Err)
    }

    fn close(&self, conn: Connection, close_order: &CloseOrder) -> Result<()> {
        let _writer = match close_order {
            CloseOrder::Writer {
                reader_stop,
                readers_closed,
                writer_close,
            } => {
                reader_stop.cancel();
                self.runtime.block_on(async {
                    for closed in readers_closed {
                        closed.cancelled().await;
                    }
                });
                // Concurrent closes can both miss the last-writer WAL checkpoint.
                Some(
                    writer_close
                        .lock()
                        .unwrap_or_else(|error| error.into_inner()),
                )
            }
            _ => None,
        };
        conn.close()
            .map_err(|(_, error)| unavailable("Cannot close SQLite connection", error))
    }

    fn execute(
        &self,
        state: &mut State,
        job: SqliteJob,
        read_cancel: Option<CancellationToken>,
    ) -> Result<()> {
        if self.stop.is_cancelled() {
            self.set_ready(false);
            return Err(GatewayError::new(
                ErrorKind::Cancelled,
                "SQLite owner stopped before the job started",
            ));
        }
        if let Some(cancel) = &read_cancel {
            check_cancelled(cancel)?;
        }
        state.execute(self, job, read_cancel)
    }

    fn read(&self, conn: &mut Connection, job: SqliteJob, cancel: CancellationToken) -> Result<()> {
        let stop = self.stop.clone();
        let interrupt = conn.get_interrupt_handle();
        let request = cancel.clone();
        let watcher = self.runtime.spawn(async move {
            tokio::select! {
                () = stop.cancelled() => (),
                () = request.cancelled() => (),
            }
            // SQLite consumes interrupts at statement boundaries. Ops owns its progress handler.
            let mut retry = tokio::time::interval(READ_INTERRUPT_INTERVAL);
            retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                retry.tick().await;
                interrupt.interrupt();
            }
        });
        // Ops may replace this default handler with one that also enforces its own deadline.
        let request = cancel.clone();
        let stop = self.stop.clone();
        let result = conn
            .progress_handler(
                1024,
                Some(move || request.is_cancelled() || stop.is_cancelled()),
            )
            .map_err(sqlite_error)
            .and_then(|()| run_job(conn, job));
        watcher.abort();
        // Settle this interrupt before reusing the connection for rollback or the next job.
        let _ = self.runtime.block_on(watcher);
        conn.progress_handler(0, None::<fn() -> bool>)
            .map_err(sqlite_error)?;
        if cancel.is_cancelled() || self.stop.is_cancelled() {
            return Err(cancelled_error());
        }
        result
    }
}

type Joined = Shared<BoxFuture<'static, std::result::Result<(), Arc<GatewayError>>>>;

pub(super) struct MemoryReads {
    path: PathBuf,
    jobs: super::super::executor::Jobs,
}

#[async_trait]
impl Database for MemoryReads {
    async fn execute(&self, job: SqliteJob, cancel: &CancellationToken) -> Result<()> {
        if self.jobs.stop.is_cancelled() {
            return Err(closed());
        }
        let path = self.path.clone();
        let request = cancel.child_token();
        let _cancel_on_drop = request.clone().drop_guard();
        let in_sql = request.clone();
        let stop = self.jobs.stop.clone();
        self.jobs
            .run(&request, move || {
                let mut conn = connection::connect_memory_read(&path)?;
                let request = in_sql.clone();
                let shutdown = stop.clone();
                conn.progress_handler(
                    1024,
                    Some(move || request.is_cancelled() || shutdown.is_cancelled()),
                )
                .map_err(sqlite_error)?;
                check_cancelled(&stop)?;
                check_cancelled(&in_sql)?;
                let result = run_job(&mut conn, job);
                if !conn.is_autocommit() {
                    conn.progress_handler(0, None::<fn() -> bool>)
                        .map_err(sqlite_error)?;
                    rollback(&conn)?;
                    result?;
                    return Err(GatewayError::new(
                        ErrorKind::Internal,
                        "Memory read left an open transaction",
                    ));
                }
                check_cancelled(&stop)?;
                check_cancelled(&in_sql)?;
                result
            })
            .await
    }
}

pub(super) struct Memory {
    path: PathBuf,
    stop: CancellationToken,
    worker: Mutex<Option<(Arc<Port>, Thread)>>,
    pub(super) reads: Arc<MemoryReads>,
}

impl Memory {
    pub(super) fn new(path: PathBuf, stop: CancellationToken) -> Self {
        Self {
            reads: Arc::new(MemoryReads {
                path: path.clone(),
                jobs: super::super::executor::Jobs::new(stop.child_token()),
            }),
            path,
            stop,
            worker: Mutex::new(None),
        }
    }

    fn port(&self) -> Result<Arc<Port>> {
        let mut worker = self.worker.lock().unwrap();
        if self.stop.is_cancelled() {
            return Err(closed());
        }
        if let Some((port, _)) = worker.as_ref() {
            return Ok(port.clone());
        }
        let (port, thread, _) = start(
            self.path.clone(),
            Kind::Memory,
            self.stop.clone(),
            CloseOrder::Independent,
        )?;
        *worker = Some((port.clone(), thread));
        Ok(port)
    }

    fn take_thread(&self) -> Option<Thread> {
        self.worker.lock().unwrap().take().map(|(_, thread)| thread)
    }
}

#[async_trait]
impl Database for Memory {
    async fn execute(&self, job: SqliteJob, cancel: &CancellationToken) -> Result<()> {
        check_cancelled(cancel)?;
        self.port()?.execute(job, cancel).await
    }
}

struct OwnerThreads {
    main: Option<Thread>,
    reader: Option<Thread>,
    audit_writer: Option<Thread>,
    audit_witness: Option<Thread>,
    memory: Option<Thread>,
}

pub(super) struct Joiner {
    start: Option<oneshot::Sender<OwnerThreads>>,
    joined: oneshot::Receiver<Result<()>>,
    pub(super) main: Option<Thread>,
    pub(super) reader: Option<Thread>,
    pub(super) audit_writer: Option<Thread>,
    pub(super) audit_witness: Option<Thread>,
}

impl Joiner {
    pub(super) fn start() -> Result<Self> {
        let (start, work) = oneshot::channel::<OwnerThreads>();
        let (reply, joined) = oneshot::channel();
        // Reserve the join thread before opening any connections, including under OS exhaustion.
        thread::Builder::new()
            .name("wing-sqlite-join".into())
            .spawn(move || {
                if let Ok(threads) = work.blocking_recv() {
                    let reader = threads.reader.map_or(Ok(()), join);
                    let audit_witness = threads.audit_witness.map_or(Ok(()), join);
                    let audit_writer = threads.audit_writer.map_or(Ok(()), join);
                    let main = threads.main.map_or(Ok(()), join);
                    let memory = threads.memory.map_or(Ok(()), join);
                    if let Err(Err(error)) = reply.send(
                        main.and(reader)
                            .and(audit_writer)
                            .and(audit_witness)
                            .and(memory),
                    ) {
                        tracing::error!(%error, "SQLite shutdown failed after its waiter dropped");
                    }
                }
            })
            .map_err(|error| unavailable("Cannot start SQLite join thread", error))?;
        Ok(Self {
            start: Some(start),
            joined,
            main: None,
            reader: None,
            audit_writer: None,
            audit_witness: None,
        })
    }

    fn handoff(&mut self, memory: Option<Thread>) -> Result<()> {
        if let Some(start) = self.start.take() {
            start
                .send(OwnerThreads {
                    main: self.main.take(),
                    reader: self.reader.take(),
                    audit_writer: self.audit_writer.take(),
                    audit_witness: self.audit_witness.take(),
                    memory,
                })
                .map_err(|_| {
                    GatewayError::new(
                        ErrorKind::Internal,
                        "SQLite join thread exited before receiving owners",
                    )
                })?;
        }
        Ok(())
    }

    async fn finish(mut self, memory: Option<Thread>) -> Result<()> {
        self.handoff(memory)?;
        (&mut self.joined)
            .await
            .map_err(|error| unavailable("SQLite join task failed", error))?
    }
}

impl Drop for Joiner {
    fn drop(&mut self) {
        // Startup can be abandoned before an Owners value takes over shutdown.
        if let Err(error) = self.handoff(None) {
            tracing::error!(%error, "Could not hand off SQLite owners for shutdown");
        }
    }
}

pub(super) struct Owners {
    stop: CancellationToken,
    readiness: DatabaseReadiness,
    joined: Joined,
}

impl Owners {
    pub(super) fn new(
        stop: CancellationToken,
        readiness: DatabaseReadiness,
        joiner: Joiner,
        memory: Arc<Memory>,
    ) -> Self {
        let joined = async move {
            let memory_reads = memory.reads.jobs.shutdown().await;
            joiner
                .finish(memory.take_thread())
                .await
                .and(memory_reads)
                .map_err(Arc::new)
        }
        .boxed()
        .shared();
        Self {
            stop,
            readiness,
            joined,
        }
    }
}

fn join(thread: Thread) -> Result<()> {
    thread
        .join()
        .map_err(|_| GatewayError::new(ErrorKind::Internal, "SQLite owner panicked"))?
}

#[async_trait]
impl Shutdown for Owners {
    async fn shutdown(&self) -> Result<()> {
        self.readiness.ready.store(false, Ordering::Release);
        self.stop.cancel();
        self.joined.clone().await.map_err(|error| GatewayError {
            kind: error.kind,
            detail: error.detail.clone(),
            source: Some(anyhow::Error::new(error)),
        })
    }
}
