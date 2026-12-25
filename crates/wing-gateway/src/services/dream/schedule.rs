use std::{
    future::pending,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use chrono::{Local, Utc};
use serde_json::json;
use tokio::{
    sync::Notify,
    time::{Instant, sleep_until},
};

use crate::boundary::{
    CancellationToken, Document, ErrorKind, GatewayError, Result,
    event::{Audience, Event, EventSink},
};

use super::{DreamService, DreamSnapshot, Execution, QueueBlock, generation::Batch};
use crate::services::memory::DreamOrigin;

const MIN_CALLS: u64 = 6;

#[derive(Default)]
struct State {
    calls: u64,
    attempted: u64,
    reviewed: u64,
    eligible_turn: bool,
    idle_since: Option<Instant>,
    transitioning: bool,
    writing: bool,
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
    pub fn main_call_committed(&self, turn_cancel: &CancellationToken) {
        self.inner.with_state(|state| {
            if !turn_cancel.is_cancelled() {
                state.calls = state.calls.saturating_add(1);
            }
        });
    }

    /// A successful turn has completed and the live owner has no pending input.
    pub fn enter_idle(&self) {
        self.inner.with_state(|state| {
            state.idle_since =
                (state.eligible_turn && state.interrupts == 0 && !state.closed).then(Instant::now);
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
        self.inner.with_state(|state| {
            state.compacting = false;
            if state.idle_since.is_some() {
                state.idle_since = Some(Instant::now());
            }
        });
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
        self.inner.with_state(State::reset);
    }

    /// Atomically rejects release of an active generation or fences a pending one.
    pub fn try_release(&self) -> Result<DreamTransition<'_>> {
        self.transition(Transition::Release)
    }

    /// Blocks new Dream writes until the owner's rewind succeeds or rolls back.
    pub fn begin_rewind(&self) -> Result<DreamTransition<'_>> {
        self.transition(Transition::Rewind)
    }

    fn transition(&self, kind: Transition) -> Result<DreamTransition<'_>> {
        self.inner.with_state(|state| {
            if (state.closed && kind == Transition::Rewind)
                || state.transitioning
                || (kind == Transition::Release && state.active.is_some())
            {
                return Err(GatewayError::new(
                    ErrorKind::Conflict,
                    "Dream session cannot begin this transition",
                ));
            }
            state.transitioning = true;
            state.cancel_pending();
            Ok(DreamTransition {
                session: self,
                kind,
                settled: false,
            })
        })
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
        let job = self.inner.with_state(|state| {
            if !state.eligible() || state.pending.is_some() || service.stop.is_cancelled() {
                return None;
            }
            let cancel = service.stop.child_token();
            state.next += 1;
            state.pending = Some(Ticket {
                id: state.next,
                cancel: cancel.clone(),
            });
            Some(Job {
                inner: self.inner.clone(),
                id: state.next,
                deadline: state
                    .idle_since
                    .and_then(|start| start.checked_add(self.idle)),
                cancel,
            })
        });
        if let Some(job) = job
            && service.send.send(job).is_err()
            && !service.stop.is_cancelled()
        {
            tracing::warn!(session = %self.inner.id, "Dream worker is unavailable");
            self.inner
                .background_notice("warning", "记忆整理服务不可用，本次未开始。");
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum Transition {
    Release,
    Rewind,
}

/// Owns the Dream side of a session mutation until its actual outcome is known.
pub struct DreamTransition<'a> {
    session: &'a DreamSession,
    kind: Transition,
    settled: bool,
}

impl DreamTransition<'_> {
    /// Rewind waits here before its first durable history mutation.
    pub async fn drain_writes(&self) {
        let inner = &self.session.inner;
        loop {
            let wake = inner.settled.notified();
            if !inner.with_state(|state| state.writing) {
                return;
            }
            wake.await;
        }
    }

    /// Commits release, or invalidates the previous context and clears all rewind watermarks.
    pub fn commit(mut self) {
        self.session.inner.with_state(|state| match self.kind {
            Transition::Release => {
                state.closed = true;
                state.invalidate();
            }
            Transition::Rewind => state.reset(),
        });
        self.settled = true;
    }

    /// Retires this Dream session if the owner cannot establish the rewind's durable outcome.
    pub fn fence(mut self) {
        self.session.stop();
        self.settled = true;
    }
}

impl Drop for DreamTransition<'_> {
    fn drop(&mut self) {
        self.session
            .inner
            .with_state(|state| state.transitioning = false);
        self.session.inner.settled.notify_waiters();
        if !self.settled {
            self.session.arm();
        }
    }
}

