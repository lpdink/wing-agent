use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_util::task::TaskTracker;

use crate::boundary::{CancellationToken, ErrorKind, GatewayError, Result, Shutdown};

const RUNNING: u32 = 8;
const BACKGROUND: u32 = 2;
const ADMITTED: usize = 64;

const BYTE_UNIT: usize = 64 * 1024;
const HISTORY_UNITS: usize = 4096;
const READER_LIMIT: usize = 64;

pub(super) struct ByteLease {
    pool: Option<Arc<Semaphore>>,
    permits: Vec<OwnedSemaphorePermit>,
    units: usize,
}

impl ByteLease {
    pub fn new(pool: Option<Arc<Semaphore>>) -> Self {
        Self {
            pool,
            permits: Vec::new(),
            units: 0,
        }
    }

    pub fn reserve(&mut self, bytes: usize) -> Result<()> {
        let units = bytes.div_ceil(BYTE_UNIT);
        if units > self.units
            && let Some(pool) = &self.pool
        {
            let count = u32::try_from(units - self.units).map_err(|_| overloaded())?;
            self.permits.push(
                pool.clone()
                    .try_acquire_many_owned(count)
                    .map_err(|_| overloaded())?,
            );
            self.units = units;
        }
        Ok(())
    }

    pub fn release(&mut self) {
        self.permits.clear();
        self.units = 0;
    }
}

pub(super) struct Jobs {
    pub stop: CancellationToken,
    foreground: Arc<Semaphore>,
    background: Arc<Semaphore>,
    pub readers: Arc<Semaphore>,
    pub read_bytes: Arc<Semaphore>,
    pub append_bytes: Arc<Semaphore>,
    append_requests: Arc<Semaphore>,
    pub memory_bytes: Arc<Semaphore>,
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
            readers: Arc::new(Semaphore::new(READER_LIMIT)),
            read_bytes: Arc::new(Semaphore::new(HISTORY_UNITS)),
            append_bytes: Arc::new(Semaphore::new(HISTORY_UNITS)),
            append_requests: Arc::new(Semaphore::new(HISTORY_UNITS)),
            memory_bytes: Arc::new(Semaphore::new(HISTORY_UNITS)),
            admitted: Arc::new(Semaphore::new(ADMITTED)),
            actors: TaskTracker::new(),
            registration: Mutex::new(()),
        }
    }

    pub async fn charge_history(
        &self,
        records: &[crate::boundary::Document],
        cancel: &CancellationToken,
    ) -> Result<ByteLease> {
        use serde_json::Value;
        let mut charge = ByteLease::new(Some(self.append_requests.clone()));
        let mut bytes = 0usize;
        let mut countdown = 1024;
        for record in records {
            bytes =
                bytes.saturating_add(record.keys().map(|key| key.capacity() + 64).sum::<usize>());
            let mut levels: Vec<Box<dyn Iterator<Item = &Value> + Send>> =
                vec![Box::new(record.values())];
            while let Some(level) = levels.last_mut() {
                match level.next() {
                    Some(value) => {
                        let extra = match value {
                            Value::String(text) => text.capacity(),
                            Value::Object(object) => {
                                levels.push(Box::new(object.values()));
                                object.keys().map(|key| key.capacity() + 64).sum::<usize>()
                            }
                            Value::Array(values) => {
                                levels.push(Box::new(values.iter()));
                                0
                            }
                            _ => 0,
                        };
                        bytes = bytes.saturating_add(std::mem::size_of::<Value>() + extra);
                        charge.reserve(bytes)?;
                        countdown -= 1;
                        if countdown == 0 {
                            self.check(cancel)?;
                            tokio::task::coop::consume_budget().await;
                            countdown = 1024;
                        }
                    }
                    None => {
                        levels.pop();
                    }
                }
            }
        }
        self.check(cancel)?;
        charge.reserve(bytes)?;
        Ok(charge)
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
