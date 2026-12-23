use std::sync::{Arc, Mutex};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::boundary::{ErrorKind, GatewayError, Result};

pub(super) const UNIT: usize = 64 << 10;
pub(super) const RESPONSE_UNITS: usize = (512 << 20) / UNIT;

// Charge the wire body, decoded state, copies retained for progress, and queued frames together.
const RESPONSE_WEIGHT: usize = 8;

pub(super) struct ResponseBudget {
    pool: Arc<Semaphore>,
    charge: Mutex<Charge>,
}

#[derive(Default)]
struct Charge {
    bytes: usize,
    permit: Option<OwnedSemaphorePermit>,
}

impl ResponseBudget {
    pub(super) fn new(pool: Arc<Semaphore>) -> Self {
        Self {
            pool,
            charge: Mutex::new(Charge::default()),
        }
    }

    pub(super) fn charge(&self, bytes: usize) -> Result<()> {
        let mut charge = self.charge.lock().expect("response byte budget lock");
        let next = charge
            .bytes
            .saturating_add(bytes.saturating_mul(RESPONSE_WEIGHT));
        let units = next
            .div_ceil(UNIT)
            .saturating_sub(charge.bytes.div_ceil(UNIT));
        if units != 0 {
            let extra = self
                .pool
                .clone()
                .try_acquire_many_owned(units as u32)
                .map_err(|_| {
                    GatewayError::new(
                        ErrorKind::Overloaded,
                        "model provider response byte budget is full",
                    )
                })?;
            if let Some(permit) = charge.permit.as_mut() {
                permit.merge(extra);
            } else {
                charge.permit = Some(extra);
            }
        }
        charge.bytes = next;
        Ok(())
    }
}
