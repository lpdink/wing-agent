use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
    sync::atomic::Ordering,
    time::Duration,
};

use futures_util::{StreamExt, future::BoxFuture, stream::FuturesUnordered};
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::boundary::{
    CancellationToken, ErrorKind, GatewayError, Result,
    services::{WakeDelivery, WakeSessionState},
};

use crate::session::wake_write::WakeWrite;

use super::{
    InFlight, PORT_DEADLINE, Resource, Scope, Signal, SignalKind, SignalSequence, WakeService,
    envelope, includes_event,
    receipt::{self, DoneReceipt},
    spec::{Spec, now_ms},
    store::{IncomingSubscription, Trigger},
};

const DB_BACKOFF: Duration = Duration::from_secs(1);
const CLOCK_RECHECK_MS: i64 = 30_000;
const STOPPED_SIGNAL: &str = "wake stopped before signal delivery completed";

enum Quiescence {
    Quiet,
    Running,
    WaitingForWake,
}

// A source plans in sequence. Repeated work for one source and target shares a receipt dependency.
type TargetKey = (String, String);

struct TargetTail {
    sequence: u64,
    settled: CancellationToken,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WaitFor {
    Source,
    Quiescence,
}

struct PendingSignal {
    signal: Signal,
    deferred: Option<(u64, WaitFor)>,
}

fn defer_signal(
    pending: &mut VecDeque<PendingSignal>,
    signal: Signal,
    revision: u64,
    wait: WaitFor,
) {
    let position =
        pending.partition_point(|entry| entry.signal.sequence.number < signal.sequence.number);
    pending.insert(
        position,
        PendingSignal {
            signal,
            deferred: Some((revision, wait)),
        },
    );
}

enum Preparation {
    Deferred(Signal, WaitFor),
    Ready(Signal, String, Vec<(i64, String)>),
    Finished,
}

enum ClaimUnavailable {
    Frozen,
    Skipped,
}

enum TargetOrder {
    Clear,
    Waiting,
    NeedsLookup,
}

struct TargetAdmission<'a> {
    sequence: &'a SignalSequence,
    target: String,
}

