use std::{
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
}

pub(super) fn cancelled() -> GatewayError {
    GatewayError::new(ErrorKind::Cancelled, "storage operation cancelled")
}

type Work = Box<dyn FnOnce() + Send>;
type Idle = Arc<Mutex<Option<Vec<mpsc::Sender<Work>>>>>;

struct Blocking {
    idle: Idle,
    workers: TaskTracker,
}

impl Blocking {
    fn new() -> Self {
        Self {
            idle: Arc::new(Mutex::new(Some(Vec::new()))),
            workers: TaskTracker::new(),
        }
    }

    fn start<T: Send + 'static>(
        &self,
        job: impl FnOnce() -> Result<T> + Send + 'static,
        tracked: Option<TaskTrackerToken>,
    ) -> Result<oneshot::Receiver<Result<T>>> {
        let (reply, result) = oneshot::channel();
        let work: Work = Box::new(move || {
            let _tracked = tracked;
            if let Err(Err(error)) = reply.send(job())
                && error.kind != ErrorKind::Cancelled
            {
                tracing::warn!(%error, "storage operation failed after the waiter dropped");
            }
        });
        let mut state = self.idle.lock().map_err(|_| registration_error())?;
        let idle = state.as_mut().ok_or_else(cancelled)?;
        if let Some(worker) = idle.pop() {
            worker.send(work).map_err(|_| registration_error())?;
        } else {
            // Blocked filesystem work must leave other SIDs and shared Tokio workers available.
            let owner = Arc::downgrade(&self.idle);
            let worker = self.workers.token();
            thread::Builder::new()
                .name("wing-storage".into())
                .spawn(move || {
                    let _worker = worker;
                    let mut work = work;
                    loop {
                        work();
                        let (sender, receiver) = mpsc::channel();
                        let Some(owner) = owner.upgrade() else { return };
                        {
                            let Ok(mut state) = owner.lock() else { return };
                            let Some(idle) = state.as_mut() else { return };
                            idle.push(sender);
                        }
                        drop(owner);
                        let Ok(next) = receiver.recv() else { return };
                        work = next;
                    }
                })
                .map_err(super::disk::io)?;
        }
        Ok(result)
    }

    async fn shutdown(&self) -> Result<()> {
        self.idle.lock().map_err(|_| registration_error())?.take();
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
        self.blocking.shutdown().await
    }
}

fn registration_error() -> GatewayError {
    GatewayError::new(ErrorKind::Internal, "storage task registration failed")
}
