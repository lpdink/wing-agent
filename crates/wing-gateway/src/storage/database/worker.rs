use std::{
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use futures_util::future::{BoxFuture, FutureExt, Shared};
use rusqlite::Connection;
use tokio::{
    runtime::Handle,
    sync::{mpsc, oneshot},
};

use super::{
    check_cancelled,
    connection::{self, Kind},
    rollback, sqlite_error, unavailable,
};
use crate::boundary::{
    CancellationToken, ErrorKind, GatewayError, Result, Shutdown,
    storage::{Database, SqliteJob},
};

pub(super) const QUEUE_CAPACITY: usize = 64;
const MAIN_QUEUE_WAIT: Duration = Duration::from_secs(1);

type Thread = JoinHandle<Result<()>>;

struct Work {
    job: SqliteJob,
    reply: oneshot::Sender<Result<()>>,
    submitted: Instant,
}

pub(super) struct Port {
    tx: mpsc::Sender<Work>,
    stop: CancellationToken,
    main_ready: Option<Arc<AtomicBool>>,
}

#[async_trait]
impl Database for Port {
    fn readiness(&self) -> Option<bool> {
        self.main_ready
            .as_ref()
            .map(|ready| !self.stop.is_cancelled() && ready.load(Ordering::Acquire))
    }

    async fn execute(&self, job: SqliteJob, cancel: &CancellationToken) -> Result<()> {
        check_cancelled(cancel)?;
        if self.stop.is_cancelled() {
            return Err(closed());
        }
        let (reply, result) = oneshot::channel();
        self.tx
            .try_send(Work {
                job,
                reply,
                submitted: Instant::now(),
            })
            .map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => {
                    GatewayError::new(ErrorKind::Overloaded, "SQLite queue is full")
                }
                mpsc::error::TrySendError::Closed(_) => closed(),
            })?;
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

pub(super) fn start(
    path: PathBuf,
    kind: Kind,
    stop: CancellationToken,
) -> Result<(Arc<Port>, Thread, oneshot::Receiver<()>)> {
    let (tx, rx) = mpsc::channel(QUEUE_CAPACITY);
    let (ready, started) = oneshot::channel();
    let main_ready = (kind == Kind::Main).then(|| Arc::new(AtomicBool::new(false)));
    let port = Arc::new(Port {
        tx,
        stop: stop.clone(),
        main_ready: main_ready.clone(),
    });
    let runtime = Handle::current();
    let worker = thread::Builder::new()
        .name(kind.name().into())
        .spawn(move || run(runtime, path, kind, rx, stop, (ready, main_ready)))
        .map_err(|error| unavailable("Cannot start SQLite owner", error))?;
    Ok((port, worker, started))
}

enum State {
    Active(Option<Connection>),
    Disabled(Arc<GatewayError>),
}

impl State {
    fn execute(&mut self, path: &Path, kind: Kind, job: SqliteJob) -> Result<()> {
        let slot = match self {
            Self::Active(slot) => slot,
            Self::Disabled(error) => return Err(unavailable(error.detail.clone(), error.clone())),
        };
        let conn = match slot {
            Some(conn) => conn,
            None => slot.insert(connection::connect(
                path,
                Kind::Memory,
                &CancellationToken::new(),
            )?),
        };
        let mut result = catch_unwind(AssertUnwindSafe(|| job(conn))).unwrap_or_else(|_| {
            Err(GatewayError::new(
                ErrorKind::WriteUncertain,
                "SQLite job panicked; verify its effects before retrying",
            ))
        });
        if !conn.is_autocommit() {
            if let Err(error) = rollback(conn) {
                self.disable(path, error);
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
        if let Err(error) = conn.busy_timeout(kind.busy_timeout()) {
            self.disable(path, sqlite_error(error));
        }
        result
    }

    fn disable(&mut self, path: &Path, error: GatewayError) {
        tracing::error!(path = %path.display(), cause = ?error, "SQLite connection disabled");
        *self = Self::Disabled(Arc::new(error));
    }
}

fn run(
    runtime: Handle,
    path: PathBuf,
    kind: Kind,
    mut rx: mpsc::Receiver<Work>,
    stop: CancellationToken,
    (ready, main_ready): (oneshot::Sender<()>, Option<Arc<AtomicBool>>),
) -> Result<()> {
    let mut state = State::Active(None);
    if let Some(mark) = &main_ready {
        match connection::connect(&path, kind, &stop) {
            Ok(conn) => {
                state = State::Active(Some(conn));
                mark.store(true, Ordering::Release);
            }
            Err(error) if error.kind == ErrorKind::Cancelled => return Ok(()),
            Err(error) => state.disable(&path, error),
        }
    }
    let _ = ready.send(());

    loop {
        let work = runtime.block_on(async {
            tokio::select! {
                biased;
                () = stop.cancelled() => rx.close(),
                work = rx.recv() => return work,
            }
            rx.recv().await
        });
        let Some(work) = work else { break };
        let result = if stop.is_cancelled() {
            Err(GatewayError::new(
                ErrorKind::Cancelled,
                "SQLite owner stopped before the job started",
            ))
        } else if kind == Kind::Main && work.submitted.elapsed() >= MAIN_QUEUE_WAIT {
            Err(GatewayError::new(
                ErrorKind::TimedOut,
                "SQLite job expired in the main queue before it started",
            ))
        } else {
            state.execute(&path, kind, work.job)
        };
        if let Some(mark) = &main_ready
            && matches!(state, State::Disabled(_))
        {
            mark.store(false, Ordering::Release);
        }
        if let Err(Err(error)) = work.reply.send(result) {
            tracing::warn!(database = kind.name(), cause = %error, "SQLite job failed after the waiter dropped");
        }
    }
    if let Some(mark) = main_ready {
        mark.store(false, Ordering::Release);
    }
    if let State::Active(Some(conn)) = state {
        conn.close()
            .map_err(|(_, error)| unavailable("Cannot close SQLite connection", error))?;
    }
    Ok(())
}

type Joined = Shared<BoxFuture<'static, std::result::Result<(), Arc<GatewayError>>>>;

pub(super) struct Memory {
    path: PathBuf,
    stop: CancellationToken,
    worker: Mutex<Option<(Arc<Port>, Thread)>>,
}

impl Memory {
    pub(super) fn new(path: PathBuf, stop: CancellationToken) -> Self {
        Self {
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
        let (port, thread, _) = start(self.path.clone(), Kind::Memory, self.stop.clone())?;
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

pub(super) struct Owners {
    stop: CancellationToken,
    joined: Joined,
}

impl Owners {
    pub(super) fn new(stop: CancellationToken, main: Thread, memory: Arc<Memory>) -> Self {
        let joined = async move {
            tokio::task::spawn_blocking(move || {
                let main = join(main);
                let memory = memory.take_thread().map_or(Ok(()), join);
                main.and(memory)
            })
            .await
            .map_err(|error| unavailable("SQLite join task failed", error))?
            .map_err(Arc::new)
        }
        .boxed()
        .shared();
        Self { stop, joined }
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
        self.stop.cancel();
        self.joined.clone().await.map_err(|error| GatewayError {
            kind: error.kind,
            detail: error.detail.clone(),
            source: Some(anyhow::Error::new(error)),
        })
    }
}