impl State {
    fn eligible(&self) -> bool {
        self.idle_since.is_some()
            && !self.compacting
            && !self.transitioning
            && self.calls - self.attempted >= MIN_CALLS
    }

    fn cancel_pending(&mut self) {
        if let Some(ticket) = self.pending.take() {
            ticket.cancel.cancel();
        }
    }

    fn leave_idle(&mut self) {
        self.idle_since = None;
        self.cancel_pending();
    }

    fn reset(&mut self) {
        self.invalidate();
        self.calls = 0;
        self.attempted = 0;
        self.reviewed = 0;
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

    fn event(&self, request: &str, kind: &str, fields: Document) -> Event {
        Event {
            kind: kind.into(),
            session_id: Some(self.id.clone()),
            request_id: request.into(),
            created_at: Local::now().naive_local(),
            uuid: None,
            fields,
        }
    }

    fn emit(&self, request: &str, kind: &str, fields: Document) {
        if let Err(error) = self
            .events
            .publish(Audience::Session, self.event(request, kind, fields))
        {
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
        let mut blocked = execution.blocked.subscribe();
        let mut paused = None;
        let slot = execution.slot.acquire();
        tokio::pin!(slot);
        let _slot = loop {
            let reason = *blocked.borrow_and_update();
            if reason != paused && !self.cancel.is_cancelled() {
                if let Some(previous) = paused {
                    self.queue_notice(previous, false);
                }
                if let Some(current) = reason {
                    self.queue_notice(current, true);
                }
                paused = reason;
            }
            tokio::select! {
                biased;
                () = self.cancel.cancelled() => return,
                changed = blocked.changed() => { changed.expect("Dream queue signal open"); },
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

    fn queue_notice(&self, reason: QueueBlock, paused: bool) {
        let message = match (reason, paused) {
            (QueueBlock::Provider, true) => "记忆整理队列已暂停，正在等待前一批旁路退出。",
            (QueueBlock::Provider, false) => "前一批旁路已退出，记忆整理队列已恢复。",
            (QueueBlock::Memory, true) => "记忆整理队列已暂停，正在等待前一批保存结果。",
            (QueueBlock::Memory, false) => "前一批保存已结算，记忆整理队列已恢复。",
        };
        self.inner
            .background_notice(if paused { "warning" } else { "info" }, message);
    }

    pub(super) async fn reserve_write(&self) -> Option<WritePermit<'_>> {
        loop {
            let wake = self.inner.settled.notified();
            let reserved = self.inner.with_state(|state| {
                if self.cancel.is_cancelled() {
                    return None;
                }
                if state.transitioning {
                    return Some(false);
                }
                state.writing = true;
                Some(true)
            })?;
            if reserved {
                return Some(WritePermit(&self.inner));
            }
            tokio::select! {
                () = self.cancel.cancelled() => return None,
                () = wake => (),
            }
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

    pub(super) async fn aside_done(&self, request: &str, fields: Document) {
        let event = self.inner.event(request, "aside_done", fields);
        let result = match self.inner.events.prepare_aside_done(event) {
            Ok(Some(admission)) => admission.await,
            Ok(None) => Ok(()),
            Err(error) => Err(error),
        };
        if let Err(error) = result {
            tracing::warn!(session = %self.inner.id, request, %error, "Dream terminal publication failed");
        }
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

pub(super) struct WritePermit<'a>(&'a Session);

impl Drop for WritePermit<'_> {
    fn drop(&mut self) {
        self.0.with_state(|state| state.writing = false);
        self.0.settled.notify_waiters();
    }
}
