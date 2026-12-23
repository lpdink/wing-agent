use std::{
    future::pending,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use chrono::{Local, Utc};
use serde_json::json;
use tokio::{
    sync::{Notify, OwnedSemaphorePermit},
    time::{Instant, sleep_until},
};

use crate::boundary::{
    CancellationToken, Document, ErrorKind, GatewayError, Result,
    event::{Audience, Event, EventSink},
};

use super::{DreamService, DreamSnapshot, Execution, generation::Batch};
use crate::services::memory::DreamOrigin;

const MIN_CALLS: u64 = 6;

#[derive(Default)]
struct State {
    calls: u64,
    attempted: u64,
    reviewed: u64,
    eligible_turn: bool,
    idle: bool,
    compacting: bool,
    interrupts: usize,
    closed: bool,
    next: u64,
    pending: Option<Ticket>,
    active: Option<Ticket>,
}

struct Ticket {
    id: u64,
    cancel: CancellationToken,
}

struct Session {
    id: String,
    events: Arc<dyn EventSink>,
    snapshot: Box<dyn Fn() -> Result<DreamSnapshot> + Send + Sync>,
    state: Mutex<State>,
    settled: Notify,
}

/// The owner calls these methods at the corresponding live agent and inbox boundaries.
pub struct DreamSession {
    service: Weak<DreamService>,
    idle: Duration,
    inner: Arc<Session>,
}

impl DreamSession {
    pub(super) fn new(
        service: &Arc<DreamService>,
        idle: Duration,
        id: String,
        events: Arc<dyn EventSink>,
        snapshot: impl Fn() -> Result<DreamSnapshot> + Send + Sync + 'static,
    ) -> Self {
        Self {
            service: Arc::downgrade(service),
            idle,
            inner: Arc::new(Session {
                id,
                events,
                snapshot: Box::new(snapshot),
                state: Mutex::default(),
                settled: Notify::new(),
            }),
        }
    }

    /// Call when new input prevents the session from remaining idle.
    pub fn leave_idle(&self) {
        self.inner.with_state(State::leave_idle);
    }

    pub fn start_turn(&self) {
        self.inner.with_state(|state| {
            state.leave_idle();
            state.eligible_turn = state.interrupts == 0;
        });
    }

    /// Exactly once after a confirmed complete main call and its tool results are committed.
    pub fn main_call_committed(&self) {
        self.inner.with_state(|state| {
            state.calls = state.calls.saturating_add(1);
        });
    }

    /// A successful turn has completed and the live owner has no pending input.
    pub fn enter_idle(&self) {
        self.inner.with_state(|state| {
            state.idle = state.eligible_turn && state.interrupts == 0 && !state.closed;
        });
        self.arm();
    }

    pub fn pause_idle_for_compaction(&self) {
        self.inner.with_state(|state| {
            state.compacting = true;
            state.cancel_pending();
        });
    }

    pub fn resume_idle_after_compaction(&self) {
        self.inner.with_state(|state| state.compacting = false);
        self.arm();
    }

    pub fn interrupting(&self) -> DreamInterrupt {
        self.inner.with_state(|state| {
            state.interrupts += 1;
            state.invalidate();
        });
        DreamInterrupt(self.inner.clone())
    }

    /// Invalidates the work and clears watermarks after a successful rewind or chain reset.
    pub fn reset(&self) {
        self.inner.with_state(|state| {
            state.invalidate();
            state.calls = 0;
            state.attempted = 0;
            state.reviewed = 0;
        });
    }

    /// Idle timers and queued work never pin the agent.
    pub fn has_active(&self) -> bool {
        self.inner.with_state(|state| state.active.is_some())
    }

    /// Prevents new work and awaits any in-flight generation or accepted storage operation.
    pub async fn close(&self) {
        self.stop();
        loop {
            let settled = self.inner.settled.notified();
            if !self.has_active() {
                return;
            }
            settled.await;
        }
    }

    fn stop(&self) {
        self.inner.with_state(|state| {
            state.closed = true;
            state.invalidate();
        });
    }

    fn arm(&self) {
        let Some(service) = self.service.upgrade() else {
            return;
        };
        let queued = self.inner.with_state(|state| {
            if !state.eligible() || state.pending.is_some() || service.stop.is_cancelled() {
                return Ok(None);
            }
            let slot = service.admit.clone().try_acquire_owned().map_err(|_| ())?;
            let mailbox = service.send.try_reserve().map_err(|_| ())?;
            let cancel = service.stop.child_token();
            state.next += 1;
            state.pending = Some(Ticket {
                id: state.next,
                cancel: cancel.clone(),
            });
            let job = Job {
                inner: self.inner.clone(),
                id: state.next,
                deadline: Instant::now().checked_add(self.idle),
                cancel,
                _admission: slot,
            };
            Ok(Some((mailbox, job)))
        });
        match queued {
            Ok(Some((mailbox, job))) => mailbox.send(job),
            Err(()) if !service.stop.is_cancelled() => {
                tracing::warn!(session = %self.inner.id, "Dream capacity reached");
                self.inner
                    .background_notice("warning", "记忆整理队列已满，本次未开始。");
            }
            _ => (),
        }
    }
}

impl Drop for DreamSession {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Keeps an overlapping main turn from arming Dream during the interrupt operation.
pub struct DreamInterrupt(Arc<Session>);

impl Drop for DreamInterrupt {
    fn drop(&mut self) {
        self.0.with_state(|state| state.interrupts -= 1);
    }
}

impl State {
    fn eligible(&self) -> bool {
        self.idle && !self.compacting && self.calls - self.attempted >= MIN_CALLS
    }

    fn cancel_pending(&mut self) {
        if let Some(ticket) = self.pending.take() {
            ticket.cancel.cancel();
        }
    }

    fn leave_idle(&mut self) {
        self.idle = false;
        self.cancel_pending();
    }

    fn invalidate(&mut self) {
        self.eligible_turn = false;
        self.leave_idle();
        if let Some(ticket) = &self.active {
            ticket.cancel.cancel();
        }
    }
}

impl Session {
    fn with_state<T>(&self, action: impl FnOnce(&mut State) -> T) -> T {
        action(&mut self.state.lock().unwrap_or_else(|error| error.into_inner()))
    }

    fn emit(&self, request: &str, kind: &str, fields: Document) {
        let event = Event {
            kind: kind.into(),
            session_id: Some(self.id.clone()),
            request_id: request.into(),
            created_at: Local::now().naive_local(),
            uuid: None,
            fields,
        };
        if let Err(error) = self.events.publish(Audience::Session, event) {
            tracing::warn!(session = %self.id, request, kind, error = ?error.kind, "Dream event publication failed");
        }
    }

    fn background_notice(&self, level: &str, message: &str) {
        self.notice(&uuid::Uuid::new_v4().simple().to_string(), level, message);
    }

    fn notice(&self, request: &str, level: &str, message: &str) {
        self.emit(
            request,
            "notice",
            Document::from_iter([
                ("level".into(), json!(level)),
                ("message".into(), json!(message)),
            ]),
        );
    }
}

pub(super) struct Job {
    inner: Arc<Session>,
    id: u64,
    deadline: Option<Instant>,
    cancel: CancellationToken,
    _admission: OwnedSemaphorePermit,
}

impl Job {
    pub(super) async fn run(self, execution: Arc<Execution>) {
        tokio::select! {
            biased;
            () = self.cancel.cancelled() => return,
            () = async {
                match self.deadline {
                    Some(deadline) => sleep_until(deadline).await,
                    None => pending().await,
                }
            } => (),
        }
        let mut draining = execution.draining.subscribe();
        let mut paused = false;
        let slot = execution.slot.acquire();
        tokio::pin!(slot);
        let _slot = loop {
            let now_paused = *draining.borrow_and_update();
            if now_paused != paused && !self.cancel.is_cancelled() {
                self.queue_notice(now_paused);
                paused = now_paused;
            }
            tokio::select! {
                biased;
                () = self.cancel.cancelled() => return,
                changed = draining.changed() => { changed.expect("Dream drain signal open"); },
                slot = &mut slot => break slot.expect("Dream slot open"),
            }
        };
        if self.cancel.is_cancelled() {
            return;
        }
        let started = Utc::now();
        let deadline = Instant::now() + execution.generation_timeout;
        let result = (self.inner.snapshot)();
        let Some((count, through)) = self.inner.with_state(|state| {
            if self.cancel.is_cancelled() || !state.eligible() {
                return None;
            }
            let ticket = state
                .pending
                .take()
                .expect("Dream job owns its pending ticket");
            state.active = Some(ticket);
            let through = state.calls;
            state.attempted = through;
            Some((through - state.reviewed, through))
        }) else {
            return;
        };
        let batch = Batch {
            execution: &execution,
            job: &self,
            request: uuid::Uuid::new_v4().simple().to_string(),
            started,
            deadline,
        };
        batch.run(count, through, result).await;
        self.clear_active();
    }

    fn queue_notice(&self, paused: bool) {
        if paused {
            self.inner
                .background_notice("warning", "记忆整理队列已暂停，正在等待前一批旁路退出。");
        } else {
            self.inner
                .background_notice("info", "前一批旁路已退出，记忆整理队列已恢复。");
        }
    }

    pub(super) fn reviewed(&self, through: u64) -> bool {
        self.inner.with_state(|state| {
            if self.cancel.is_cancelled() {
                return false;
            }
            state.reviewed = through;
            true
        })
    }

    pub(super) fn origin(
        &self,
        snapshot: &DreamSnapshot,
        time: chrono::DateTime<Utc>,
    ) -> Result<DreamOrigin> {
        let Some(message_uuid) = snapshot.message_uuid.clone() else {
            return Err(GatewayError::new(
                ErrorKind::InvalidInput,
                "Dream requires a source message UUID.",
            ));
        };
        Ok(DreamOrigin {
            time,
            session_id: self.inner.id.clone(),
            model_name: snapshot.request.model.model_name.clone(),
            workspace: snapshot.workspace.clone(),
            message_uuid,
        })
    }

    pub(super) fn session_id(&self) -> &str {
        &self.inner.id
    }

    pub(super) fn cancel(&self) -> &CancellationToken {
        &self.cancel
    }

    pub(super) fn emit(&self, request: &str, kind: &str, fields: Document) {
        self.inner.emit(request, kind, fields);
    }

    pub(super) fn notice(&self, request: &str, level: &str, message: &str) {
        self.inner.notice(request, level, message);
    }

    fn clear_active(&self) {
        let cleared = self.inner.with_state(|state| {
            if state
                .active
                .as_ref()
                .is_some_and(|ticket| ticket.id == self.id)
            {
                state.active = None;
                true
            } else {
                false
            }
        });
        if cleared {
            self.inner.settled.notify_waiters();
        }
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.inner.with_state(|state| {
            if state
                .pending
                .as_ref()
                .is_some_and(|ticket| ticket.id == self.id)
            {
                state.pending = None;
            }
        });
        self.clear_active();
    }
}