impl Drop for TargetAdmission<'_> {
    fn drop(&mut self) {
        self.sequence.target_admitted(&self.target);
    }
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
        mut recv: mpsc::UnboundedReceiver<Signal>,
        stop: &CancellationToken,
    ) {
        let mut pending = VecDeque::new();
        let mut active = HashSet::new();
        let mut preparing = FuturesUnordered::<BoxFuture<'_, (String, u64, Preparation)>>::new();
        let mut deliveries = FuturesUnordered::new();
        let mut targets = HashMap::<TargetKey, TargetTail>::new();
        let mut closing = false;
        let mut received_all = false;
        loop {
            if stop.is_cancelled() && !closing {
                recv.close();
                closing = true;
                for PendingSignal { signal, .. } in pending.drain(..) {
                    self.mark_loss_through(
                        signal.scope.clone(),
                        STOPPED_SIGNAL,
                        signal.sequence.number,
                    );
                }
            }
            let changed = self.activity.changed.notified();
            let revision = self.activity.revision.load(Ordering::Acquire);
            if !closing {
                while let Some(signal) = self.take_preparation(&mut pending, &active, revision) {
                    let source = signal.scope.source.clone();
                    active.insert(source.clone());
                    preparing.push(Box::pin(async move {
                        let preparation = self.prepare_signal(signal, stop).await;
                        (source, revision, preparation)
                    }));
                }
            }
            if preparing.is_empty() && deliveries.is_empty() && received_all {
                return;
            }
            tokio::select! {
                biased;
                () = stop.cancelled(), if !closing => {},
                Some((source, revision, preparation)) = preparing.next() => {
                    active.remove(&source);
                    match preparation {
                        Preparation::Deferred(signal, wait) if !closing => defer_signal(&mut pending, signal, revision, wait),
                        Preparation::Deferred(signal, _) | Preparation::Ready(signal, ..) if closing => {
                            self.mark_loss_through(signal.scope.clone(), STOPPED_SIGNAL, signal.sequence.number);
                        }
                        Preparation::Ready(signal, content, subscribers) => {
                            let jobs = order_targets(&signal, subscribers, &mut targets);
                            deliveries.push(self.deliver_signal(signal, content, jobs, stop));
                        }
                        Preparation::Finished | Preparation::Deferred(..) => {},
                    }
                }
                Some((sequence, finished)) = deliveries.next() => {
                    for key in finished {
                        if targets.get(&key).is_some_and(|tail| tail.sequence == sequence) {
                            targets.remove(&key);
                        }
                    }
                }
                signal = recv.recv(), if !received_all => match signal {
                    Some(signal) if closing => self.mark_loss_through(signal.scope.clone(), STOPPED_SIGNAL, signal.sequence.number),
                    Some(signal) => pending.push_back(PendingSignal { signal, deferred: None }),
                    None => received_all = true,
                },
                () = changed, if !closing => {},
            }
        }
    }

    fn take_preparation(
        &self,
        pending: &mut VecDeque<PendingSignal>,
        active: &HashSet<String>,
        revision: u64,
    ) -> Option<Signal> {
        let mut waiting_sources = HashSet::new();
        let position = pending
            .iter()
            .position(|PendingSignal { signal, deferred }| {
                let source = signal.scope.source.as_str();
                if active.contains(source) || waiting_sources.contains(source) {
                    return false;
                }
                if let Some((previous, wait)) = *deferred
                    && previous == revision
                {
                    // Source leases affect every signal from the source. An Ask can pass a Done waiting for quiescence.
                    if wait == WaitFor::Source {
                        waiting_sources.insert(source);
                    }
                    return false;
                }
                let frozen = !signal.revoked.load(Ordering::Acquire)
                    && self.local().archive_preparing(source);
                if frozen {
                    waiting_sources.insert(source);
                }
                !frozen
            })?;
        pending.remove(position).map(|entry| entry.signal)
    }

    async fn prepare_signal(&self, mut signal: Signal, stop: &CancellationToken) -> Preparation {
        let scope = &signal.scope;
        let number = signal.sequence.number;
        if signal.revoked.load(Ordering::Acquire) || self.scope_blocked(scope, number, signal.held)
        {
            return Preparation::Finished;
        }
        if stop.is_cancelled() {
            self.mark_loss_through(scope.clone(), STOPPED_SIGNAL, number);
            return Preparation::Finished;
        }
        if self.local().archive_preparing(&scope.source) {
            return Preparation::Deferred(signal, WaitFor::Source);
        }
        let Some(read_scope) = self.try_operation(&[Resource::ReadSession(&scope.source)]) else {
            return Preparation::Deferred(signal, WaitFor::Source);
        };
        let superseded = self.local().superseded_done(scope, number);
        let through = match self
            .store
            .fence(scope.source.clone(), scope.kind, superseded, stop)
            .await
        {
            Ok(Some(through)) => through,
            Ok(None) => return Preparation::Finished,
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
                return Preparation::Finished;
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
                    return if pending {
                        signal.sequence.plan(HashSet::new());
                        Preparation::Deferred(signal, WaitFor::Quiescence)
                    } else {
                        Preparation::Finished
                    };
                }
                Ok(Quiescence::Quiet) => {}
                Err(error) if stop.is_cancelled() => {
                    self.mark_loss_through(scope.clone(), STOPPED_SIGNAL, number);
                    tracing::debug!(?error, "wake: quiescence canceled");
                    return Preparation::Finished;
                }
                Err(error) => tracing::warn!(session_id = scope.source, error = ?error,
                    "wake: failed to judge quiescence; delivering anyway"),
            }
        }
        let event = signal
            .event
            .take()
            .expect("new Wake signal contains its event");
        let content = match tokio::task::spawn_blocking(move || envelope::session(event)).await {
            Ok(Ok(rendered)) => rendered,
            Ok(Err(error)) => {
                tracing::error!(session_id = scope.source, ?error, "wake: incomplete event");
                self.mark_loss_through(
                    scope.clone(),
                    "wake signal has incomplete envelope fields",
                    number,
                );
                return Preparation::Finished;
            }
            Err(error) => {
                tracing::error!(
                    session_id = scope.source,
                    ?error,
                    "wake: envelope renderer failed"
                );
                self.mark_loss_through(scope.clone(), "wake envelope renderer failed", number);
                return Preparation::Finished;
            }
        };
        let subscribers = match self
            .store
            .subscribers(scope.source.clone(), scope.kind, through, stop)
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
                return Preparation::Finished;
            }
        };
        signal.sequence.plan(
            subscribers
                .iter()
                .map(|(_, target)| target.clone())
                .collect(),
        );
        Preparation::Ready(signal, content, subscribers)
    }

    async fn deliver_signal(
        &self,
        signal: Signal,
        content: String,
        jobs: Vec<TargetJob>,
        stop: &CancellationToken,
    ) -> (u64, Vec<TargetKey>) {
        let mut work: FuturesUnordered<_> = jobs
            .into_iter()
            .map(|job| self.deliver_target(&signal, &content, job, stop))
            .collect();
        let mut finished = Vec::new();
        let mut interrupted = false;
        while let Some((key, settled)) = work.next().await {
            finished.push(key);
            interrupted |= !settled;
        }
        if interrupted {
            self.mark_loss_through(signal.scope.clone(), STOPPED_SIGNAL, signal.sequence.number);
        }
        (signal.sequence.number, finished)
    }

    async fn deliver_target(
        &self,
        signal: &Signal,
        content: &str,
        job: TargetJob,
        stop: &CancellationToken,
    ) -> (TargetKey, bool) {
        let TargetJob {
            key,
            ids,
            previous,
            settled,
        } = job;
        let _settled = settled.drop_guard();
        let mut arrival = Some(TargetAdmission {
            sequence: &signal.sequence,
            target: key.1.clone(),
        });
        if let Some(previous) = previous {
            tokio::select! {
                biased;
                () = stop.cancelled() => return (key, false),
                () = previous.cancelled() => {},
            }
        }
        let scope = &signal.scope;
        let number = signal.sequence.number;
        let held = signal.held;
        let mut ids = ids.into_iter().peekable();
        while let Some(id) = ids.next() {
            let claim = loop {
                let changed = self.activity.changed.notified();
                if stop.is_cancelled() {
                    return (key, false);
                }
                if signal.revoked.load(Ordering::Acquire) || self.scope_blocked(scope, number, held)
                {
                    return (key, true);
                }
                match self
                    .claim(id, &key.1, Some((scope, number, held)), stop)
                    .await
                {
                    Ok(claim) => break Some(claim),
                    Err(ClaimUnavailable::Skipped) => break None,
                    Err(ClaimUnavailable::Frozen) => tokio::select! {
                        () = stop.cancelled() => return (key, false),
                        () = changed => {},
                    },
                }
            };
            let Some(claim) = claim else {
                if stop.is_cancelled() {
                    return (key, false);
                }
                continue;
            };
            let message = claim
                .trigger
                .prompt
                .clone()
                .unwrap_or_else(|| content.to_owned());
            let admission = self.admit_delivery(&claim, message).await;
            if ids.peek().is_none() {
                drop(arrival.take());
            }
            let done = scope.kind == SignalKind::Done;
            if !self
                .settle_delivery(&claim, admission, i64::from(done), None)
                .await
                && stop.is_cancelled()
            {
                return (key, false);
            }
        }
        (key, true)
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
        let running = {
            let mut candidates: FuturesUnordered<_> = upstream
                .iter()
                .map(|(sid, _)| self.can_run(sid, stop))
                .collect();
            let mut running = false;
            while let Some(state) = candidates.next().await {
                if state? {
                    running = true;
                    break;
                }
            }
            running
        } || self.can_run(&scope.source, stop).await?;
        if self.frozen_wake_graph(&scope.source, &upstream) {
            return Ok(Quiescence::WaitingForWake);
        }
        if running {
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
        for (number, dispatch) in &local.pending_sequences {
            let scope = &dispatch.scope;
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

    fn target_order(
        &self,
        target: &str,
        scope: &Scope,
        sequence: u64,
        incoming: Option<&[IncomingSubscription]>,
    ) -> TargetOrder {
        let local = self.local();
        let mut lookup = false;
        for (&number, older) in local.pending_sequences.range(..sequence) {
            if older.scope.source == scope.source
                || local.archives.contains_key(&older.scope.source)
                || local
                    .losses
                    .get(&older.scope)
                    .is_some_and(|loss| number <= loss.through)
            {
                continue;
            }
            let precedes = match (&older.targets, incoming) {
                (Some(targets), _) => targets.contains(target),
                (None, Some(incoming)) => incoming.iter().any(|trigger| {
                    trigger.source == older.scope.source
                        && includes_event(&trigger.events, older.scope.kind)
                        && !local.stalled.contains(&trigger.id)
                        && local
                            .activated_after
                            .get(&trigger.id)
                            .is_none_or(|fence| *fence < number)
                        && !(trigger.remaining_done == Some(1)
                            && local.superseded_done(&older.scope, number))
                }),
                (None, None) => {
                    lookup = true;
                    false
                }
            };
            if precedes {
                return TargetOrder::Waiting;
            }
        }
        if lookup {
            TargetOrder::NeedsLookup
        } else {
            TargetOrder::Clear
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
        if let Some((scope, number, _)) = signal {
            // Discover only predecessors for this target. The endpoint lease covers concurrent registration.
            let order = match self.target_order(target, scope, number, None) {
                TargetOrder::NeedsLookup => {
                    match self.store.incoming(target.to_owned(), stop).await {
                        Ok(incoming) => self.target_order(target, scope, number, Some(&incoming)),
                        Err(_) if stop.is_cancelled() => return Err(ClaimUnavailable::Skipped),
                        Err(error) => {
                            self.metrics.dispatch_failed();
                            self.stall(id, "load delivery predecessors", &error);
                            return Err(ClaimUnavailable::Skipped);
                        }
                    }
                }
                order => order,
            };
            if matches!(order, TargetOrder::Waiting) {
                return Err(ClaimUnavailable::Frozen);
            }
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
                () = self.timers_changed.notified() => {},
                () = tokio::time::sleep(delay) => {},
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
        let mut busy = HashSet::new();
        let mut settling = FuturesUnordered::new();
        let mut failure = None;
        loop {
            let stopping = stop.is_cancelled();
            for scope in self.local().losses.keys() {
                if busy.insert(scope.clone()) {
                    let scope = scope.clone();
                    settling.push(async move {
                        let result = self.settle_scope_loss(&scope, stop).await;
                        (scope, result)
                    });
                }
            }
            if stopping && settling.is_empty() {
                return failure.map_or(Ok(()), Err);
            }
            tokio::select! {
                Some((scope, result)) = settling.next() => match result {
                    Ok(()) => { busy.remove(&scope); }
                    Err(error) => { failure.get_or_insert(error); }
                },
                () = stop.cancelled(), if !stopping => {},
                () = self.losses_changed.notified(), if !stopping => {},
            }
        }
    }

    async fn settle_scope_loss(&self, scope: &Scope, stop: &CancellationToken) -> Result<()> {
        loop {
            let stopping = stop.is_cancelled();
            let Some(loss) = self.local().losses.get(scope).copied() else {
                return Ok(());
            };
            let result = async {
                let _operation = self
                    .operation(
                        &[Resource::Session(&scope.source)],
                        &CancellationToken::new(),
                    )
                    .await?;
                self.settle_loss(scope, loss).await
            }
            .await;
            if let Err(error) = result {
                tracing::error!(
                    session_id = scope.source,
                    ?error,
                    "wake: lost signal remains suppressed after wing.db failure"
                );
                if stopping {
                    return Err(error);
                }
                wait(stop, DB_BACKOFF).await;
            }
        }
    }
}

struct TargetJob {
    key: TargetKey,
    ids: Vec<i64>,
    previous: Option<CancellationToken>,
    settled: CancellationToken,
}

fn order_targets(
    signal: &Signal,
    subscribers: Vec<(i64, String)>,
    tails: &mut HashMap<TargetKey, TargetTail>,
) -> Vec<TargetJob> {
    let mut targets = HashMap::<String, Vec<i64>>::new();
    for (id, target) in subscribers {
        targets.entry(target).or_default().push(id);
    }
    targets
        .into_iter()
        .map(|(target, ids)| {
            let key = (signal.scope.source.clone(), target);
            let settled = CancellationToken::new();
            let previous = tails
                .insert(
                    key.clone(),
                    TargetTail {
                        sequence: signal.sequence.number,
                        settled: settled.clone(),
                    },
                )
                .map(|tail| tail.settled);
            TargetJob {
                key,
                ids,
                previous,
                settled,
            }
        })
        .collect()
}

async fn wait(stop: &CancellationToken, duration: Duration) {
    tokio::select! {
        () = stop.cancelled() => {},
        () = tokio::time::sleep(duration) => {},
    }
}

#[cfg(test)]
#[path = "dispatch_tests.rs"]
mod tests;
