use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::task::TaskTracker;

use crate::boundary::{CancellationToken, ErrorKind, GatewayError, Result, Shutdown};

const RUNNING: u32 = 8;
const BACKGROUND: u32 = 2;
const ADMITTED: usize = 64;

pub(super) struct Jobs {
    pub stop: CancellationToken,
    foreground: Arc<Semaphore>,
    background: Arc<Semaphore>,
    admitted: Arc<Semaphore>,
    actors: TaskTracker,
    registration: Mutex<()>,
}

pub(super) fn cancelled() -> GatewayError {
    GatewayError::new(ErrorKind::Cancelled, "storage operation cancelled")
}

pub(super) fn overloaded() -> GatewayError {
    GatewayError::new(ErrorKind::Overloaded, "storage queue is full")
}

impl Jobs {
    pub fn new(stop: CancellationToken) -> Self {
        Self {
            stop,
            foreground: Arc::new(Semaphore::new(RUNNING as usize)),
            background: Arc::new(Semaphore::new(BACKGROUND as usize)),
            admitted: Arc::new(Semaphore::new(ADMITTED)),
            actors: TaskTracker::new(),
            registration: Mutex::new(()),
        }
    }

    pub fn check(&self, cancel: &CancellationToken) -> Result<()> {
        if self.stop.is_cancelled() || cancel.is_cancelled() {
            return Err(cancelled());
        }
        Ok(())
    }

    pub fn admit(&self, cancel: &CancellationToken) -> Result<OwnedSemaphorePermit> {
        self.check(cancel)?;
        self.admitted
            .clone()
            .try_acquire_owned()
            .map_err(|_| overloaded())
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
        let admission = self.admit(cancel)?;
        self.accepted(cancel, admission, false, job).await
    }

    pub async fn background<T: Send + 'static>(
        &self,
        cancel: &CancellationToken,
        job: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let admission = self.admit(cancel)?;
        self.accepted(cancel, admission, true, job).await
    }

    pub async fn accepted<T: Send + 'static>(
        &self,
        cancel: &CancellationToken,
        admission: OwnedSemaphorePermit,
        background: bool,
        job: impl FnOnce() -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let slots = if background {
            &self.background
        } else {
            &self.foreground
        };
        let slot = tokio::select! {
            biased;
            _ = self.stop.cancelled() => return Err(cancelled()),
            _ = cancel.cancelled() => return Err(cancelled()),
            slot = slots.clone().acquire_owned() => slot.map_err(|_| cancelled())?,
        };
        let stop = self.stop.clone();
        let request = cancel.clone();
        // Permits and the caller's session guard follow the closure even if its waiter is dropped.
        let work = self.register(cancel, |actors| {
            actors.spawn_blocking(move || {
                let (_slot, _admission) = (slot, admission);
                if stop.is_cancelled() || request.is_cancelled() {
                    return Err(cancelled());
                }
                job()
            })
        })?;
        work.await.map_err(|error| {
            let mut failure = GatewayError::new(ErrorKind::Internal, "storage worker failed");
            failure.source = Some(error.into());
            failure
        })?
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
        Ok(())
    }
}

fn registration_error() -> GatewayError {
    GatewayError::new(ErrorKind::Internal, "storage task registration failed")
}
