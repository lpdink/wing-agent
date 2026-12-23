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
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::boundary::{
    CancellationToken, ErrorKind, GatewayError, Result,
    services::{WakeDelivery, WakeSessionState},
};

use super::{
    InFlight, PORT_DEADLINE, Scope, Signal, SignalKind, WakeService, envelope,
    spec::{Spec, now_ms},
    store::Trigger,
};

const EVENT_WORKERS: usize = 16;
const FANOUT_WORKERS: usize = 4;
const TIMER_WORKERS: usize = 8;
const DB_BACKOFF: Duration = Duration::from_secs(1);
const CLOCK_RECHECK_MS: i64 = 30_000;

struct Claim<'a> {
    service: &'a WakeService,
    trigger: Trigger,
    cancel: CancellationToken,
}

impl Drop for Claim<'_> {
    fn drop(&mut self) {
        self.service.local().in_flight.remove(&self.trigger.id);
    }
}

impl WakeService {
    pub(super) async fn run_signals(
        &self,
        mut recv: mpsc::Receiver<Signal>,
        stop: &CancellationToken,
    ) {
        let mut pending = VecDeque::<Signal>::new();
        let mut active = HashSet::new();
        let mut processing = FuturesUnordered::<BoxFuture<'_, String>>::new();
        let mut closing = false;
        let mut received_all = false;
        loop {
            while processing.len() < EVENT_WORKERS {
                let Some(position) = pending
                    .iter()
                    .position(|signal| !active.contains(&signal.scope.source))
                else {
                    break;
                };
                let signal = pending.remove(position).unwrap();
                let source = signal.scope.source.clone();
                active.insert(source.clone());
                processing.push(Box::pin(async move {
                    self.dispatch_signal(signal).await;
                    source
                }));
            }
            if processing.is_empty() && received_all {
                return;
            }
            tokio::select! {
                biased;
                () = stop.cancelled(), if !closing => {
                    recv.close();
                    closing = true;
                }
                Some(source) = processing.next() => { active.remove(&source); }
                signal = recv.recv(), if !received_all => match signal {
                    Some(signal) => pending.push_back(signal),
                    None => received_all = true,
                }
            }
        }
    }

