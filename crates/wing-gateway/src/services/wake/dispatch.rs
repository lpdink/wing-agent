use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
    sync::atomic::Ordering,
    time::Duration,
};

use futures_util::{
    StreamExt,
    future::BoxFuture,
    stream::{self, FuturesUnordered},
};
use tokio::sync::{Semaphore, SemaphorePermit, mpsc};
use uuid::Uuid;

use crate::boundary::{
    CancellationToken, ErrorKind, GatewayError, Result,
    services::{WakeDelivery, WakeSessionState},
};

use crate::session::wake_write::WakeWrite;

use super::{
    InFlight, PORT_DEADLINE, Resource, Scope, Signal, SignalKind, WakeService, envelope,
    receipt::{self, DoneReceipt},
    spec::{Spec, now_ms},
    store::Trigger,
};

const EVENT_WORKERS: usize = 16;
const FANOUT_WORKERS: usize = 4;
const TIMER_WORKERS: usize = 8;
const DB_BACKOFF: Duration = Duration::from_secs(1);
const CLOCK_RECHECK_MS: i64 = 30_000;
const STOPPED_SIGNAL: &str = "wake stopped before signal delivery completed";

enum Quiescence {
    Quiet,
    Running,
    WaitingForWake,
}

pub(super) struct SignalDelivery {
    through: i64,
    after: Option<i64>,
    parked: Vec<(i64, String)>,
    content: Arc<str>,
}

enum ClaimUnavailable {
    Frozen,
    Skipped,
}

struct Claim<'a> {
    service: &'a WakeService,
    trigger: Trigger,
    cancel: CancellationToken,
    write: Option<Arc<WakeWrite>>,
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        if let Some(write) = &self.write {
            write.close();
        }
        self.service.local().in_flight.remove(&self.trigger.id);
    }
}

impl WakeService {
    pub(super) async fn run_signals(
        &self,
        mut recv: mpsc::Receiver<Signal>,
        stop: &CancellationToken,
    ) {
        let mut pending = VecDeque::<(Signal, Option<u64>)>::new();
        let mut active = HashSet::new();
        // Each signal retains its existing slot and byte reservation while awaiting a receipt.
        let workers = Semaphore::new(EVENT_WORKERS * FANOUT_WORKERS);
        let mut processing =
            FuturesUnordered::<BoxFuture<'_, (String, u64, Option<Signal>)>>::new();
        let mut closing = false;
        let mut received_all = false;
        loop {
            if stop.is_cancelled() && !closing {
                recv.close();
                closing = true;
                for (signal, _) in pending.drain(..) {
                    self.mark_loss_through(
                        signal.scope.clone(),
                        STOPPED_SIGNAL,
                        signal.sequence.number,
                    );
                }
            }
            let revision = self.activity.revision.load(Ordering::Acquire);
            if !closing {
                while let Some(position) = pending.iter().position(|(signal, deferred)| {
                    !active.contains(&signal.scope.source)
                        && *deferred != Some(revision)
                        && self.can_resume_signal(signal)
                        && !pending.iter().any(|(older, _)| {
                            older.scope.source == signal.scope.source
                                && older.sequence.number < signal.sequence.number
                                && older
                                    .delivery
                                    .as_ref()
                                    .is_some_and(|page| !page.parked.is_empty())
                        })
                }) {
                    let (signal, _) = pending.remove(position).unwrap();
                    let source = signal.scope.source.clone();
                    active.insert(source.clone());
                    let workers = &workers;
                    processing.push(Box::pin(async move {
                        let deferred = self.dispatch_signal(signal, stop, workers).await;
                        (source, revision, deferred)
                    }));
                }
            }
            if processing.is_empty() && received_all {
                return;
            }
            tokio::select! {
                biased;
                () = stop.cancelled(), if !closing => {},
                Some((source, revision, deferred)) = processing.next() => {
                    active.remove(&source);
                    if let Some(signal) = deferred {
                        if closing {
                            self.mark_loss_through(signal.scope.clone(), STOPPED_SIGNAL, signal.sequence.number);
                        } else {
                            pending.push_back((signal, Some(revision)));
                        }
                    }
                }
                signal = recv.recv(), if !received_all => match signal {
                    Some(signal) if closing => self.mark_loss_through(signal.scope.clone(), STOPPED_SIGNAL, signal.sequence.number),
                    Some(signal) => pending.push_back((signal, None)),
                    None => received_all = true,
                },
                () = self.activity.changed.notified(), if !closing => {},
            }
        }
    }

