mod archive;
mod dispatch;
mod envelope;
mod operations;
mod receipt;
mod routes;
mod spec;
mod store;

#[cfg(test)]
pub(super) mod tests;

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fmt::Write,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, Weak,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use futures_util::{StreamExt, future::BoxFuture, stream::FuturesUnordered};
use serde_json::Value;
use tokio::sync::{Notify, OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use uuid::Uuid;

use crate::boundary::{
    BackgroundService, CancellationToken, ErrorKind, GatewayError, Result,
    config::ConfigSource,
    event::Event,
    services::{WakeEvents, WakeSessionState, WakeSessions, WakeSignal},
    storage::Database,
};

use self::operations::{Operations, Resource};
use self::store::{ArchiveCancellation, Created, Kind, Registration, Store, Trigger};

const EVENT_LIMIT: usize = 256;
const EVENT_BYTES: usize = 512 * 1024;
const QUEUE_BYTES: usize = 16 * 1024 * 1024;
const CONTROL_LIMIT: usize = 64;
const CONTROL_WORKERS: usize = 8;
const SETTLEMENT_WORKERS: usize = 16;
const LOSS_LIMIT: usize = 256;
const STALL_LIMIT: usize = 4096;
const MAX_SESSION_ID_BYTES: usize = 128;
const PORT_DEADLINE: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum SignalKind {
    Ask,
    Done,
}

impl SignalKind {
    fn text(self) -> &'static str {
        match self {
            Self::Ask => "ask",
            Self::Done => "done",
        }
    }

    fn split(signal: &WakeSignal) -> (Self, &Event) {
        match signal {
            WakeSignal::Ask(event) => (Self::Ask, event),
            WakeSignal::TurnResult(event) => (Self::Done, event),
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Scope {
    source: String,
    kind: SignalKind,
}

struct Signal {
    scope: Scope,
    event: Option<WakeSignal>,
    delivery: Option<dispatch::SignalDelivery>,
    revoked: Arc<AtomicBool>,
    sequence: SignalSequence,
    held: bool,
    _count: OwnedSemaphorePermit,
    _bytes: OwnedSemaphorePermit,
}

#[derive(Default)]
struct Activity {
    revision: AtomicU64,
    changed: Notify,
}

impl Activity {
    fn advance(&self) {
        self.revision.fetch_add(1, Ordering::AcqRel);
        self.changed.notify_one();
    }
}

struct SignalSequence {
    number: u64,
    local: Arc<Mutex<Local>>,
    activity: Arc<Activity>,
}

impl Drop for SignalSequence {
    fn drop(&mut self) {
        let mut local = self.local.lock().unwrap();
        if let Some(scope) = local.pending_sequences.remove(&self.number)
            && scope.kind == SignalKind::Done
        {
            if !local
                .pending_sequences
                .values()
                .any(|pending| *pending == scope)
            {
                local.latest_done.remove(&scope.source);
            }
            drop(local);
            self.activity.advance();
        }
    }
}

struct CreateCheck {
    id: Uuid,
    local: Arc<Mutex<Local>>,
}

impl Drop for CreateCheck {
    fn drop(&mut self) {
        self.local.lock().unwrap().checking.remove(&self.id);
    }
}

struct PendingCreate {
    target: String,
    source: Option<String>,
    revoked: bool,
}

struct InFlight {
    write: Option<Arc<crate::session::wake_write::WakeWrite>>,
    source: Option<String>,
    target: String,
    events: String,
    cancel: CancellationToken,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Loss {
    id: Uuid,
    reason: &'static str,
    through: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ArchiveFence {
    Confirmed(Uuid),
    Verified { operation: Uuid, through: i64 },
    Unverified,
}

#[derive(Default)]
struct Local {
    disabled: bool,
    startup_disabled: bool,
    losses_closed: bool,
    dispatch_quiescing: bool,
    checking: HashMap<Uuid, PendingCreate>,
    archives: HashMap<String, ArchiveFence>,
    archive_registrations: HashMap<String, (Uuid, i64)>,
    archive_freezing: HashMap<String, archive::FreezeAttempt>,
    archive_quarantine: HashSet<String>,
    in_flight: HashMap<i64, InFlight>,
    stalled: HashSet<i64>,
    activated_after: HashMap<i64, u64>,
    last_sequence: u64,
    pending_sequences: BTreeMap<u64, Scope>,
    latest_done: HashMap<String, u64>,
    queued: HashMap<Scope, Weak<AtomicBool>>,
    losses: HashMap<Scope, Loss>,
}

impl Local {
    fn superseded_done(&self, scope: &Scope, sequence: u64) -> bool {
        scope.kind == SignalKind::Done
            && self
                .latest_done
                .get(&scope.source)
                .is_some_and(|latest| *latest > sequence)
    }

    fn blocks(&self, trigger: &Trigger, signal: Option<(&Scope, u64, bool)>) -> bool {
        let activated = self.activated_after.get(&trigger.id).copied();
        self.disabled
            || self.stalled.contains(&trigger.id)
            || self.in_flight.contains_key(&trigger.id)
            || self.archives.contains_key(&trigger.target)
            || trigger
                .source
                .as_ref()
                .is_some_and(|source| self.archives.contains_key(source))
            || signal.is_some_and(|(scope, sequence, held)| {
                // The final quota unit must see the latest acknowledgement.
                ((held || trigger.remaining_done == Some(1))
                    && self.superseded_done(scope, sequence))
                    || activated.is_some_and(|fence| sequence <= fence)
                    || self.losses.iter().any(|(lost, loss)| {
                        lost.source == scope.source
                            && includes_event(&trigger.events, lost.kind)
                            && activated.is_none_or(|fence| fence < loss.through)
                    })
            })
    }

    fn prune_activation_fences(&mut self) {
        let pending = self
            .pending_sequences
            .first_key_value()
            .map_or(u64::MAX, |(seq, _)| *seq);
        let lost = self
            .losses
            .values()
            .map(|loss| loss.through)
            .min()
            .unwrap_or(u64::MAX);
        self.activated_after
            .retain(|_, seq| *seq >= pending.min(lost));
    }

    fn disable(&mut self) {
        self.disabled = true;
        for attempt in self.in_flight.values() {
            attempt.cancel.cancel();
        }
    }
}

#[derive(Default)]
struct Metrics {
    held: AtomicU64,
    cycles: AtomicU64,
    session_delivered: AtomicU64,
    session_failed: AtomicU64,
    timer_delivered: AtomicU64,
    timer_failed: AtomicU64,
    write_lost: AtomicU64,
    dispatch_failed: AtomicU64,
}

impl Metrics {
    fn dispatch_failed(&self) {
        self.dispatch_failed.fetch_add(1, Ordering::Relaxed);
    }

    fn write_lost(&self) {
        self.write_lost.fetch_add(1, Ordering::Relaxed);
    }

    fn count(&self, kind: Kind, delivered: bool) {
        let counter = match (kind, delivered) {
            (Kind::Session, true) => &self.session_delivered,
            (Kind::Session, false) => &self.session_failed,
            (Kind::Timer, true) => &self.timer_delivered,
            (Kind::Timer, false) => &self.timer_failed,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

enum Control {
    Create {
        check: CreateCheck,
        registration: Registration,
        cancel: CancellationToken,
        reply: oneshot::Sender<Result<(Trigger, bool)>>,
    },
    Cancel {
        id: i64,
        reply: oneshot::Sender<Result<bool>>,
    },
    Archive {
        sid: String,
        generation: Uuid,
        reply: oneshot::Sender<Result<usize>>,
    },
}

struct Receivers {
    signals: mpsc::Receiver<Signal>,
    controls: mpsc::Receiver<Control>,
    archives: mpsc::Receiver<Control>,
}

/// Durable wake registrations and the explicitly supervised dispatcher.
pub struct WakeService {
    sessions: OnceLock<Weak<dyn WakeSessions>>,
    store: Store,
    local: Arc<Mutex<Local>>,
    signals: mpsc::Sender<Signal>,
    controls: mpsc::Sender<Control>,
    archives: mpsc::Sender<Control>,
    receivers: Mutex<Option<Receivers>>,
    running: AtomicBool,
    delivery_stop: CancellationToken,
    started: Notify,
    event_slots: Arc<Semaphore>,
    event_bytes: Arc<Semaphore>,
    requests: Arc<Semaphore>,
    operations: Operations,
    settlements: Semaphore,
    timers_changed: Notify,
    losses_changed: Notify,
    activity: Arc<Activity>,
    listing: Arc<Semaphore>,
    list_waiters: Semaphore,
    metrics: Metrics,
}

/// Constructs Wake without I/O or task creation. BASE has no Wake config toggle.
pub fn new_wake(_config: Arc<dyn ConfigSource>, db: Arc<dyn Database>) -> Result<Arc<WakeService>> {
    let (signals, incoming) = mpsc::channel(EVENT_LIMIT);
    let (controls, requests) = mpsc::channel(CONTROL_LIMIT);
    let (archives, archived) = mpsc::channel(CONTROL_LIMIT);
    Ok(Arc::new(WakeService {
        sessions: OnceLock::new(),
        store: Store::new(db),
        local: Arc::default(),
        signals,
        controls,
        archives,
        receivers: Mutex::new(Some(Receivers {
            signals: incoming,
            controls: requests,
            archives: archived,
        })),
        running: AtomicBool::new(false),
        delivery_stop: CancellationToken::new(),
        started: Notify::new(),
        event_slots: Arc::new(Semaphore::new(EVENT_LIMIT)),
        event_bytes: Arc::new(Semaphore::new(QUEUE_BYTES)),
        requests: Arc::new(Semaphore::new(CONTROL_LIMIT)),
        operations: Operations::default(),
        settlements: Semaphore::new(SETTLEMENT_WORKERS),
        timers_changed: Notify::new(),
        losses_changed: Notify::new(),
        activity: Arc::default(),
        listing: Arc::new(Semaphore::new(4)),
        list_waiters: Semaphore::new(32),
        metrics: Metrics::default(),
    }))
}

impl WakeService {
    pub(super) fn uses_database(&self, database: &Arc<dyn Database>) -> bool {
        Arc::ptr_eq(&self.store.writer, database)
    }

    /// The assembly root retains Sessions. Wake holds a weak reference to break the ownership cycle.
    pub fn attach_sessions(&self, sessions: Arc<dyn WakeSessions>) -> Result<()> {
        self.sessions
            .set(Arc::downgrade(&sessions))
            .map_err(|_| GatewayError::new(ErrorKind::Conflict, "wake sessions already attached"))
    }

    /// Waits for startup settlement, including explicitly disarmed startup when wing.db is unavailable.
    pub async fn wait_started(&self, stop: &CancellationToken) -> Result<()> {
        loop {
            let started = self.started.notified();
            if stop.is_cancelled()
                || self.signals.is_closed() && !self.running.load(Ordering::Acquire)
            {
                return Err(unavailable("dispatcher is stopped"));
            }
            if self.running.load(Ordering::Acquire) {
                return Ok(());
            }
            tokio::select! {
                () = stop.cancelled() => return Err(unavailable("dispatcher is stopped")),
                () = started => {},
            }
        }
    }

    pub(super) fn check_running(&self) -> Result<()> {
        if self.running.load(Ordering::Acquire) && !self.archives.is_closed() {
            return Ok(());
        }
        Err(unavailable("dispatcher is stopped"))
    }

    pub fn routes(self: &Arc<Self>) -> axum::Router<()> {
        routes::router(self.clone())
    }

    /// Appends Wake metric families to the gateway's Prometheus exposition.
    pub fn write_metrics(&self, output: &mut String) {
        let metrics = &self.metrics;
        let held = metrics.held.load(Ordering::Relaxed);
        let cycles = metrics.cycles.load(Ordering::Relaxed);
        let _ = writeln!(
            output,
            "# HELP wing_wake_held_total Done events held by the quiescence check\n\
             # TYPE wing_wake_held_total counter\nwing_wake_held_total {held}\n\
             # HELP wing_wake_cycles_rejected_total Self-directed wake registrations rejected by the cycle guard\n\
             # TYPE wing_wake_cycles_rejected_total counter\nwing_wake_cycles_rejected_total {cycles}\n\
             # HELP wing_wake_deliveries_total Wake message delivery attempts\n\
             # TYPE wing_wake_deliveries_total counter"
        );
        for (kind, delivered, failed) in [
            (
                "session",
                &metrics.session_delivered,
                &metrics.session_failed,
            ),
            ("timer", &metrics.timer_delivered, &metrics.timer_failed),
        ] {
            for (outcome, count) in [("delivered", delivered), ("failed", failed)] {
                let _ = writeln!(
                    output,
                    "wing_wake_deliveries_total{{kind=\"{kind}\",outcome=\"{outcome}\"}} {}",
                    count.load(Ordering::Relaxed)
                );
            }
        }
    }

    pub(super) fn error_counts(&self) -> [(&'static str, u64); 2] {
        [
            (
                "write_lost",
                self.metrics.write_lost.load(Ordering::Relaxed),
            ),
            (
                "dispatch_failed",
                self.metrics.dispatch_failed.load(Ordering::Relaxed),
            ),
        ]
    }

    /// Records an Ask publication rejected in S3 before the normal Wake handoff.
    /// `Ok` confirms that the loss owner took responsibility for settlement, including revocation.
    /// The caller still returns the original publication failure to the Ask owner.
    pub fn report_rejected_ask(&self, session_id: &str) -> Result<()> {
        self.report_rejected_signal(
            session_id,
            SignalKind::Ask,
            "Ask rejected before Wake handoff",
        )
    }

    /// Records a committed terminal that the session owner could not enqueue to Wake.
    /// Call when a committed event cannot be handed off, before attempting `accept_done`.
    pub fn report_rejected_done(&self, event: &Event) -> Result<()> {
        require_done_identity(event)?;
        let sid = event
            .session_id
            .as_deref()
            .ok_or_else(|| invalid("wake signal requires a valid source session ID"))?;
        self.report_rejected_signal(
            sid,
            SignalKind::Done,
            "committed Done rejected before Wake handoff",
        )
    }

    fn report_rejected_signal(
        &self,
        session_id: &str,
        kind: SignalKind,
        reason: &'static str,
    ) -> Result<()> {
        if session_id.is_empty() || session_id.len() > MAX_SESSION_ID_BYTES {
            return Err(invalid("wake signal requires a valid source session ID"));
        }
        let mut local = self.local();
        if local.startup_disabled && kind == SignalKind::Ask {
            return Ok(());
        }
        if !self.running.load(Ordering::Acquire) || local.losses_closed || local.disabled {
            return Err(unavailable("dispatcher cannot settle a rejected signal"));
        }
        local.last_sequence += 1;
        let through = local.last_sequence;
        let scope = Scope {
            source: session_id.to_owned(),
            kind,
        };
        self.record_loss(&mut local, scope, reason, through)
    }

    fn local(&self) -> MutexGuard<'_, Local> {
        self.local.lock().unwrap()
    }

    fn sessions(&self) -> Result<Arc<dyn WakeSessions>> {
        self.sessions
            .get()
            .and_then(Weak::upgrade)
            .ok_or_else(|| unavailable("sessions are not attached"))
    }

    pub(super) fn bind_reads(&self, reads: Arc<dyn Database>) -> Result<()> {
        self.store.bind_reads(reads)
    }

    fn check_create(&self, target: &str, source: Option<&str>) -> Result<CreateCheck> {
        let mut local = self.local();
        if !self.running.load(Ordering::Acquire) || local.disabled || local.dispatch_quiescing {
            return Err(unavailable("dispatcher is stopped"));
        }
        if local.archive_blocks_registration(target)
            || source.is_some_and(|sid| local.archive_blocks_registration(sid))
        {
            return Err(unavailable("archive wake cancellations are pending"));
        }
        let id = Uuid::new_v4();
        local.checking.insert(
            id,
            PendingCreate {
                target: target.to_owned(),
                source: source.map(str::to_owned),
                revoked: false,
            },
        );
        Ok(CreateCheck {
            id,
            local: self.local.clone(),
        })
    }

    async fn require_session(
        &self,
        sid: &str,
        field: &str,
        cancel: &CancellationToken,
    ) -> Result<()> {
        if sid.is_empty() {
            return Err(invalid(format!("{field} is required")));
        }
        match self.session_state(sid, cancel).await? {
            WakeSessionState::Live { .. } => Ok(()),
            WakeSessionState::Missing => Err(not_found(format!(
                "{field} '{}' not found",
                sid.escape_debug()
            ))),
            WakeSessionState::Archived => Err(not_found(format!(
                "{field} '{}' is archived",
                sid.escape_debug()
            ))),
        }
    }

    async fn session_state(
        &self,
        sid: &str,
        cancel: &CancellationToken,
    ) -> Result<WakeSessionState> {
        let token = cancel.child_token();
        let _cancel = token.clone().drop_guard();
        let sessions = self.sessions()?;
        tokio::time::timeout(PORT_DEADLINE, sessions.state(sid, &token))
            .await
            .map_err(|_| {
                GatewayError::new(
                    ErrorKind::TimedOut,
                    "wake session state inspection timed out",
                )
            })?
    }

    async fn commit_registration(
        &self,
        check: CreateCheck,
        wake: Registration,
        cancel: &CancellationToken,
    ) -> Result<(Trigger, bool)> {
        let source = wake.source.clone();
        let target = wake.target.clone();
        let mut endpoints = vec![Resource::Session(&target)];
        endpoints.extend(source.as_deref().map(Resource::Session));
        let _operation = self.operation(&endpoints, cancel).await?;
        if let Some(source) = &wake.source {
            let losses = self.local().losses.clone();
            for (scope, loss) in losses {
                if scope.source == *source && includes_event(wake.events, scope.kind) {
                    self.settle_loss(&scope, loss).await?;
                }
            }
        }
        let fence = {
            let mut local = self.local();
            if local.disabled || local.dispatch_quiescing {
                return Err(unavailable("dispatcher is stopped"));
            }
            if local
                .checking
                .get(&check.id)
                .is_none_or(|pending| pending.revoked)
            {
                return Err(not_found(
                    "source or target session was archived during registration",
                ));
            }
            if local.losses.keys().any(|scope| {
                wake.source.as_deref() == Some(&scope.source)
                    && includes_event(wake.events, scope.kind)
            }) {
                return Err(unavailable("a lost signal is still settling"));
            }
            local.prune_activation_fences();
            if wake.source.is_some()
                && local.stalled.len() + local.activated_after.len() >= STALL_LIMIT
            {
                return Err(GatewayError::new(
                    ErrorKind::Overloaded,
                    "wake subscription capacity exceeded",
                ));
            }
            local.last_sequence
        };
        match self.store.create(wake, cancel).await? {
            Created::Saved(trigger, created) => {
                {
                    let mut local = self.local();
                    if trigger.kind == Kind::Session
                        && (created || local.stalled.remove(&trigger.id))
                    {
                        local.activated_after.insert(trigger.id, fence);
                        local.prune_activation_fences();
                    }
                }
                self.timers_changed.notify_one();
                Ok((*trigger, created))
            }
            Created::Cycle { already_armed } => {
                self.metrics.cycles.fetch_add(1, Ordering::Relaxed);
                let suffix = if already_armed {
                    "; the existing subscription stays armed"
                } else {
                    ""
                };
                Err(GatewayError::new(
                    ErrorKind::Conflict,
                    format!(
                        "active wakes already lead {target} back to {source}; arming {source} → {target} would loop them{suffix}",
                        source = source.as_deref().unwrap_or_default()
                    ),
                ))
            }
        }
    }

    async fn commit_cancel(&self, id: i64) -> Result<bool> {
        let cancel = CancellationToken::new();
        let endpoints = self.store.endpoints(id, &cancel).await?;
        let mut resources = vec![Resource::Trigger(id)];
        if let Some((target, source)) = &endpoints {
            resources.push(Resource::Session(target));
            resources.extend(source.as_deref().map(Resource::Session));
        }
        let _operation = self.operation(&resources, &cancel).await?;
        let attempted = Arc::new(AtomicBool::new(false));
        let result = self.store.cancel(id, attempted.clone()).await;
        if result.is_err() && attempted.load(Ordering::Acquire) {
            self.metrics.write_lost();
        }
        if matches!(result, Ok(Some(_)))
            || matches!(&result, Err(error) if error.kind == ErrorKind::WriteUncertain)
        {
            let mut local = self.local();
            if let Some(attempt) = local.in_flight.get(&id) {
                attempt.cancel.cancel();
            }
            if result.is_ok() {
                local.stalled.remove(&id);
                local.activated_after.remove(&id);
            }
            self.timers_changed.notify_one();
            self.activity.advance();
        }
        if matches!(&result, Err(error) if error.kind == ErrorKind::WriteUncertain) {
            let state = self.store.state(id, &CancellationToken::new()).await;
            if state.is_err() {
                self.stall(id, "verify cancellation", result.as_ref().unwrap_err());
            }
            tracing::warn!(
                trigger_id = id,
                ?state,
                "wake: cancellation receipt uncertain, admission revoked"
            );
        }
        result?.ok_or_else(|| not_found(format!("wake trigger not found: {id}")))
    }

    async fn commit_archive(&self, sid: String, generation: Uuid) -> Result<usize> {
        let _operation = self
            .operation(&[Resource::Session(&sid)], &CancellationToken::new())
            .await?;
        if self.local().archives.get(&sid) != Some(&ArchiveFence::Confirmed(generation)) {
            return Ok(0);
        }
        let archive = ArchiveCancellation::new(&sid, generation);
        let result = async {
            let through = match self.store.remember_archive(&archive).await {
                Err(error) if error.kind == ErrorKind::WriteUncertain => {
                    self.metrics.write_lost();
                    self.store.confirm_archive(&archive).await?.ok_or(error)?
                }
                result => result.inspect_err(|_| self.metrics.write_lost())?,
            };
            self.settle_archive(&archive, through).await
        }
        .await;
        match result {
            Ok(count) => {
                self.finish_archive(&sid, ArchiveFence::Confirmed(generation));
                Ok(count)
            }
            Err(error) => {
                tracing::warn!(session_id = sid, error = ?error, "wake: archive cancellation could not be confirmed");
                Err(error)
            }
        }
    }

    async fn settle_archive(&self, archive: &ArchiveCancellation, through: i64) -> Result<usize> {
        let (result, witnessed) = self.store.settle_archive(archive, through, false).await;
        let Err(error) = result else { return result };
        self.metrics.write_lost();
        if error.kind == ErrorKind::WriteUncertain
            && let Some(count) = witnessed
            && self.store.archive_settled(archive, through).await?
        {
            return Ok(count);
        }
        Err(error)
    }

    fn finish_archive(&self, sid: &str, fence: ArchiveFence) {
        let mut local = self.local();
        if local.archives.get(sid) == Some(&fence) {
            local.archives.remove(sid);
        }
        if let ArchiveFence::Verified { operation, through } = fence {
            if local.archive_registrations.get(sid) == Some(&(operation, through)) {
                local.archive_registrations.remove(sid);
            }
            if local
                .archive_freezing
                .get(sid)
                .is_some_and(|attempt| attempt.operation == operation)
            {
                local.archive_freezing.remove(sid);
            }
        }
        self.timers_changed.notify_one();
        self.activity.advance();
    }

    async fn run_control(&self, command: Control) {
        match command {
            Control::Create {
                check,
                registration,
                cancel,
                reply,
            } => {
                let _ = reply.send(self.commit_registration(check, registration, &cancel).await);
            }
            Control::Cancel { id, reply } => {
                let _ = reply.send(self.commit_cancel(id).await);
            }
            Control::Archive {
                sid,
                generation,
                reply,
            } => {
                let _ = reply.send(self.commit_archive(sid, generation).await);
            }
        }
    }

    async fn run_controls(&self, mut controls: mpsc::Receiver<Control>, stop: &CancellationToken) {
        let mut work = FuturesUnordered::<BoxFuture<'_, ()>>::new();
        let mut closing = false;
        let mut drained = false;
        while !drained || !work.is_empty() {
            tokio::select! {
                biased;
                () = stop.cancelled(), if !closing => {
                    controls.close();
                    closing = true;
                }
                Some(()) = work.next() => {},
                command = controls.recv(), if !drained && work.len() < CONTROL_WORKERS => match command {
                    Some(command) => work.push(Box::pin(self.run_control(command))),
                    None => drained = true,
                },
            }
        }
    }

    fn mark_loss_through(&self, scope: Scope, reason: &'static str, through: u64) {
        let _ = self.record_loss(&mut self.local(), scope, reason, through);
    }

    fn record_loss(
        &self,
        local: &mut Local,
        scope: Scope,
        reason: &'static str,
        through: u64,
    ) -> Result<()> {
        if local.losses_closed {
            return Err(unavailable("dispatcher cannot settle a lost signal"));
        }
        let previous = local.losses.get(&scope);
        if previous.is_some_and(|previous| previous.through >= through) {
            return Ok(());
        }
        self.metrics.dispatch_failed();
        if through == u64::MAX
            && let Some(revoked) = local.queued.remove(&scope).and_then(|flag| flag.upgrade())
        {
            revoked.store(true, Ordering::Release);
        }
        for (&id, attempt) in &local.in_flight {
            if attempt.source.as_deref() == Some(&scope.source)
                && includes_event(&attempt.events, scope.kind)
                && local
                    .activated_after
                    .get(&id)
                    .is_none_or(|fence| *fence < through)
            {
                attempt.cancel.cancel();
            }
        }
        tracing::error!(
            session_id = scope.source,
            event = scope.kind.text(),
            reason,
            "wake signal lost"
        );
        let result = if !local.losses.contains_key(&scope) && local.losses.len() == LOSS_LIMIT {
            tracing::error!("wake disabled: signal failure ledger exceeds capacity");
            local.disable();
            Err(GatewayError::new(
                ErrorKind::Overloaded,
                "wake failure ledger exceeds capacity",
            ))
        } else {
            local.losses.insert(
                scope,
                Loss {
                    id: Uuid::new_v4(),
                    reason,
                    through,
                },
            );
            Ok(())
        };
        self.losses_changed.notify_one();
        self.timers_changed.notify_one();
        self.activity.advance();
        result
    }

    fn note_stall(&self, id: i64, operation: &str, error: &GatewayError) {
        self.metrics.write_lost();
        self.stall(id, operation, error);
    }

    fn stall(&self, id: i64, operation: &str, error: &GatewayError) {
        tracing::error!(trigger_id = id, operation, error = ?error, "wake: trigger stalled after wing.db failure");
        let mut local = self.local();
        local.prune_activation_fences();
        local.activated_after.remove(&id);
        if !local.stalled.contains(&id)
            && local.stalled.len() + local.activated_after.len() == STALL_LIMIT
        {
            tracing::error!("wake disabled: stalled trigger ledger exceeds capacity");
            local.disable();
        } else {
            local.stalled.insert(id);
        }
        self.timers_changed.notify_one();
        self.activity.advance();
    }

    async fn settle_loss(&self, scope: &Scope, loss: Loss) -> Result<()> {
        let exclude = {
            let local = self.local();
            if local.losses.get(scope) != Some(&loss) {
                return Ok(());
            }
            local
                .activated_after
                .iter()
                .filter_map(|(&id, &fence)| (fence >= loss.through).then_some(id))
                .collect::<HashSet<_>>()
        };
        let count = self
            .store
            .lost(scope.source.clone(), scope.kind, loss.reason, exclude)
            .await
            .inspect_err(|_| self.metrics.write_lost())?;
        {
            let mut local = self.local();
            if local.losses.get(scope) == Some(&loss) {
                local.losses.remove(scope);
            }
        }
        self.activity.advance();
        tracing::warn!(
            session_id = scope.source,
            event = scope.kind.text(),
            count,
            "wake: settled lost signal"
        );
        Ok(())
    }
}

impl WakeService {
    /// Stops delivery while keeping the internal failure-receipt lane available. The runtime
    /// drains session owners after this call and only then stops this service and its database.
    pub fn stop_dispatch(&self) {
        self.local().dispatch_quiescing = true;
        self.delivery_stop.cancel();
    }

    fn enqueue_signal(
        &self,
        signal: WakeSignal,
        cancel: &CancellationToken,
        transferred: impl FnOnce(),
        current: impl Fn() -> bool,
    ) -> Result<()> {
        let (kind, event) = SignalKind::split(&signal);
        if kind == SignalKind::Done {
            require_done_identity(event)?;
        }
        let source = event
            .session_id
            .as_deref()
            .filter(|id| !id.is_empty() && id.len() <= MAX_SESSION_ID_BYTES)
            .ok_or_else(|| invalid("wake signal requires a valid source session ID"))?;
        let scope = Scope {
            source: source.to_owned(),
            kind,
        };
        let permits = signal_cost(event).and_then(|bytes| {
            let count = self.event_slots.clone().try_acquire_owned().ok()?;
            let bytes = self
                .event_bytes
                .clone()
                .try_acquire_many_owned(bytes)
                .ok()?;
            Some((count, bytes))
        });
        let mut local = self.local();
        if !current() {
            return Err(GatewayError::new(
                ErrorKind::Cancelled,
                "Ask wake handoff was revoked",
            ));
        }
        if local.startup_disabled && kind == SignalKind::Ask {
            return Ok(());
        }
        if local.losses_closed {
            return Err(unavailable("dispatcher is stopped"));
        }
        if local.dispatch_quiescing {
            local.last_sequence += 1;
            let through = local.last_sequence;
            self.record_loss(
                &mut local,
                scope,
                "wake stopped before signal delivery completed",
                through,
            )?;
            transferred();
            return Ok(());
        }
        if local.disabled
            || local.losses.contains_key(&scope)
            || local.archives.contains_key(source)
        {
            return Err(unavailable(
                "wake signal is suppressed after a failed handoff or archive",
            ));
        }
        if cancel.is_cancelled() {
            let _ = self.record_loss(&mut local, scope, "wake signal handoff canceled", u64::MAX);
            return Err(GatewayError::new(
                ErrorKind::Cancelled,
                "wake signal handoff canceled",
            ));
        }
        if let Some((_count, _bytes)) = permits {
            match self.signals.try_reserve() {
                Ok(permit) => {
                    local.queued.retain(|_, flag| flag.strong_count() != 0);
                    let revoked = local
                        .queued
                        .get(&scope)
                        .and_then(Weak::upgrade)
                        .unwrap_or_else(|| {
                            let flag = Arc::new(AtomicBool::new(false));
                            local.queued.insert(scope.clone(), Arc::downgrade(&flag));
                            flag
                        });
                    local.last_sequence += 1;
                    let number = local.last_sequence;
                    local.pending_sequences.insert(number, scope.clone());
                    if kind == SignalKind::Done {
                        local.latest_done.insert(scope.source.clone(), number);
                    }
                    transferred();
                    let sequence = SignalSequence {
                        number,
                        local: self.local.clone(),
                        activity: self.activity.clone(),
                    };
                    drop(local);
                    permit.send(Signal {
                        scope,
                        event: Some(signal),
                        delivery: None,
                        revoked,
                        sequence,
                        held: false,
                        _count,
                        _bytes,
                    });
                    if kind == SignalKind::Done {
                        self.activity.advance();
                    }
                    return Ok(());
                }
                Err(mpsc::error::TrySendError::Closed(())) => {
                    return Err(unavailable("dispatcher is stopped"));
                }
                Err(mpsc::error::TrySendError::Full(())) => {}
            }
        } else if self.signals.is_closed() {
            return Err(unavailable("dispatcher is stopped"));
        }
        let _ = self.record_loss(
            &mut local,
            scope,
            "wake signal exceeds handoff capacity",
            u64::MAX,
        );
        Err(GatewayError::new(
            ErrorKind::Overloaded,
            "wake signal exceeds handoff capacity",
        ))
    }

    async fn cancel_session_wakes(&self, sid: &str) -> Result<usize> {
        let generation = {
            let mut local = self.local();
            if local.archive_preparing(sid) {
                return Err(unavailable(
                    "archive cleanup requires the operation's verified move receipt",
                ));
            }
            if local.archives.len() == LOSS_LIMIT && !local.archives.contains_key(sid) {
                tracing::error!(
                    session_id = sid,
                    "wake disabled: archive cancellation ledger exceeds capacity"
                );
                local.disable();
                return Err(GatewayError::new(
                    ErrorKind::Overloaded,
                    "archive cancellation ledger exceeds capacity",
                ));
            }
            let fence = local
                .archives
                .entry(sid.to_owned())
                .or_insert_with(|| ArchiveFence::Confirmed(Uuid::new_v4()));
            let ArchiveFence::Confirmed(generation) = *fence else {
                return Err(unavailable(
                    "archive cleanup requires a verified move receipt",
                ));
            };
            local.revoke_archive_work(sid, i64::MAX);
            generation
        };
        self.activity.advance();
        if !self.running.load(Ordering::Acquire) {
            tracing::error!(
                session_id = sid,
                "wake: dispatcher stopped before archive cancellation"
            );
            return Err(unavailable("dispatcher is stopped"));
        }
        let (reply, confirmed) = oneshot::channel();
        if let Err(error) = self.archives.try_send(Control::Archive {
            sid: sid.to_owned(),
            generation,
            reply,
        }) {
            tracing::error!(
                session_id = sid,
                "wake: archive cancellation handoff failed"
            );
            return Err(control_error(error));
        }
        confirmed
            .await
            .map_err(|_| unavailable("dispatcher did not confirm archive cancellation"))?
    }
}

#[async_trait]
impl WakeEvents for WakeService {
    async fn accept(&self, signal: WakeSignal, cancel: &CancellationToken) -> Result<()> {
        self.enqueue_signal(signal, cancel, || {}, || true)
    }

    async fn accept_done(
        &self,
        signal: crate::boundary::event::Event,
        cancel: &CancellationToken,
        transferred: &mut (dyn FnMut() + Send),
    ) -> Result<()> {
        self.enqueue_signal(WakeSignal::TurnResult(signal), cancel, transferred, || true)
    }

    async fn accept_ask(
        &self,
        signal: crate::boundary::event::Event,
        cancel: &CancellationToken,
        current: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<()> {
        self.enqueue_signal(WakeSignal::Ask(signal), cancel, || {}, current)
    }

    fn report_rejected_ask(&self, session_id: &str) -> Result<()> {
        WakeService::report_rejected_ask(self, session_id)
    }

    async fn cancel_for_session(&self, sid: &str, _cancel: &CancellationToken) -> Result<usize> {
        self.cancel_session_wakes(sid).await
    }
}

pub(crate) struct WakeStartup {
    disabled: bool,
}

impl WakeService {
    pub(crate) async fn prepare_start(&self, stop: &CancellationToken) -> Result<WakeStartup> {
        self.sessions()?;
        let pending_archives = self.store.startup_archives(stop).await;
        if stop.is_cancelled() {
            return Err(GatewayError::new(
                ErrorKind::Cancelled,
                "wake startup cancelled",
            ));
        }
        match pending_archives {
            Ok(receipts) => {
                let mut local = self.local();
                for (sid, (operation, through)) in receipts.frozen {
                    tracing::warn!(session_id = sid, %operation, through, "Wake restored a pending archive freeze");
                    local
                        .archive_registrations
                        .insert(sid, (operation, through));
                }
                for sid in receipts.pending {
                    if let std::collections::hash_map::Entry::Vacant(entry) =
                        local.archives.entry(sid)
                    {
                        self.metrics.dispatch_failed();
                        tracing::error!(
                            session_id = entry.key(),
                            "wake blocked for session: archive cleanup requires a verified move receipt"
                        );
                        entry.insert(ArchiveFence::Unverified);
                    }
                }
                Ok(WakeStartup { disabled: false })
            }
            Err(error) => {
                tracing::error!(?error, "wake disabled: wing.db startup inspection failed");
                self.local().startup_disabled = true;
                Ok(WakeStartup { disabled: true })
            }
        }
    }

    pub(crate) async fn run_prepared(
        &self,
        stop: CancellationToken,
        startup: WakeStartup,
    ) -> Result<()> {
        let Receivers {
            signals,
            controls,
            archives,
        } = self.receivers.lock().unwrap().take().ok_or_else(|| {
            GatewayError::new(ErrorKind::Conflict, "wake dispatcher can only run once")
        })?;
        if startup.disabled {
            {
                let mut local = self.local();
                local.disable();
                local.startup_disabled = true;
                local.losses_closed = true;
            }
            self.running.store(true, Ordering::Release);
            drop(signals);
            self.started.notify_waiters();
            tokio::join!(
                self.run_controls(controls, &stop),
                self.run_controls(archives, &stop)
            );
            self.running.store(false, Ordering::Release);
            return Ok(());
        }
        self.running.store(true, Ordering::Release);
        self.started.notify_waiters();
        let losses_stop = CancellationToken::new();
        let dispatch = async {
            let (_, timers) = tokio::join!(
                self.run_signals(signals, &self.delivery_stop),
                self.run_timers(&self.delivery_stop),
            );
            stop.cancelled().await;
            self.local().losses_closed = true;
            tracing::info!("Wake internal signal admission closed");
            losses_stop.cancel();
            timers
        };
        let stop_delivery = async {
            stop.cancelled().await;
            self.stop_dispatch();
        };
        let (timers, _, _, losses, ()) = tokio::join!(
            dispatch,
            self.run_controls(controls, &stop),
            self.run_controls(archives, &stop),
            self.run_losses(&losses_stop),
            stop_delivery,
        );
        self.running.store(false, Ordering::Release);
        self.started.notify_waiters();
        timers.and(losses)
    }
}

#[async_trait]
impl BackgroundService for WakeService {
    async fn run(&self, stop: CancellationToken) -> Result<()> {
        let startup = self.prepare_start(&stop).await;
        if stop.is_cancelled() {
            return Ok(());
        }
        self.run_prepared(stop, startup?).await
    }
}

fn require_done_identity(event: &Event) -> Result<()> {
    if event.kind != "turn_result" || event.uuid.as_deref().is_none_or(str::is_empty) {
        return Err(GatewayError::new(
            ErrorKind::WriteUncertain,
            "Wake Done has no confirmed terminal identity",
        ));
    }
    Ok(())
}

fn includes_event(events: &str, kind: SignalKind) -> bool {
    events == "done,ask" || events == kind.text()
}

fn signal_cost(event: &Event) -> Option<u32> {
    fn measure(value: &Value, left: &mut usize, depth: usize) -> Option<()> {
        if depth > 32 {
            return None;
        }
        *left = left.checked_sub(96)?;
        match value {
            Value::String(text) => *left = left.checked_sub(text.capacity())?,
            Value::Array(items) => {
                *left = left.checked_sub(
                    (items.capacity() - items.len()).saturating_mul(size_of::<Value>()),
                )?;
                for item in items {
                    measure(item, left, depth + 1)?;
                }
            }
            Value::Object(map) => {
                for (key, value) in map {
                    *left = left.checked_sub(key.capacity())?;
                    measure(value, left, depth + 1)?;
                }
            }
            _ => {}
        }
        Some(())
    }
    let mut left =
        EVENT_BYTES.checked_sub(256 + event.kind.capacity() + event.request_id.capacity())?;
    left = left.checked_sub(event.session_id.as_ref().map_or(0, String::capacity))?;
    left = left.checked_sub(event.uuid.as_ref().map_or(0, String::capacity))?;
    for (key, value) in &event.fields {
        left = left.checked_sub(key.capacity())?;
        measure(value, &mut left, 0)?;
    }
    Some((EVENT_BYTES - left) as u32)
}

fn control_error(error: mpsc::error::TrySendError<Control>) -> GatewayError {
    match error {
        mpsc::error::TrySendError::Closed(_) => unavailable("dispatcher is stopped"),
        mpsc::error::TrySendError::Full(_) => {
            GatewayError::new(ErrorKind::Overloaded, "wake control queue is full")
        }
    }
}

fn invalid(detail: impl Into<String>) -> GatewayError {
    GatewayError::new(ErrorKind::InvalidInput, detail)
}

fn not_found(detail: impl Into<String>) -> GatewayError {
    GatewayError::new(ErrorKind::NotFound, detail)
}

fn unavailable(detail: &str) -> GatewayError {
    GatewayError::new(
        ErrorKind::Unavailable,
        format!("wake unavailable: {detail}"),
    )
}
