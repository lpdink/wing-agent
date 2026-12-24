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

#[derive(Clone, Copy, Debug, thiserror::Error)]
pub(super) enum Pressure {
    #[error("WebSocket connection queue limit exceeded")]
    Connection,
    #[error("WebSocket process queue limit exceeded")]
    Process,
    #[error("WebSocket disconnected")]
    Closed,
}

impl Pressure {
    pub(super) fn gateway(self) -> GatewayError {
        let mut error = GatewayError::new(
            match self {
                Self::Closed => ErrorKind::Unavailable,
                _ => ErrorKind::Overloaded,
            },
            self.to_string(),
        );
        error.source = Some(self.into());
        error
    }

    pub(super) fn process(error: &GatewayError) -> bool {
        error
            .source
            .as_ref()
            .and_then(|source| source.downcast_ref::<Self>())
            .is_some_and(|cause| matches!(cause, Self::Process))
    }
}

type Admission<T> = std::result::Result<T, Pressure>;

#[derive(Default)]
struct Usage {
    slots: usize,
    bytes: usize,
    live: usize,
    control: usize,
    tools: usize,
}

pub(super) struct Budget {
    used: Mutex<Usage>,
    max_slots: usize,
    max_bytes: usize,
    shared: Option<Arc<Budget>>,
}

#[derive(Clone, Copy)]
pub(super) enum Lane {
    Bulk,
    Live,
    Control,
    Tool,
}

impl Lane {
    fn used(self, usage: &mut Usage) -> &mut usize {
        match self {
            Self::Live => &mut usage.live,
            Self::Control => &mut usage.control,
            Self::Tool => &mut usage.tools,
            Self::Bulk => unreachable!("bulk has no reservation"),
        }
    }
}

pub(super) struct ProcessOutput {
    bulk: Arc<Budget>,
    live: Arc<Budget>,
    tools: Arc<Budget>,
    expansion: Arc<Budget>,
    pub(super) expand: tokio::sync::Semaphore,
    per_lane: usize,
}

impl ProcessOutput {
    pub(super) fn new(capacity: usize, connections: usize) -> Arc<Self> {
        let reserved = capacity / 16;
        let expansion = capacity / 4;
        Arc::new(Self {
            bulk: Budget::new(0, capacity - reserved * 2 - expansion),
            live: Budget::new(0, reserved),
            tools: Budget::new(0, reserved),
            expansion: Budget::new(0, expansion),
            expand: tokio::sync::Semaphore::new(1),
            per_lane: reserved / connections,
        })
    }

    pub(super) fn bytes(&self) -> usize {
        self.bulk.bytes() + self.live.bytes() + self.tools.bytes() + self.expansion.bytes()
    }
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

    fn change(&self, old: usize, new: usize) -> Admission<()> {
        let mut used = self.used.lock().unwrap();
        let next = (used.bytes - old).saturating_add(new);
        if next > self.max_bytes {
            return Err(Pressure::Process);
        }
        used.bytes = next;
        Ok(())
    }

    pub(super) fn reserve(self: &Arc<Self>, bytes: usize) -> Admission<Charge> {
        self.charge(self.shared.clone(), Lane::Bulk, bytes, usize::MAX)
    }

    fn charge(
        self: &Arc<Self>,
        shared: Option<Arc<Budget>>,
        lane: Lane,
        bytes: usize,
        lane_limit: usize,
    ) -> Admission<Charge> {
        let mut charge = Charge {
            budget: self.clone(),
            shared,
            lane,
            lane_limit,
            slots: 0,
            bytes: 0,
            extra: None,
        };
        charge.resize(1, bytes)?;
        Ok(charge)
    }
}

pub(super) struct Charge {
    budget: Arc<Budget>,
    shared: Option<Arc<Budget>>,
    lane: Lane,
    lane_limit: usize,
    slots: usize,
    bytes: usize,
    extra: Option<(Arc<Budget>, usize)>,
}

impl Charge {
    pub(super) fn priority(&self) -> bool {
        !matches!(self.lane, Lane::Bulk)
    }

    pub(super) fn resize(&mut self, slots: usize, bytes: usize) -> Admission<()> {
        self.resize_inner(slots, bytes, None)
    }

    pub(super) fn resize_with_expansion(
        &mut self,
        slots: usize,
        bytes: usize,
        process: &ProcessOutput,
    ) -> Admission<()> {
        self.resize_inner(slots, bytes, Some(&process.expansion))
    }

    fn resize_inner(
        &mut self,
        slots: usize,
        bytes: usize,
        expansion: Option<&Arc<Budget>>,
    ) -> Admission<()> {
        let mut used = self.budget.used.lock().unwrap();
        let next_slots = (used.slots - self.slots).saturating_add(slots);
        let next_bytes = (used.bytes - self.bytes).saturating_add(bytes);
        if next_slots > self.budget.max_slots || next_bytes > self.budget.max_bytes {
            return Err(Pressure::Connection);
        }
        if !matches!(self.lane, Lane::Bulk) {
            let local = self.lane.used(&mut used);
            if (*local - self.bytes).saturating_add(bytes) > self.lane_limit {
                return Err(Pressure::Process);
            }
        }
        debug_assert!(self.extra.is_none());
        if let Some(shared) = &self.shared {
            if let Some(expansion) = expansion {
                let extra = bytes.checked_sub(self.bytes).ok_or(Pressure::Process)?;
                expansion.change(0, extra)?;
                self.extra = Some((expansion.clone(), extra));
            } else {
                shared.change(self.bytes, bytes)?;
            }
        }
        if !matches!(self.lane, Lane::Bulk) {
            let local = self.lane.used(&mut used);
            *local = *local - self.bytes + bytes;
        }
        used.slots = next_slots;
        used.bytes = next_bytes;
        (self.slots, self.bytes) = (slots, bytes);
        Ok(())
    }
}