    fn can_resume_signal(&self, signal: &Signal) -> bool {
        let local = self.local();
        if signal.revoked.load(Ordering::Acquire) || local.disabled {
            return true;
        }
        !local.archive_preparing(&signal.scope.source)
            && signal.delivery.as_ref().is_none_or(|page| {
                page.parked.is_empty()
                    || page
                        .parked
                        .iter()
                        .any(|(_, target)| !local.archive_preparing(target))
            })
    }

    async fn dispatch_signal(
        &self,
        mut signal: Signal,
        stop: &CancellationToken,
        workers: &Semaphore,
    ) -> Option<Signal> {
        let scope = &signal.scope;
        let number = signal.sequence.number;
        if signal.revoked.load(Ordering::Acquire) || self.scope_blocked(scope, number, signal.held)
        {
            return None;
        }
        if stop.is_cancelled() {
            self.mark_loss_through(scope.clone(), STOPPED_SIGNAL, number);
            return None;
        }
        if !self.can_resume_signal(&signal) {
            return Some(signal);
        }
        if signal.delivery.is_none() {
            let Some(_worker) = dispatch_worker(workers, stop).await else {
                self.mark_loss_through(scope.clone(), STOPPED_SIGNAL, number);
                return None;
            };
            let Some(read_scope) = self.try_operation(&[Resource::ReadSession(&scope.source)])
            else {
                return Some(signal);
            };
            let superseded = self.local().superseded_done(scope, number);
            let through = match self
                .store
                .fence(scope.source.clone(), scope.kind, superseded, stop)
                .await
            {
                Ok(Some(through)) => through,
                Ok(None) => return None,
                Err(error) => {
                    tracing::error!(session_id = scope.source, error = ?error, "wake: failed to load trigger IDs");
                    self.mark_loss_through(
                        scope.clone(),
                        if stop.is_cancelled() {
                            STOPPED_SIGNAL
                        } else {
                            "wake could not load subscribers from wing.db"
                        },
                        number,
                    );
                    return None;
                }
            };
            drop(read_scope);
            if scope.kind == SignalKind::Done {
                match self.quiescence(scope, signal.sequence.number, stop).await {
                    Ok(quiescence @ (Quiescence::Running | Quiescence::WaitingForWake)) => {
                        let pending = matches!(quiescence, Quiescence::WaitingForWake);
                        if !signal.held {
                            self.metrics.held.fetch_add(1, Ordering::Relaxed);
                            signal.held = true;
                        }
                        tracing::info!(
                            session_id = scope.source,
                            pending,
                            "wake: held done while its wake graph can still run"
                        );
                        return pending.then_some(signal);
                    }
                    Ok(Quiescence::Quiet) => {}
                    Err(error) if stop.is_cancelled() => {
                        self.mark_loss_through(scope.clone(), STOPPED_SIGNAL, number);
                        tracing::debug!(?error, "wake: quiescence canceled");
                        return None;
                    }
                    Err(error)
                        if matches!(error.kind, ErrorKind::Overloaded | ErrorKind::TimedOut) =>
                    {
                        tracing::warn!(session_id = scope.source, error = ?error, "wake: quiescence capacity exceeded");
                        self.mark_loss_through(
                            scope.clone(),
                            "wake quiescence could not finish within capacity",
                            number,
                        );
                        return None;
                    }
                    Err(error) => tracing::warn!(session_id = scope.source, error = ?error,
                        "wake: failed to judge quiescence; delivering anyway"),
                }
            }
            let event = signal
                .event
                .take()
                .expect("new Wake signal contains its event");
            let content = match tokio::task::spawn_blocking(move || envelope::session(event)).await
            {
                Ok(Ok(rendered)) => Arc::<str>::from(rendered),
                Ok(Err(error)) => {
                    tracing::error!(session_id = scope.source, ?error, "wake: incomplete event");
                    self.mark_loss_through(
                        scope.clone(),
                        "wake signal has incomplete envelope fields",
                        number,
                    );
                    return None;
                }
                Err(error) => {
                    tracing::error!(
                        session_id = scope.source,
                        ?error,
                        "wake: envelope renderer failed"
                    );
                    self.mark_loss_through(scope.clone(), "wake envelope renderer failed", number);
                    return None;
                }
            };
            signal.delivery = Some(SignalDelivery {
                through,
                after: None,
                parked: Vec::new(),
                content,
            });
        }
        loop {
            if signal.revoked.load(Ordering::Acquire)
                || self.scope_blocked(scope, number, signal.held)
            {
                return None;
            }
            if stop.is_cancelled() {
                self.mark_loss_through(scope.clone(), STOPPED_SIGNAL, number);
                return None;
            }
            if !self.can_resume_signal(&signal) {
                return Some(signal);
            }
            let progress = signal
                .delivery
                .as_mut()
                .expect("delivery progress is initialized");
            let subscribers = if progress.parked.is_empty() {
                let Some(_worker) = dispatch_worker(workers, stop).await else {
                    self.mark_loss_through(scope.clone(), STOPPED_SIGNAL, number);
                    return None;
                };
                let subscribers = match self
                    .store
                    .subscribers(
                        scope.source.clone(),
                        scope.kind,
                        progress.after,
                        progress.through,
                        stop,
                    )
                    .await
                {
                    Ok(subscribers) => subscribers,
                    Err(error) => {
                        tracing::error!(
                            session_id = scope.source,
                            ?error,
                            "wake: failed to read subscribers"
                        );
                        let reason = if stop.is_cancelled() {
                            STOPPED_SIGNAL
                        } else {
                            "wake could not read subscribers from wing.db"
                        };
                        self.mark_loss_through(scope.clone(), reason, number);
                        return None;
                    }
                };
                progress.after = Some(subscribers.last()?.0);
                subscribers
            } else {
                std::mem::take(&mut progress.parked)
            };
            let mut targets = HashMap::<String, Vec<i64>>::new();
            for (id, target) in subscribers {
                targets.entry(target).or_default().push(id);
            }
            let content = &progress.content;
            let held = signal.held;
            let revoked = &signal.revoked;
            let parallel = targets.len().max(1);
            let fanout = Semaphore::new(FANOUT_WORKERS);
            let work = targets.into_iter().map(|(target, ids)| {
                let fanout = &fanout;
                async move {
                    let mut ids = ids.into_iter();
                    while let Some(id) = ids.next() {
                        if revoked.load(Ordering::Acquire) {
                            return (true, Vec::new());
                        }
                        let Some(target_worker) = dispatch_worker(fanout, stop).await else {
                            return (false, Vec::new());
                        };
                        let Some(worker) = dispatch_worker(workers, stop).await else {
                            return (false, Vec::new());
                        };
                        match self
                            .claim(id, &target, Some((scope, number, held)), stop)
                            .await
                        {
                            Ok(claim) => {
                                let message = claim
                                    .trigger
                                    .prompt
                                    .clone()
                                    .unwrap_or_else(|| content.to_string());
                                let done = scope.kind == SignalKind::Done;
                                let admission = self.admit_delivery(&claim, message).await;
                                drop(worker);
                                drop(target_worker);
                                if !self
                                    .settle_delivery(&claim, admission, i64::from(done), None)
                                    .await
                                    && stop.is_cancelled()
                                {
                                    return (false, Vec::new());
                                }
                            }
                            Err(ClaimUnavailable::Frozen) => {
                                // Keep only the undelivered suffix of this target's current page.
                                let parked = std::iter::once(id)
                                    .chain(ids)
                                    .map(|id| (id, target.clone()))
                                    .collect();
                                return (true, parked);
                            }
                            Err(ClaimUnavailable::Skipped) if stop.is_cancelled() => {
                                return (false, Vec::new());
                            }
                            Err(ClaimUnavailable::Skipped) => {}
                        }
                    }
                    (true, Vec::new())
                }
            });
            let (settled, parked) = {
                let mut work = stream::iter(work).buffer_unordered(parallel);
                let mut parked = Vec::new();
                let mut settled = true;
                while let Some((complete, waiting)) = work.next().await {
                    settled &= complete;
                    parked.extend(waiting);
                }
                (settled, parked)
            };
            if !settled {
                self.mark_loss_through(scope.clone(), STOPPED_SIGNAL, number);
                return None;
            }
            if !parked.is_empty() {
                progress.parked = parked;
                return Some(signal);
            }
            if progress.after == Some(progress.through) {
                return None;
            }
        }
    }

