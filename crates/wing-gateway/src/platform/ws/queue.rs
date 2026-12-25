use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use tokio::{
    sync::{mpsc, oneshot},
    time::Instant,
};

use crate::boundary::{CancellationToken, ErrorKind, GatewayError, Result, tools::RemoteCall};

use super::{delivery, wire::Frames};

pub(super) const MAX_PENDING_EVENT_BYTES: usize = 128 * 1024 * 1024;

pub(super) enum AdmissionError {
    Backlog,
    Closed,
}

impl AdmissionError {
    pub(super) fn gateway(self) -> GatewayError {
        match self {
            Self::Backlog => GatewayError::new(
                ErrorKind::Overloaded,
                "WebSocket event backlog exceeds byte limit",
            ),
            Self::Closed => disconnected(),
        }
    }
}

pub(super) fn disconnected() -> GatewayError {
    GatewayError::new(ErrorKind::Unavailable, "WebSocket disconnected")
}

pub(super) struct PendingCount {
    total: Arc<AtomicUsize>,
    amount: usize,
}

impl PendingCount {
    pub(super) fn add(total: &Arc<AtomicUsize>, amount: usize) -> Self {
        total.fetch_add(amount, Ordering::Relaxed);
        Self {
            total: total.clone(),
            amount,
        }
    }
}

impl Drop for PendingCount {
    fn drop(&mut self) {
        self.total.fetch_sub(self.amount, Ordering::Relaxed);
    }
}

pub(super) struct Receipt {
    pub(super) deadline: Instant,
    pub(super) cancel: CancellationToken,
    complete: Option<oneshot::Sender<Result<()>>>,
}

