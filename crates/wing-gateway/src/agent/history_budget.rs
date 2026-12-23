use std::sync::{
    Arc, LazyLock,
    atomic::{AtomicUsize, Ordering},
};

use tokio::sync::Semaphore;

use crate::boundary::{ErrorKind, GatewayError, Result};

const GIB: usize = 1024 * 1024 * 1024;
pub(super) static LIVE: Semaphore = Semaphore::const_new(256);
pub(super) static HYDRATIONS: Semaphore = Semaphore::const_new(64);
pub(super) static REWRITES: Semaphore = Semaphore::const_new(16);
pub(super) static BULK: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(2)));
pub(super) static PAIRS: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(2)));
pub(super) static CONFIRMATIONS: LazyLock<Arc<Semaphore>> =
    LazyLock::new(|| Arc::new(Semaphore::new(2)));
pub(super) static RESIDENT: Budget = Budget::new(2 * GIB);
pub(super) static REPLAY: Budget = Budget::new(3 * GIB);
pub(super) static PENDING: Budget = Budget::new(GIB / 2);

pub(super) fn capacity_error(label: &str) -> GatewayError {
    GatewayError::new(
        ErrorKind::Overloaded,
        format!("agent history {label} capacity exhausted"),
    )
    .with_code("agent_history_capacity")
}

pub(super) struct Budget {
    used: AtomicUsize,
    limit: usize,
}

impl Budget {
    pub(super) const fn new(limit: usize) -> Self {
        Self {
            used: AtomicUsize::new(0),
            limit,
        }
    }

    pub(super) fn reserve(&'static self, bytes: usize) -> Result<Lease> {
        let mut lease = Lease {
            budget: self,
            bytes: 0,
        };
        lease.resize(bytes)?;
        Ok(lease)
    }
}

pub(in crate::agent) struct Lease {
    budget: &'static Budget,
    bytes: usize,
}

impl Lease {
    pub(super) fn size(&self) -> usize {
        self.bytes
    }

    pub(super) fn resize(&mut self, bytes: usize) -> Result<()> {
        if let Some(additional) = bytes.checked_sub(self.bytes) {
            if additional != 0 {
                self.budget
                    .used
                    .try_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                        used.checked_add(additional)
                            .filter(|total| *total <= self.budget.limit)
                    })
                    .map_err(|_| capacity_error("byte"))?;
            }
        } else {
            self.release_to(bytes);
        }
        self.bytes = bytes;
        Ok(())
    }

    pub(super) fn release_to(&mut self, bytes: usize) {
        self.budget
            .used
            .fetch_sub(self.bytes - bytes, Ordering::AcqRel);
        self.bytes = bytes;
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.budget.used.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}
