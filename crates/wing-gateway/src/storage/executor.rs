use std::{
    collections::VecDeque,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{Arc, Mutex, mpsc},
    thread,
};

use async_trait::async_trait;
use tokio::sync::oneshot;
use tokio_util::task::{TaskTracker, task_tracker::TaskTrackerToken};

use crate::boundary::{CancellationToken, ErrorKind, GatewayError, Result, Shutdown};

pub(super) struct Jobs {
    pub stop: CancellationToken,
    actors: TaskTracker,
    registration: Mutex<()>,
    blocking: Blocking,
    cleanup_failure: Mutex<Option<Arc<GatewayError>>>,
}

pub(super) fn cancelled() -> GatewayError {
    GatewayError::new(ErrorKind::Cancelled, "storage operation cancelled")
}

type Work = Box<dyn FnOnce() + Send>;
#[derive(Default)]
struct Workers {
    active: usize,
    cleanup: VecDeque<Work>,
    closed: bool,
}

struct Blocking {
    state: Arc<Mutex<Workers>>,
    workers: TaskTracker,
    #[cfg(test)]
    cleanup_queued: tokio::sync::Notify,
}

impl Blocking {
    fn new() -> Self {
        Self {
            state: Arc::new(Mutex::new(Workers::default())),
            workers: TaskTracker::new(),
            #[cfg(test)]
            cleanup_queued: tokio::sync::Notify::new(),
        }
    }

    fn start<T: Send + 'static>(
        &self,
        job: impl FnOnce() -> Result<T> + Send + 'static,
        tracked: Option<TaskTrackerToken>,
    ) -> Result<oneshot::Receiver<Result<T>>> {
        let cleanup = tracked.is_none();
        let (reply, result) = oneshot::channel();
        let work: Work = Box::new(move || {
            let _tracked = tracked;
            if let Err(Err(error)) = reply.send(job())
                && error.kind != ErrorKind::Cancelled
            {
                tracing::warn!(%error, "storage operation failed after the waiter dropped");
            }
        });
        let mut state = self.state.lock().map_err(|_| registration_error())?;
        if state.closed {
            return Err(cancelled());
        }
        let owner = self.state.clone();
        let worker = self.workers.token();
        let (sender, receiver) = mpsc::channel::<Work>();
        // Start new work independently of other blocked filesystem jobs.
        let started = thread::Builder::new()
            .name("wing-storage".into())
            .spawn(move || {
                let _worker = worker;
                if let Ok(work) = receiver.recv() {
                    Self::drain(&owner, work);
                }
            });
        match started {
            Ok(_) => {
                sender.send(work).map_err(|_| registration_error())?;
                state.active += 1;
            }
            Err(error) if cleanup && state.active != 0 => {
                tracing::warn!(%error, "storage worker creation failed; queued an accepted cleanup");
                state.cleanup.push_back(work);
                #[cfg(test)]
                self.cleanup_queued.notify_one();
            }
            Err(error) => return Err(super::disk::io(error)),
        }
        Ok(result)
    }

    fn drain(owner: &Mutex<Workers>, mut work: Work) {
        loop {
            let _ = catch_unwind(AssertUnwindSafe(work));
            let Ok(mut state) = owner.lock() else { return };
            if let Some(cleanup) = state.cleanup.pop_front() {
                work = cleanup;
            } else {
                // A concurrent failed spawn may enqueue cleanup only before this retirement point.
                state.active -= 1;
                return;
            }
        }
    }

    async fn shutdown(&self) -> Result<()> {
        self.state.lock().map_err(|_| registration_error())?.closed = true;
        self.workers.close();
        self.workers.wait().await;
        Ok(())
    }
}

async fn settle<T>(result: oneshot::Receiver<Result<T>>) -> Result<T> {
    result.await.map_err(|error| GatewayError {
        kind: ErrorKind::Internal,
        detail: "storage worker failed".into(),
        source: Some(error.into()),
    })?
}

impl Jobs {
    pub fn new(stop: CancellationToken) -> Self {
        Self {
            stop,
            actors: TaskTracker::new(),
            registration: Mutex::new(()),
            blocking: Blocking::new(),
            cleanup_failure: Mutex::new(None),
        }
    }

    pub fn check(&self, cancel: &CancellationToken) -> Result<()> {
        if self.stop.is_cancelled() || cancel.is_cancelled() {
            return Err(cancelled());
        }
        Ok(())
    }

    pub fn register<T>(
        &self,
        cancel: &CancellationToken,
        start: impl FnOnce(&TaskTracker) -> T,
    ) -> Result<T> {
        let _registration = self.registration.lock().map_err(|_| registration_error())?;
        self.check(cancel)?;
        Ok(start(&self.actors))
    }

    pub async fn run<T: Send + 'static>(
        &self,
        cancel: &CancellationToken,
        job: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let stop = self.stop.clone();
        let request = cancel.clone();
        let tracked = self.register(cancel, TaskTracker::token)?;
        let result = self.blocking.start(
            move || {
                if stop.is_cancelled() || request.is_cancelled() {
                    return Err(cancelled());
                }
                job()
            },
            Some(tracked),
        )?;
        settle(result).await
    }

    // Tracked actors still need to clean up after cancellation and before their join.
    pub async fn cleanup<T: Send + 'static>(
        &self,
        job: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<T> {
        settle(self.blocking.start(job, None)?).await
    }

    pub fn remember_cleanup(&self, result: Result<()>) -> Result<()> {
        result.map_err(|error| {
            let error = Arc::new(error);
            if let Ok(mut failure) = self.cleanup_failure.lock() {
                failure.get_or_insert_with(|| error.clone());
            }
            cleanup_error(error)
        })
    }

    #[cfg(test)]
    pub async fn cleanup_queued(&self) {
        self.blocking.cleanup_queued.notified().await;
    }
}

#[async_trait]
impl Shutdown for Jobs {
    async fn shutdown(&self) -> Result<()> {
        {
            let _registration = self.registration.lock().map_err(|_| registration_error())?;
            self.stop.cancel();
            self.actors.close();
        }
        self.actors.wait().await;
        self.blocking.shutdown().await?;
        match self
            .cleanup_failure
            .lock()
            .map_err(|_| registration_error())?
            .clone()
        {
            Some(error) => Err(cleanup_error(error)),
            None => Ok(()),
        }
    }
}

fn cleanup_error(error: Arc<GatewayError>) -> GatewayError {
    GatewayError {
        kind: error.kind,
        detail: error.detail.clone(),
        source: Some(anyhow::Error::new(error)),
    }
}

fn registration_error() -> GatewayError {
    GatewayError::new(ErrorKind::Internal, "storage task registration failed")
}

#[cfg(test)]
mod tests;