impl Receipt {
    pub(super) fn new(
        deadline: Instant,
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

pub(super) struct EventWrite {
    pub(super) frames: Arc<Frames>,
    pub(super) delivery: Option<(delivery::Sender, PendingCount)>,
    pub(super) reply: Option<oneshot::Sender<()>>,
    pub(super) queued: Instant,
    pub(super) charge: PendingCount,
}

pub(super) enum Write {
    Event(EventWrite),
    Initial(Vec<EventWrite>),
    Hello(Arc<Frames>),
}

pub(super) struct ToolWrite(pub(super) RemoteCall, pub(super) Receipt);

// The connection state lock serializes admissions with binding and close.
pub(super) struct Outbox {
    pending: Arc<AtomicUsize>,
    deliveries: Arc<AtomicUsize>,
    sender: mpsc::UnboundedSender<Write>,
    tools: mpsc::UnboundedSender<ToolWrite>,
    max_bytes: usize,
}

type Admission<T> = std::result::Result<T, AdmissionError>;

impl Outbox {
    pub(super) fn new(
        max_bytes: usize,
    ) -> (
        Self,
        mpsc::UnboundedReceiver<Write>,
        mpsc::UnboundedReceiver<ToolWrite>,
    ) {
        let (sender, receiver) = mpsc::unbounded_channel();
        let (tools, tool_writes) = mpsc::unbounded_channel();
        (
            Self {
                pending: Arc::default(),
                deliveries: Arc::default(),
                sender,
                tools,
                max_bytes,
            },
            receiver,
            tool_writes,
        )
    }

    pub(super) fn pending_bytes(&self) -> usize {
        self.pending.load(Ordering::Relaxed)
    }

    pub(super) fn has_deliveries(&self) -> bool {
        self.deliveries.load(Ordering::Relaxed) != 0
    }

    fn check_admission(&self, bytes: usize) -> Admission<()> {
        if self.sender.is_closed() {
            return Err(AdmissionError::Closed);
        }
        if bytes > self.max_bytes - self.pending_bytes() {
            return Err(AdmissionError::Backlog);
        }
        Ok(())
    }

    fn event(
        &self,
        frames: Arc<Frames>,
        delivery: Option<delivery::Sender>,
        reply: Option<oneshot::Sender<()>>,
    ) -> EventWrite {
        EventWrite {
            charge: PendingCount::add(&self.pending, frames.bytes),
            frames,
            delivery: delivery.map(|send| (send, PendingCount::add(&self.deliveries, 1))),
            reply,
            queued: Instant::now(),
        }
    }

    pub(super) fn push_event(
        &self,
        frames: Arc<Frames>,
        delivery: Option<delivery::Sender>,
        reply: Option<oneshot::Sender<()>>,
    ) -> Admission<()> {
        let event = self.prepare_event(frames, delivery, reply)?;
        self.push_prepared(event)
    }

    pub(super) fn prepare_event(
        &self,
        frames: Arc<Frames>,
        delivery: Option<delivery::Sender>,
        reply: Option<oneshot::Sender<()>>,
    ) -> Admission<Write> {
        self.check_admission(frames.bytes)?;
        Ok(Write::Event(self.event(frames, delivery, reply)))
    }

    pub(super) fn prepare_initial(&self, frames: Vec<Arc<Frames>>) -> Admission<Option<Write>> {
        if frames.is_empty() {
            return Ok(None);
        }
        self.check_admission(frames.iter().map(|frames| frames.bytes).sum())?;
        Ok(Some(Write::Initial(
            frames
                .into_iter()
                .map(|frames| self.event(frames, None, None))
                .collect(),
        )))
    }

    pub(super) fn push_prepared(&self, batch: Write) -> Admission<()> {
        self.sender.send(batch).map_err(|_| AdmissionError::Closed)
    }

    pub(super) fn push_hello(&self, frames: Arc<Frames>) -> Admission<()> {
        self.push_prepared(Write::Hello(frames))
    }

    pub(super) fn push_tool(&self, call: RemoteCall, receipt: Receipt) -> Admission<()> {
        self.tools
            .send(ToolWrite(call, receipt))
            .map_err(|_| AdmissionError::Closed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::ws::wire::SOFT_FRAME_BYTES;

    #[test]
    fn prepared_frames_are_charged_before_their_ordered_write() {
        let (outbox, mut receiver, _) = Outbox::new(5);
        let frames = |text: &'static str| Frames::new(vec![text.into()]);
        let earlier = outbox
            .prepare_initial(vec![frames("ab")])
            .ok()
            .flatten()
            .unwrap();
        let later = outbox
            .prepare_event(frames("cde"), None, None)
            .ok()
            .unwrap();
        assert_eq!(outbox.pending_bytes(), 5);
        assert!(matches!(
            outbox.prepare_event(frames("f"), None, None),
            Err(AdmissionError::Backlog)
        ));
        assert!(matches!(
            receiver.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        assert!(outbox.push_prepared(earlier).is_ok());
        let inflight = receiver.try_recv().unwrap();
        assert_eq!(outbox.pending_bytes(), 5);
        drop(later);
        assert_eq!(outbox.pending_bytes(), 2);
        drop(inflight);
        assert_eq!(outbox.pending_bytes(), 0);
    }

    #[tokio::test]
    async fn pending_event_boundary_includes_inflight_frames_excludes_direct_writes() {
        let (outbox, mut receiver, tools) = Outbox::new(MAX_PENDING_EVENT_BYTES);
        let frame = "x".repeat(SOFT_FRAME_BYTES).into();
        let event = Frames::new(vec![frame; 16]);
        assert_eq!(event.bytes, MAX_PENDING_EVENT_BYTES);
        assert!(outbox.push_event(event.clone(), None, None).is_ok());
        let inflight = receiver.recv().await.unwrap();
        assert_eq!(outbox.pending_bytes(), MAX_PENDING_EVENT_BYTES);
        let hello = Frames::new(vec!["hello".into()]);
        assert!(outbox.push_hello(hello).is_ok());
        let (receipt, settled) = Receipt::new(Instant::now(), CancellationToken::new());
        assert!(
            outbox
                .push_tool(
                    RemoteCall {
                        call_id: "test".into(),
                        name: "Echo".into(),
                        arguments: Default::default()
                    },
                    receipt
                )
                .is_ok()
        );
        assert_eq!(outbox.pending_bytes(), MAX_PENDING_EVENT_BYTES);
        let additional = Frames::new(vec!["x".into()]);
        assert!(matches!(
            outbox.push_event(additional.clone(), None, None),
            Err(AdmissionError::Backlog)
        ));
        drop(inflight);
        assert_eq!(outbox.pending_bytes(), 0);
        drop((receiver, tools));
        assert_eq!(
            settled.await.unwrap().unwrap_err().kind,
            ErrorKind::Unavailable
        );
    }
}