    async fn dispatch_signal(&self, signal: Signal) {
        let Signal {
            scope,
            event,
            revoked,
            sequence,
            _count,
            _bytes,
        } = signal;
        if revoked.load(Ordering::Acquire) || self.scope_blocked(&scope) {
            return;
        }
        let cancel = CancellationToken::new();
        let through = match self
            .store
            .fence(scope.source.clone(), scope.kind, &cancel)
            .await
        {
            Ok(Some(through)) => through,
            Ok(None) => return,
            Err(error) => {
                tracing::error!(session_id = scope.source, error = ?error, "wake: failed to load trigger IDs");
                self.mark_lost(scope, "wake could not load subscribers from wing.db");
                return;
            }
        };
        if scope.kind == SignalKind::Done {
            match self.held(&scope.source).await {
                Ok(true) => {
                    self.metrics.held.fetch_add(1, Ordering::Relaxed);
                    tracing::info!(
                        session_id = scope.source,
                        "wake: held done while the source or its wake graph can still run"
                    );
                    return;
                }
                Ok(false) => {}
                Err(error) => tracing::warn!(session_id = scope.source, error = ?error,
                    "wake: failed to judge quiescence; delivering anyway"),
            }
        }
        let rendered = match tokio::task::spawn_blocking(move || envelope::session(event)).await {
            Ok(Ok(rendered)) => Arc::<str>::from(rendered),
            Ok(Err(error)) => {
                tracing::error!(session_id = scope.source, error = ?error, "wake: incomplete event");
                self.mark_lost(scope, "wake signal has incomplete envelope fields");
                return;
            }
            Err(error) => {
                tracing::error!(session_id = scope.source, error = ?error, "wake: envelope renderer failed");
                self.mark_lost(scope, "wake envelope renderer failed");
                return;
            }
        };
        let mut after = None;
        loop {
            if revoked.load(Ordering::Acquire) || self.scope_blocked(&scope) {
                return;
            }
            let subscribers = match self
                .store
                .subscribers(scope.source.clone(), scope.kind, after, through, &cancel)
                .await
            {
                Ok(subscribers) => subscribers,
                Err(error) => {
                    tracing::error!(session_id = scope.source, error = ?error, "wake: failed to read subscribers");
                    self.mark_lost(scope, "wake could not read subscribers from wing.db");
                    return;
                }
            };
            let Some((last, _)) = subscribers.last() else {
                return;
            };
            after = Some(*last);
            let mut targets = HashMap::<String, Vec<i64>>::new();
            for (id, target) in subscribers {
                targets.entry(target).or_default().push(id);
            }
            let number = sequence.number;
            let work = targets.into_values().map(|ids| -> BoxFuture<'_, ()> {
                let (scope, cancel, rendered, revoked) = (&scope, &cancel, &rendered, &revoked);
                Box::pin(async move {
                    for id in ids {
                        if revoked.load(Ordering::Acquire) {
                            return;
                        }
                        if let Some(claim) = self.claim(id, Some((scope, number)), cancel).await {
                            let content = claim
                                .trigger
                                .prompt
                                .clone()
                                .unwrap_or_else(|| rendered.to_string());
                            self.deliver(
                                &claim,
                                content,
                                i64::from(scope.kind == SignalKind::Done),
                                None,
                                cancel,
                            )
                            .await;
                        }
                    }
                })
            });
            stream::iter(work)
                .buffer_unordered(FANOUT_WORKERS)
                .for_each(|()| async {})
                .await;
            if after == Some(through) {
                return;
            }
        }
    }

    fn scope_blocked(&self, scope: &Scope) -> bool {
        let local = self.local();
        local.disabled
            || local.losses.contains_key(scope)
            || local.archives.contains_key(&scope.source)
    }

    async fn held(&self, source: &str) -> Result<bool> {
        if self.can_run(source).await? {
            return Ok(true);
        }
        let (stalled, blocked, archives) = {
            let local = self.local();
            let blocked = local
                .losses
                .keys()
                .filter(|scope| scope.kind == SignalKind::Done)
                .map(|scope| scope.source.clone())
                .collect::<HashSet<_>>();
            (
                local.stalled.clone(),
                blocked,
                local.archives.keys().cloned().collect::<HashSet<_>>(),
            )
        };
        let cancel = CancellationToken::new();
        let upstream = self
            .store
            .reverse(source.to_owned(), stalled, blocked, archives, &cancel)
            .await?;
        let scan = async {
            let tasks = upstream
                .into_iter()
                .map(|sid| -> BoxFuture<'_, Result<bool>> {
                    Box::pin(async move { self.can_run(&sid).await })
                });
            let mut candidates = stream::iter(tasks).buffer_unordered(8);
            while let Some(state) = candidates.next().await {
                if state? {
                    return Ok(true);
                }
            }
            self.can_run(source).await
        };
        tokio::time::timeout(PORT_DEADLINE, scan)
            .await
            .map_err(|_| {
                GatewayError::new(ErrorKind::TimedOut, "wake quiescence inspection timed out")
            })?
    }

    async fn can_run(&self, sid: &str) -> Result<bool> {
        let state = self.session_state(sid, &CancellationToken::new()).await?;
        Ok(state
            == WakeSessionState::Live {
                will_run_again: true,
            })
    }

    async fn claim<'a>(
        &'a self,
        id: i64,
        signal: Option<(&Scope, u64)>,
        stop: &CancellationToken,
    ) -> Option<Claim<'a>> {
        let _serial = self.mutation.lock().await;
        if stop.is_cancelled()
            || self.local().disabled
            || signal.is_some_and(|(scope, _)| self.scope_blocked(scope))
        {
            return None;
        }
        let trigger = match self.store.active(id, stop).await {
            Ok(Some(trigger)) => trigger,
            Ok(None) => return None,
            Err(error) if error.kind == ErrorKind::Cancelled && stop.is_cancelled() => return None,
            Err(error) => {
                self.note_stall(id, "load before delivery", &error);
                return None;
            }
        };
        let mut local = self.local();
        if stop.is_cancelled() || local.blocks(&trigger, signal) {
            return None;
        }
        let cancel = stop.child_token();
        local.in_flight.insert(
            id,
            InFlight {
                source: trigger.source.clone(),
                target: trigger.target.clone(),
                cancel: cancel.clone(),
            },
        );
        Some(Claim {
            service: self,
            trigger,
            cancel,
        })
    }

    async fn deliver(
        &self,
        claim: &Claim<'_>,
        content: String,
        charge: i64,
        next: Option<i64>,
        stop: &CancellationToken,
    ) {
        if claim.cancel.is_cancelled() {
            return;
        }
        let trigger = &claim.trigger;
        let result = match self.sessions() {
            Ok(sessions) => {
                let message = WakeDelivery {
                    session_id: trigger.target.clone(),
                    content,
                    request_id: Uuid::new_v4().simple().to_string(),
                    origin_session_id: trigger.source.clone(),
                };
                let delivery = sessions.deliver(message, &claim.cancel);
                tokio::pin!(delivery);
                tokio::select! {
                    result = &mut delivery => result,
                    () = tokio::time::sleep(PORT_DEADLINE) => {
                        tracing::warn!(trigger_id = trigger.id, "wake: session admission timed out; waiting for settlement");
                        claim.cancel.cancel();
                        delivery.await.map_err(|error| {
                            if error.kind == ErrorKind::Cancelled {
                                GatewayError::new(ErrorKind::TimedOut, "wake session admission timed out")
                            } else {
                                error
                            }
                        })
                    }
                }
            }
            Err(error) => Err(error),
        };
        if stop.is_cancelled()
            && matches!(&result, Err(error) if error.kind == ErrorKind::Cancelled)
        {
            return;
        }
        let _serial = self.mutation.lock().await;
        match result {
            Ok(()) => {
                self.metrics.count(trigger.kind, true);
                if let Err(error) = self.store.fired(trigger.id, now_ms(), charge, next).await {
                    self.note_stall(trigger.id, "record fire", &error);
                }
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
        loop {
            if stop.is_cancelled() || self.local().disabled {
                return Ok(());
            }
            let (stalled, archives) = {
                let local = self.local();
                (
                    local.stalled.clone(),
                    local.archives.keys().cloned().collect::<HashSet<_>>(),
                )
            };
            let batch = match self.store.timer_batch(stalled, archives, stop).await {
                Ok(batch) => {
                    backoff = DB_BACKOFF;
                    batch
                }
                Err(_) if stop.is_cancelled() => return Ok(()),
                Err(error) => {
                    tracing::warn!(error = ?error, "wake: failed to query wing.db schedule");
                    wait(stop, backoff).await;
                    backoff = (backoff * 2).min(Duration::from_secs(30));
                    continue;
                }
            };
            let now = now_ms();
            if let Some((_, at, _)) = batch.first()
                && *at <= now
            {
                let mut targets = HashMap::<String, Vec<i64>>::new();
                for (id, _, target) in batch.into_iter().take_while(|(_, at, _)| *at <= now) {
                    targets.entry(target).or_default().push(id);
                }
                stream::iter(targets.into_values())
                    .for_each_concurrent(TIMER_WORKERS, |ids| async move {
                        for id in ids {
                            if let Some(claim) = self.claim(id, None, stop).await {
                                self.dispatch_timer(&claim, startup, stop).await;
                            }
                        }
                    })
                    .await;
                continue;
            }
            let delay = batch.first().map_or(CLOCK_RECHECK_MS, |(_, at, _)| {
                at.saturating_sub(now).clamp(1, CLOCK_RECHECK_MS)
            });
            tokio::select! {
                () = stop.cancelled() => return Ok(()),
                () = self.timers_changed.notified() => {},
                () = tokio::time::sleep(Duration::from_millis(delay as u64)) => {},
            }
        }
    }

    async fn dispatch_timer(&self, claim: &Claim<'_>, startup: i64, stop: &CancellationToken) {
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
                let _serial = self.mutation.lock().await;
                self.fail(trigger.id, error.detail).await;
                return;
            }
        };
        if missed && let Some(next) = next {
            let _serial = self.mutation.lock().await;
            if let Err(error) = self.store.reschedule(trigger.id, next).await {
                self.note_stall(trigger.id, "realign recurring timer", &error);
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
            Ok(content) => self.deliver(claim, content, 1, next, stop).await,
            Err(error) => {
                let _serial = self.mutation.lock().await;
                self.fail(trigger.id, format!("wake timer renderer failed: {error}"))
                    .await;
            }
        }
    }

    pub(super) async fn run_losses(&self, stop: &CancellationToken) {
        loop {
            let losses = self.local().losses.clone();
            if losses.is_empty() {
                tokio::select! {
                    () = stop.cancelled() => return,
                    () = self.losses_changed.notified() => continue,
                }
            }
            let mut retry = false;
            for (scope, reason) in losses {
                let _serial = self.mutation.lock().await;
                match self
                    .store
                    .lost(scope.source.clone(), scope.kind, reason)
                    .await
                {
                    Ok(count) => {
                        self.local().losses.remove(&scope);
                        tracing::warn!(
                            session_id = scope.source,
                            event = scope.kind.text(),
                            count,
                            "wake: settled lost signal"
                        );
                    }
                    Err(error) => {
                        tracing::error!(session_id = scope.source, error = ?error, "wake: lost signal remains suppressed after wing.db failure");
                        retry = true;
                    }
                }
            }
            if stop.is_cancelled() {
                return;
            }
            if retry {
                wait(stop, DB_BACKOFF).await;
            }
        }
    }
}

async fn wait(stop: &CancellationToken, duration: Duration) {
    tokio::select! {
        () = stop.cancelled() => {},
        () = tokio::time::sleep(duration) => {},
    }
}
