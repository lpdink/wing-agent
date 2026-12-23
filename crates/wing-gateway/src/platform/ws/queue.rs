use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use tokio::{
    sync::{mpsc, oneshot},
    time::Instant,
};

use crate::boundary::{CancellationToken, ErrorKind, GatewayError, Result};

use super::wire::Payload;

#[derive(Default)]
struct Usage {
    slots: usize,
    bytes: usize,
}

pub(super) struct Budget {
    used: Mutex<Usage>,
    max_slots: usize,
    max_bytes: usize,
    shared: Option<Arc<Budget>>,
}

impl Budget {
    pub(super) fn new(max_slots: usize, max_bytes: usize) -> Arc<Self> {
        Self::with_shared(max_slots, max_bytes, None)
    }

    pub(super) fn with_shared(
        max_slots: usize,
        max_bytes: usize,
        shared: Option<Arc<Budget>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            used: Mutex::default(),
            max_slots,
            max_bytes,
            shared,
        })
    }

    pub(super) fn bytes(&self) -> usize {
        self.used.lock().unwrap().bytes
    }

    pub(super) fn reserve(self: &Arc<Self>, bytes: usize) -> Result<Charge> {
        let mut charge = Charge {
            budget: self.clone(),
            slots: 0,
            bytes: 0,
        };
        charge.resize(1, bytes)?;
        Ok(charge)
    }
}

pub(super) struct Charge {
    budget: Arc<Budget>,
    slots: usize,
    bytes: usize,
}

impl Charge {
    pub(super) fn resize(&mut self, slots: usize, bytes: usize) -> Result<()> {
        let mut used = self.budget.used.lock().unwrap();
        let next_slots = (used.slots - self.slots).saturating_add(slots);
        let next_bytes = (used.bytes - self.bytes).saturating_add(bytes);
        if next_slots > self.budget.max_slots || next_bytes > self.budget.max_bytes {
            return Err(GatewayError::new(
                ErrorKind::Overloaded,
                "WebSocket queue exceeds frame or byte limit",
            ));
        }
        if let Some(shared) = &self.budget.shared {
            let mut global = shared.used.lock().unwrap();
            let next = (global.bytes - self.bytes).saturating_add(bytes);
            if next > shared.max_bytes {
                return Err(GatewayError::new(
                    ErrorKind::Overloaded,
                    "WebSocket process queue byte limit exceeded",
                ));
            }
            global.bytes = next;
        }
        *used = Usage {
            slots: next_slots,
            bytes: next_bytes,
        };
        (self.slots, self.bytes) = (slots, bytes);
        Ok(())
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        let mut used = self.budget.used.lock().unwrap();
        used.slots -= self.slots;
        used.bytes -= self.bytes;
        if let Some(shared) = &self.budget.shared {
            shared.used.lock().unwrap().bytes -= self.bytes;
        }
    }
}

pub(super) struct Receipt {
    pub(super) deadline: tokio::time::Instant,
    pub(super) cancel: CancellationToken,
    complete: Option<oneshot::Sender<Result<()>>>,
}

impl Receipt {
    pub(super) fn new(
        deadline: tokio::time::Instant,
        cancel: CancellationToken,
    ) -> (Self, oneshot::Receiver<Result<()>>) {
        let (complete, receiver) = oneshot::channel();
        (
            Self {
                deadline,
                cancel,
                complete: Some(complete),
            },
            receiver,
        )
    }

    pub(super) fn finish(&mut self, result: Result<()>) {
        if let Some(complete) = self.complete.take() {
            let _ = complete.send(result);
        }
    }
}

impl Drop for Receipt {
    fn drop(&mut self) {
        self.finish(Err(GatewayError::new(
            ErrorKind::Unavailable,
            "WebSocket closed before tool call was written",
        )));
    }
}

pub(super) struct QueuedPayload {
    pub(super) payload: Payload,
    chunked: AtomicBool,
}

impl QueuedPayload {
    pub(super) fn new(payload: Payload) -> Arc<Self> {
        Arc::new(Self {
            payload,
            chunked: AtomicBool::new(false),
        })
    }

    pub(super) fn first_split(&self, frame_count: usize) -> bool {
        frame_count > 1 && !self.chunked.swap(true, Ordering::Relaxed)
    }
}

pub(super) struct Pending {
    pub(super) payload: Arc<QueuedPayload>,
    pub(super) charge: Charge,
    pub(super) receipt: Option<Receipt>,
    pub(super) queued: Instant,
}

pub(super) struct Outbox {
    budget: Arc<Budget>,
    sender: mpsc::Sender<Pending>,
    order: Mutex<()>,
}

impl Outbox {
    pub(super) fn new(
        slots: usize,
        bytes: usize,
        shared: Arc<Budget>,
    ) -> (Self, mpsc::Receiver<Pending>) {
        let (sender, receiver) = mpsc::channel(slots);
        (
            Self {
                budget: Budget::with_shared(slots, bytes, Some(shared)),
                sender,
                order: Mutex::default(),
            },
            receiver,
        )
    }

    pub(super) fn pending_bytes(&self) -> usize {
        self.budget.bytes()
    }

    pub(super) fn push(
        &self,
        payload: Arc<QueuedPayload>,
        bytes: usize,
        receipt: Option<Receipt>,
    ) -> Result<()> {
        let _order = self.order.lock().unwrap();
        let charge = self.budget.reserve(bytes)?;
        self.sender
            .try_send(Pending {
                payload,
                charge,
                receipt,
                queued: Instant::now(),
            })
            .map_err(queue_error)
    }

    pub(super) fn push_initial(&self, batch: Vec<(Arc<QueuedPayload>, usize)>) -> Result<()> {
        let _order = self.order.lock().unwrap();
        let pending = batch
            .into_iter()
            .map(|(payload, bytes)| {
                let charge = self.budget.reserve(bytes)?;
                Ok(Pending {
                    payload,
                    charge,
                    receipt: None,
                    queued: Instant::now(),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        let permits = self
            .sender
            .try_reserve_many(pending.len())
            .map_err(queue_error)?;
        for (permit, item) in permits.zip(pending) {
            permit.send(item);
        }
        Ok(())
    }
}

fn queue_error<T>(error: mpsc::error::TrySendError<T>) -> GatewayError {
    match error {
        mpsc::error::TrySendError::Full(_) => {
            GatewayError::new(ErrorKind::Overloaded, "WebSocket output queue full")
        }
        mpsc::error::TrySendError::Closed(_) => {
            GatewayError::new(ErrorKind::Unavailable, "WebSocket disconnected")
        }
    }
}