    fn scope_blocked(&self, scope: &Scope, number: u64, held: bool) -> bool {
        let local = self.local();
        local.disabled
            || (held && local.superseded_done(scope, number))
            || local
                .losses
                .get(scope)
                .is_some_and(|loss| number <= loss.through)
            || local.archives.contains_key(&scope.source)
    }

    async fn quiescence(
        &self,
        scope: &Scope,
        sequence: u64,
        stop: &CancellationToken,
    ) -> Result<Quiescence> {
        let source_running = self.can_run(&scope.source, stop).await;
        if self.local().archive_preparing(&scope.source) {
            return Ok(Quiescence::WaitingForWake);
        }
        if source_running? {
            return Ok(Quiescence::Running);
        }
        let (stalled, blocked, archives) = {
            let local = self.local();
            let blocked = local
                .losses
                .iter()
                .filter(|(scope, loss)| scope.kind == SignalKind::Done && loss.through == u64::MAX)
                .map(|(scope, _)| scope.source.clone())
                .collect::<HashSet<_>>();
            (
                local.stalled.clone(),
                blocked,
                local.archives.keys().cloned().collect::<HashSet<_>>(),
            )
        };
        let upstream = self
            .store
            .reverse(scope.source.clone(), stalled, blocked, archives, stop)
            .await?;
        if self.frozen_wake_graph(&scope.source, &upstream)
            || self.pending_done(&upstream, sequence)
        {
            return Ok(Quiescence::WaitingForWake);
        }
        let candidates = upstream.clone();
        let scan = async {
            let tasks = candidates
                .into_iter()
                .map(|(sid, _)| -> BoxFuture<'_, Result<bool>> {
                    let cancel = stop.clone();
                    Box::pin(async move { self.can_run(&sid, &cancel).await })
                });
            let mut candidates = stream::iter(tasks).buffer_unordered(8);
            while let Some(state) = candidates.next().await {
                if state? {
                    return Ok(true);
                }
            }
            self.can_run(&scope.source, stop).await
        };
        let running = tokio::time::timeout(PORT_DEADLINE, scan)
            .await
            .map_err(|_| {
                GatewayError::new(ErrorKind::TimedOut, "wake quiescence inspection timed out")
            })?;
        if self.frozen_wake_graph(&scope.source, &upstream) {
            return Ok(Quiescence::WaitingForWake);
        }
        if running? {
            Ok(Quiescence::Running)
        } else if self.pending_done(&upstream, sequence) {
            Ok(Quiescence::WaitingForWake)
        } else {
            Ok(Quiescence::Quiet)
        }
    }

    fn frozen_wake_graph(&self, source: &str, upstream: &[(String, bool)]) -> bool {
        let local = self.local();
        local.archive_preparing(source)
            || upstream.iter().any(|(sid, _)| local.archive_preparing(sid))
    }

    fn pending_done(&self, upstream: &[(String, bool)], sequence: u64) -> bool {
        let mut oldest = HashMap::new();
        let local = self.local();
        for (number, scope) in &local.pending_sequences {
            if scope.kind == SignalKind::Done
                && local
                    .losses
                    .get(scope)
                    .is_none_or(|loss| *number > loss.through)
                && !local.archives.contains_key(&scope.source)
            {
                oldest.entry(scope.source.clone()).or_insert(*number);
            }
        }
        drop(local);
        // Inside explicit cycles, the older pending result can proceed first.
        upstream.iter().any(|(sid, cyclic)| {
            oldest
                .get(sid)
                .is_some_and(|number| !cyclic || *number < sequence)
        })
    }

    async fn can_run(&self, sid: &str, stop: &CancellationToken) -> Result<bool> {
        tokio::select! {
            biased;
            () = stop.cancelled() => Err(GatewayError::new(ErrorKind::Cancelled, "wake is stopping")),
            state = self.session_state(sid, stop) => Ok(state? == WakeSessionState::Live { will_run_again: true }),
        }
    }

    async fn claim<'a>(
        &'a self,
        id: i64,
        target: &str,
        signal: Option<(&Scope, u64, bool)>,
        stop: &CancellationToken,
    ) -> std::result::Result<Claim<'a>, ClaimUnavailable> {
        if stop.is_cancelled()
            || self.local().disabled
            || signal.is_some_and(|(scope, number, held)| self.scope_blocked(scope, number, held))
        {
            return Err(ClaimUnavailable::Skipped);
        }
        let source = signal.map(|(scope, ..)| scope.source.as_str());
        let mut resources = vec![Resource::Trigger(id), Resource::ReadSession(target)];
        resources.extend(source.map(Resource::ReadSession));
        let Some(_operation) = self.try_operation(&resources) else {
            return Err(ClaimUnavailable::Frozen);
        };
        if self.local().in_flight.contains_key(&id) {
            return Err(ClaimUnavailable::Skipped);
        }
        let trigger = match self.store.active(id, stop).await {
            Ok(Some(trigger)) => trigger,
            Ok(None) => return Err(ClaimUnavailable::Skipped),
            Err(error) if error.kind == ErrorKind::Cancelled && stop.is_cancelled() => {
                return Err(ClaimUnavailable::Skipped);
            }
            Err(error) => {
                self.metrics.dispatch_failed();
                self.stall(id, "load before delivery", &error);
                return Err(ClaimUnavailable::Skipped);
            }
        };
        if trigger.target != target || trigger.source.as_deref() != source {
            return Err(ClaimUnavailable::Skipped);
        }
        let mut local = self.local();
        if stop.is_cancelled() || local.blocks(&trigger, signal) {
            return Err(ClaimUnavailable::Skipped);
        }
        if local.archive_preparing(&trigger.target)
            || trigger
                .source
                .as_ref()
                .is_some_and(|source| local.archive_preparing(source))
        {
            return Err(ClaimUnavailable::Frozen);
        }
        let cancel = stop.child_token();
        let write = signal
            .filter(|(scope, ..)| scope.kind == SignalKind::Done)
            .map(|_| Arc::default());
        local.in_flight.insert(
            id,
            InFlight {
                write: write.clone(),
                source: trigger.source.clone(),
                target: trigger.target.clone(),
                events: trigger.events.clone(),
                cancel: cancel.clone(),
            },
        );
        Ok(Claim {
            service: self,
            trigger,
            cancel,
            write,
        })
    }

    async fn admit_delivery(
        &self,
        claim: &Claim<'_>,
        content: String,
    ) -> Result<Option<DoneReceipt>> {
        if claim.cancel.is_cancelled() {
            return Err(GatewayError::new(
                ErrorKind::Cancelled,
                "Wake canceled before admission",
            ));
        }
        let trigger = &claim.trigger;
        let sessions = self.sessions()?;
        let message = WakeDelivery {
            session_id: trigger.target.clone(),
            content,
            request_id: Uuid::new_v4().simple().to_string(),
            origin_session_id: trigger.source.clone(),
        };
        let delivery = async {
            let admission = sessions.deliver(message, &claim.cancel);
            tokio::pin!(admission);
            tokio::select! {
                result = &mut admission => result,
                () = tokio::time::sleep(PORT_DEADLINE) => {
                    tracing::warn!(trigger_id = trigger.id, "wake: session admission timed out; waiting for settlement");
                    claim.cancel.cancel();
                    admission.await.map_err(|error| {
                        if error.kind == ErrorKind::Cancelled {
                            GatewayError::new(ErrorKind::TimedOut, "wake session admission timed out")
                        } else {
                            error
                        }
                    })
                }
            }
        };
        receipt::receive(delivery, claim.write.clone()).await
    }

    async fn settle_delivery(
        &self,
        claim: &Claim<'_>,
        admission: Result<Option<DoneReceipt>>,
        charge: i64,
        next: Option<i64>,
    ) -> bool {
        let trigger = &claim.trigger;
        let result = match admission {
            Ok(Some(receipt)) => receipt.await,
            Ok(None) => Ok(()),
            Err(error) => Err(error),
        };
        if claim.cancel.is_cancelled()
            && matches!(&result, Err(error) if error.kind == ErrorKind::Cancelled)
        {
            return false;
        }
        // Confirmed inputs still need accounting after the delivery token is canceled.
        let _settlement = self
            .settlements
            .acquire()
            .await
            .expect("Wake settlement lane is never closed");
        match result {
            Ok(()) => {
                self.metrics.count(trigger.kind, true);
                self.record_fire(trigger, charge, next).await;
            }
            Err(error) => {
                self.metrics.count(trigger.kind, false);
                let reason = match error.kind {
                    ErrorKind::SessionArchived => format!(
                        "target session {} is archived (restore it to resume wake-ups)",
                        trigger.target
                    ),
                    ErrorKind::NotFound => format!("LookupError: {error}"),
                    _ => format!("{:?}: {error}", error.kind),
                };
                self.fail(trigger.id, reason).await;
            }
        }
        true
    }

    async fn record_fire(&self, trigger: &Trigger, charge: i64, next: Option<i64>) {
        let at = now_ms();
        let mut result = self.store.fired(trigger.id, at, charge, next).await;
        if matches!(&result, Err(error) if matches!(error.kind, ErrorKind::TimedOut | ErrorKind::Overloaded))
        {
            tokio::time::sleep(Duration::from_millis(100)).await;
            result = self.store.fired(trigger.id, at, charge, next).await;
        }
        if let Err(error) = result {
            self.metrics.write_lost();
            if error.kind == ErrorKind::WriteUncertain
                && self
                    .store
                    .confirmed_fire(trigger.id, trigger.count, at)
                    .await
                    .unwrap_or(false)
            {
                tracing::warn!(
                    trigger_id = trigger.id,
                    "Wake confirmed fire after a lost write receipt"
                );
            } else {
                self.stall(trigger.id, "record fire", &error);
            }
        }
    }

    async fn fail(&self, id: i64, reason: String) {
        tracing::warn!(trigger_id = id, reason, "wake: delivery failed");
        if let Err(error) = self.store.failed(id, reason).await {
            self.note_stall(id, "record failure", &error);
        }
    }

    pub(super) async fn run_timers(&self, stop: &CancellationToken) -> Result<()> {
        let startup = now_ms();
        let mut backoff = DB_BACKOFF;
        let mut busy = HashSet::new();
        let mut work = FuturesUnordered::<BoxFuture<'_, String>>::new();
        let mut delay = Duration::ZERO;
        loop {
            if stop.is_cancelled() || self.local().disabled {
                break;
            }
            tokio::select! {
                biased;
                () = stop.cancelled() => break,
                Some(target) = work.next() => {
                    busy.remove(&target);
                    delay = Duration::ZERO;
                    continue;
                }
                () = self.timers_changed.notified(), if work.len() < TIMER_WORKERS => {},
                () = tokio::time::sleep(delay), if work.len() < TIMER_WORKERS => {},
            }
            let (mut stalled, mut blocked) = {
                let local = self.local();
                let mut blocked: HashSet<_> = local.archives.keys().cloned().collect();
                blocked.extend(local.archive_registrations.keys().cloned());
                blocked.extend(local.archive_freezing.keys().cloned());
                blocked.extend(local.archive_quarantine.iter().cloned());
                blocked.extend(busy.iter().cloned());
                (local.stalled.clone(), blocked)
            };
            self.operations.exclude_timers(&mut stalled, &mut blocked);
            let batch = match self.store.timer_batch(stalled, blocked, stop).await {
                Ok(batch) => {
                    backoff = DB_BACKOFF;
                    batch
                }
                Err(_) if stop.is_cancelled() => break,
                Err(error) => {
                    self.metrics.dispatch_failed();
                    tracing::warn!(error = ?error, "wake: failed to query wing.db schedule");
                    delay = backoff;
                    backoff = (backoff * 2).min(Duration::from_secs(30));
                    continue;
                }
            };
            let now = now_ms();
            delay = Duration::from_millis(CLOCK_RECHECK_MS as u64);
            for (id, at, target) in batch {
                if at > now {
                    delay =
                        Duration::from_millis(at.saturating_sub(now).min(CLOCK_RECHECK_MS) as u64);
                    break;
                }
                if work.len() == TIMER_WORKERS {
                    break;
                }
                if busy.insert(target.clone()) {
                    work.push(Box::pin(async move {
                        if let Ok(claim) = self.claim(id, &target, None, stop).await {
                            self.dispatch_timer(&claim, startup).await;
                        }
                        target
                    }));
                }
                // A page can contain one busy target. Refill with that target excluded.
                delay = Duration::ZERO;
            }
        }
        while work.next().await.is_some() {}
        Ok(())
    }

    async fn dispatch_timer(&self, claim: &Claim<'_>, startup: i64) {
        let trigger = &claim.trigger;
        let now = now_ms();
        let Some(at) = trigger.next.filter(|at| *at <= now) else {
            return;
        };
        let spec_text = trigger.spec.as_deref().unwrap_or_default();
        let schedule = Spec::parse(spec_text).and_then(|spec| {
            let missed = at <= startup && trigger.created <= startup && !spec.one_shot();
            let next = (!spec.one_shot())
                .then(|| spec.schedule(if missed { startup } else { now }))
                .transpose()?;
            Ok((missed, next))
        });
        let (missed, next) = match schedule {
            Ok(schedule) => schedule,
            Err(error) => {
                self.fail(trigger.id, error.detail).await;
                return;
            }
        };
        if missed && let Some(next) = next {
            if let Err(error) = self.store.reschedule(trigger.id, at, next).await {
                self.metrics.write_lost();
                if error.kind == ErrorKind::WriteUncertain
                    && self
                        .store
                        .confirmed_realign(trigger.id, next)
                        .await
                        .unwrap_or(false)
                {
                    tracing::warn!(
                        trigger_id = trigger.id,
                        "wake: confirmed recurring schedule after an uncertain receipt"
                    );
                } else {
                    self.stall(trigger.id, "realign recurring timer", &error);
                }
            }
            return;
        }
        let prompt = trigger.prompt.clone().unwrap_or_default();
        let spec_text = spec_text.to_owned();
        let ordinal = trigger.count.saturating_add(1);
        let content =
            tokio::task::spawn_blocking(move || envelope::timer(&spec_text, ordinal, &prompt))
                .await;
        match content {
            Ok(content) => {
                let admission = self.admit_delivery(claim, content).await;
                self.settle_delivery(claim, admission, 1, next).await;
            }
            Err(error) => {
                self.fail(trigger.id, format!("wake timer renderer failed: {error}"))
                    .await;
            }
        }
    }

    pub(super) async fn run_losses(&self, stop: &CancellationToken) -> Result<()> {
        loop {
            let stopping = stop.is_cancelled();
            let losses = self.local().losses.clone();
            if losses.is_empty() {
                if stopping {
                    return Ok(());
                }
                tokio::select! {
                    () = stop.cancelled() => {},
                    () = self.losses_changed.notified() => {},
                }
                continue;
            }
            let mut failure = None;
            let work = losses.into_iter().map(|(scope, loss)| async move {
                let _operation = self
                    .operation(
                        &[Resource::Session(&scope.source)],
                        &CancellationToken::new(),
                    )
                    .await?;
                self.settle_loss(&scope, loss).await.inspect_err(|error| {
                    tracing::error!(
                        session_id = scope.source,
                        ?error,
                        "wake: lost signal remains suppressed after wing.db failure"
                    );
                })
            });
            let mut work = stream::iter(work).buffer_unordered(super::CONTROL_WORKERS);
            while let Some(result) = work.next().await {
                if let Err(error) = result {
                    failure.get_or_insert(error);
                }
            }
            if stopping {
                return failure.map_or(Ok(()), Err);
            }
            if failure.is_some() {
                wait(stop, DB_BACKOFF).await;
            }
        }
    }
}

async fn dispatch_worker<'a>(
    workers: &'a Semaphore,
    stop: &CancellationToken,
) -> Option<SemaphorePermit<'a>> {
    tokio::select! {
        biased;
        () = stop.cancelled() => None,
        worker = workers.acquire() => worker.ok(),
    }
}

async fn wait(stop: &CancellationToken, duration: Duration) {
    tokio::select! {
        () = stop.cancelled() => {},
        () = tokio::time::sleep(duration) => {},
    }
}