impl Drop for Charge {
    fn drop(&mut self) {
        let mut used = self.budget.used.lock().unwrap();
        used.slots -= self.slots;
        used.bytes -= self.bytes;
        if !matches!(self.lane, Lane::Bulk) {
            *self.lane.used(&mut used) -= self.bytes;
        }
        let extra = self.extra.take().map_or(0, |(budget, extra)| {
            budget
                .change(extra, 0)
                .expect("releasing expansion cannot grow usage");
            extra
        });
        if let Some(shared) = &self.shared {
            shared
                .change(self.bytes - extra, 0)
                .expect("releasing output cannot grow usage");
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
    pub(super) delivery: Option<oneshot::Sender<Result<()>>>,
    pub(super) queued: Instant,
}

pub(super) struct Outbox {
    budget: Arc<Budget>,
    sender: mpsc::Sender<Pending>,
    process: Arc<ProcessOutput>,
    order: Mutex<()>,
}

impl Outbox {
    pub(super) fn new(
        slots: usize,
        bytes: usize,
        process: Arc<ProcessOutput>,
    ) -> (Self, mpsc::Receiver<Pending>) {
        let (sender, receiver) = mpsc::channel(slots);
        (
            Self {
                budget: Budget::new(slots, bytes),
                process,
                sender,
                order: Mutex::default(),
            },
            receiver,
        )
    }

    pub(super) fn pending_bytes(&self) -> usize {
        self.budget.bytes()
    }

    fn reserve(&self, bytes: usize, lane: Lane) -> Admission<Charge> {
        // The reserved lanes cover ordinary live/control and tool traffic even with every bulk byte held.
        // A sixfold charge covers JSON string escaping for these small, single-frame payloads.
        if !matches!(lane, Lane::Bulk) {
            let control = (self.process.per_lane / 8).min(4096);
            let (budget, cap) = match lane {
                Lane::Live => (&self.process.live, self.process.per_lane - control),
                Lane::Control => (&self.process.live, control),
                Lane::Tool => (&self.process.tools, self.process.per_lane),
                Lane::Bulk => unreachable!(),
            };
            let worst = bytes.saturating_mul(6);
            if worst <= cap && worst <= self.budget.max_bytes {
                match self.budget.charge(Some(budget.clone()), lane, worst, cap) {
                    Ok(charge) => return Ok(charge),
                    Err(Pressure::Connection | Pressure::Process) => {}
                    Err(Pressure::Closed) => return Err(Pressure::Closed),
                }
            }
        }
        self.budget.charge(
            Some(self.process.bulk.clone()),
            Lane::Bulk,
            bytes,
            usize::MAX,
        )
    }

    pub(super) fn push(
        &self,
        payload: Arc<QueuedPayload>,
        bytes: usize,
        receipt: Option<Receipt>,
        delivery: Option<oneshot::Sender<Result<()>>>,
    ) -> Admission<()> {
        let _order = self.order.lock().unwrap();
        let lane = if receipt.is_some() {
            Lane::Tool
        } else if matches!(
            payload.payload.kind(),
            "connected" | "error" | "session_list_reset"
        ) {
            Lane::Control
        } else {
            Lane::Live
        };
        let charge = self.reserve(bytes, lane)?;
        self.sender
            .try_send(Pending {
                payload,
                charge,
                receipt,
                delivery,
                queued: Instant::now(),
            })
            .map_err(queue_error)
    }

    pub(super) fn push_initial(&self, batch: Vec<(Arc<QueuedPayload>, usize)>) -> Admission<()> {
        let _order = self.order.lock().unwrap();
        let pending = batch
            .into_iter()
            .map(|(payload, bytes)| {
                let charge = self.reserve(bytes, Lane::Live)?;
                Ok(Pending {
                    payload,
                    charge,
                    receipt: None,
                    delivery: None,
                    queued: Instant::now(),
                })
            })
            .collect::<Admission<Vec<_>>>()?;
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

fn queue_error<T>(error: mpsc::error::TrySendError<T>) -> Pressure {
    match error {
        mpsc::error::TrySendError::Full(_) => Pressure::Connection,
        mpsc::error::TrySendError::Closed(_) => Pressure::Closed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::boundary::Document;

    #[tokio::test]
    async fn escaped_wire_growth_has_an_independent_bounded_charge() {
        let process = ProcessOutput::new(4096, 256);
        let (writer, mut pending) = Outbox::new(8, 4096, process.clone());
        let payload = QueuedPayload::new(Payload::Document(Document::new()));
        writer.push(payload.clone(), 2000, None, None).unwrap();
        writer.push(payload, 500, None, None).unwrap();
        let mut first = pending.recv().await.unwrap().charge;
        assert!(matches!(first.resize(3, 2800), Err(Pressure::Process)));
        assert_eq!(process.bytes(), 2500);
        let expansion = process.expand.acquire().await.unwrap();
        first.resize_with_expansion(3, 2800, &process).unwrap();
        assert_eq!(process.bytes(), 3300);
        assert_eq!(writer.pending_bytes(), 3300);
        assert!(process.expand.try_acquire().is_err());
        drop(first);
        drop(expansion);
        assert_eq!(process.bytes(), 500);
        drop(pending);
        assert_eq!(process.bytes(), 0);
    }
}
