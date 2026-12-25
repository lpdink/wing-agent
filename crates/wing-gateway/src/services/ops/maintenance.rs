use std::{
    future::Future,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use tokio::time::{Instant, sleep_until};

use crate::boundary::{
    BackgroundService, CancellationToken, ErrorKind, GatewayError, Result,
    services::{ServiceDependencies, SessionMaintenance},
    storage::{Database, SessionStore},
};

use crate::storage::{Storage, database::reclaim_main};

use super::{ErrorSignal, Metrics, Ops};

const DAY: Duration = Duration::from_secs(86_400);
const SECOND: Duration = Duration::from_secs(1);
const SPILL_INTERVAL: Duration = Duration::from_secs(6 * 3600);
const RECLAIM_START: Duration = Duration::from_secs(15);
const TERMINAL_INTERVAL: Duration = Duration::from_secs(60);
const TERMINAL_IDLE: Duration = Duration::from_secs(30 * 60);
const MIN_TICK: Duration = Duration::from_millis(10);
const CATALOG_RETRIES: u32 = 6;

#[async_trait]
pub trait TerminalReaper: Send + Sync {
    /// Settle actual PTY removals before returning. The owner emits per-terminal metrics.
    async fn reap(&self, idle: Duration, cancel: &CancellationToken) -> Result<()>;
}

pub struct Maintenance {
    ops: Arc<Ops>,
    sessions: Arc<dyn SessionMaintenance>,
    database: Arc<dyn Database>,
    storage: OnceLock<Arc<Storage>>,
    terminals: OnceLock<Arc<dyn TerminalReaper>>,
    stores: Vec<Arc<dyn SessionStore>>,
    eviction_interval: f64,
    archive_interval: f64,
    archive_start: f64,
    running: AtomicBool,
}

impl Maintenance {
    pub fn new(
        ops: Arc<Ops>,
        deps: &ServiceDependencies,
        stores: Vec<Arc<dyn SessionStore>>,
    ) -> Result<Arc<Self>> {
        let generation = deps.config.snapshot()?;
        let sessions = generation.effective().get("sessions");
        let seconds = |section, field, default, permit_zero| -> Result<f64> {
            let raw = sessions
                .and_then(|s| s.get(section))
                .and_then(|s| s.get(field));
            let duration = raw
                .map_or(Some(default), serde_json::Value::as_f64)
                .filter(|value| {
                    value.is_finite() && (*value > 0. || (permit_zero && *value == 0.))
                });
            duration.ok_or_else(|| {
                GatewayError::new(
                    ErrorKind::InvalidInput,
                    format!("invalid maintenance interval {section}.{field}"),
                )
            })
        };
        Ok(Arc::new(Self {
            ops,
            sessions: deps.maintenance.clone(),
            database: deps.database.clone(),
            storage: OnceLock::new(),
            terminals: OnceLock::new(),
            stores,
            eviction_interval: seconds("eviction", "sweep_interval_seconds", 300., false)?,
            archive_interval: seconds(
                "archive",
                "sweep_interval_seconds",
                DAY.as_secs_f64(),
                false,
            )?,
            archive_start: seconds("archive", "startup_delay_seconds", 60., true)?,
            running: AtomicBool::new(false),
        }))
    }

    /// Bind the same S2 owner as the gateway before starting `run`.
    pub fn bind_storage(&self, storage: Arc<Storage>) -> Result<()> {
        if !Arc::ptr_eq(&self.database, &storage.db) {
            return Err(GatewayError::new(
                ErrorKind::InvalidInput,
                "maintenance and storage must share the main database port",
            ));
        }
        self.storage.set(storage).map_err(|_| {
            GatewayError::new(ErrorKind::Conflict, "maintenance storage already bound")
        })
    }

    /// Bind the live terminal owner before starting `run`, when the terminal service is mounted.
    pub fn bind_terminals(&self, terminals: Arc<dyn TerminalReaper>) -> Result<()> {
        self.terminals.set(terminals).map_err(|_| {
            GatewayError::new(
                ErrorKind::Conflict,
                "maintenance terminal owner already bound",
            )
        })
    }

    async fn sweep_spills(&self, stop: &CancellationToken) -> Result<()> {
        let storage = self.storage.get().ok_or_else(|| {
            GatewayError::new(
                ErrorKind::Unavailable,
                "spill retention storage is not bound",
            )
        })?;
        let storage = storage.clone();
        let sweep = crate::platform::default_executor::run(stop, move |active| async move {
            storage.sweep_spills(&active).await
        })
        .await?;
        if sweep.expired != 0 || sweep.evicted != 0 {
            tracing::info!(
                expired = sweep.expired,
                evicted = sweep.evicted,
                kept_bytes = sweep.kept_bytes,
                "spill retention removed files"
            );
        }
        Ok(())
    }

    pub(super) async fn reclaim(&self, stop: &CancellationToken) -> Result<()> {
        let database = self.database.clone();
        crate::platform::default_executor::run(stop, move |active| async move {
            reclaim_main(database.as_ref(), &active).await
        })
        .await
        .inspect_err(|error| {
            if !(stop.is_cancelled() && error.kind == ErrorKind::Cancelled) {
                let signal = if super::sqlite_busy(error)
                    || error.detail == "wing.db truncate deferred: WAL checkpoint busy"
                {
                    ErrorSignal::DatabaseBusy
                } else {
                    ErrorSignal::DatabaseReclaimFailed
                };
                self.ops.metrics.error(signal);
            }
        })
    }

    async fn reap_terminals(&self, stop: &CancellationToken) {
        if let Some(terminals) = self.terminals.get() {
            periodic(
                &self.ops.metrics,
                stop,
                "terminal-reap",
                TERMINAL_INTERVAL,
                TERMINAL_INTERVAL,
                || terminals.reap(TERMINAL_IDLE, stop),
            )
            .await;
        }
    }

    /// The composition root calls this after new session work has stopped and before storage closes.
    pub async fn flush_session_usage(&self, cancel: &CancellationToken) -> Result<()> {
        self.sessions.flush_usage(cancel).await
    }

    async fn backfill_catalog(&self, stop: &CancellationToken) -> Result<usize> {
        let ops = self.ops.clone();
        let storage = self.storage.get().cloned();
        let stores = self.stores.clone();
        crate::platform::default_executor::run(stop, move |active| async move {
            if let Some(storage) = storage {
                return ops
                    .catalog
                    .backfill_from(
                        Some(storage.as_ref()),
                        &[storage.file.clone(), storage.memory.clone()],
                        &active,
                    )
                    .await;
            }
            ops.catalog.backfill(&stores, &active).await
        })
        .await
    }

    async fn advance_rollup(&self, cancel: &CancellationToken) -> Result<()> {
        self.ops.rollup.rebuild(cancel).await.inspect_err(|_| {
            if !cancel.is_cancelled() {
                self.ops.metrics.error(ErrorSignal::UsageRollupFailed);
            }
        })
    }
}

impl Maintenance {
    async fn maintain(&self, stop: CancellationToken) -> Result<()> {
        if self.running.swap(true, Ordering::AcqRel) {
            return Err(GatewayError::new(
                ErrorKind::Conflict,
                "session maintenance already running",
            ));
        }
        struct Running<'a>(&'a AtomicBool);
        impl Drop for Running<'_> {
            fn drop(&mut self) {
                self.0.store(false, Ordering::Release);
            }
        }
        let _running = Running(&self.running);
        let metrics = &self.ops.metrics;
        tokio::join!(
            periodic_job(
                metrics,
                &stop,
                "session-eviction",
                self.eviction_interval,
                self.eviction_interval,
                || self.sessions.evict_idle(&stop),
            ),
            periodic_job(
                metrics,
                &stop,
                "session-archive",
                self.archive_start,
                self.archive_interval,
                || self.sessions.archive_stale(&stop),
            ),
            self.run_shared_callbacks(&stop),
            self.reap_terminals(&stop),
            heartbeat(metrics, &stop),
        );
        Ok(())
    }

    async fn run_shared_callbacks(&self, stop: &CancellationToken) {
        let now = Instant::now();
        let mut jobs = [
            SharedJob::new(SharedCallback::Catalog, now, Duration::ZERO, DAY),
            SharedJob::new(
                SharedCallback::Compress,
                now,
                Duration::from_secs(30),
                Duration::from_secs(60),
            ),
            SharedJob::new(SharedCallback::Reclaim, now, RECLAIM_START, DAY),
            SharedJob::new(SharedCallback::Spills, now, Duration::ZERO, SPILL_INTERVAL),
            SharedJob::new(SharedCallback::Rollup, now, Duration::from_secs(15), DAY),
        ];
        loop {
            let next = jobs.iter().map(|job| job.next).min().unwrap();
            let requested = tokio::select! {
                biased;
                () = stop.cancelled() => return,
                () = self.ops.rollup.requested.notified() => true,
                () = sleep_until(next.max(Instant::now() + MIN_TICK)) => false,
            };
            let due_at = Instant::now();
            // The Python scheduler snapshots due jobs and awaits them in registration order.
            for job in &mut jobs {
                if stop.is_cancelled() {
                    return;
                }
                if job.next > due_at && !(requested && job.callback == SharedCallback::Rollup) {
                    continue;
                }
                let began = Instant::now();
                let outcome = match job.callback {
                    SharedCallback::Catalog => self.backfill_catalog(stop).await.map(|_| ()),
                    SharedCallback::Compress => {
                        let sessions = self.sessions.clone();
                        crate::platform::default_executor::run(stop, move |active| async move {
                            sessions.compress_archived(&active).await
                        })
                        .await
                        .map(|_| ())
                    }
                    SharedCallback::Reclaim => self.reclaim(stop).await,
                    SharedCallback::Spills => self.sweep_spills(stop).await,
                    SharedCallback::Rollup => self.advance_rollup(stop).await,
                };
                let succeeded = outcome.is_ok();
                if !report_job(&self.ops.metrics, stop, job.callback.name(), began, outcome) {
                    return;
                }
                job.next = due_at + job.interval;
                if job.callback == SharedCallback::Catalog
                    && !succeeded
                    && job.failed_attempts < CATALOG_RETRIES
                {
                    job.next = Instant::now() + Duration::from_secs(1 << job.failed_attempts);
                    job.failed_attempts += 1;
                }
            }
        }
    }
}

#[async_trait]
impl BackgroundService for Maintenance {
    async fn run(&self, stop: CancellationToken) -> Result<()> {
        self.maintain(stop).await
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SharedCallback {
    Catalog,
    Compress,
    Reclaim,
    Spills,
    Rollup,
}

impl SharedCallback {
    fn name(self) -> &'static str {
        match self {
            Self::Catalog => "session-catalog",
            Self::Compress => "archive-compress",
            Self::Reclaim => "db-reclaim",
            Self::Spills => "spill-retention",
            Self::Rollup => "usage-rollup",
        }
    }
}

struct SharedJob {
    callback: SharedCallback,
    next: Instant,
    interval: Duration,
    failed_attempts: u32,
}

impl SharedJob {
    fn new(callback: SharedCallback, now: Instant, initial: Duration, interval: Duration) -> Self {
        Self {
            callback,
            next: now + initial,
            interval,
            failed_attempts: 0,
        }
    }
}

pub(super) async fn periodic<T, F: Future<Output = Result<T>>>(
    metrics: &Metrics,
    stop: &CancellationToken,
    name: &'static str,
    initial: Duration,
    interval: Duration,
    run: impl Fn() -> F,
) {
    periodic_job(
        metrics,
        stop,
        name,
        initial.as_secs_f64(),
        interval.as_secs_f64(),
        run,
    )
    .await;
}

async fn periodic_job<T, F: Future<Output = Result<T>>>(
    metrics: &Metrics,
    stop: &CancellationToken,
    name: &'static str,
    initial: f64,
    interval: f64,
    run: impl Fn() -> F,
) {
    let minimum = MIN_TICK.as_secs_f64();
    let mut scheduled = Instant::now();
    let mut delay = initial.max(minimum);
    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => return,
            _ = wait_delay(scheduled, delay) => {},
        }
        let began = Instant::now();
        if !report_job(metrics, stop, name, began, run().await) {
            return;
        }
        scheduled = Instant::now();
        delay = (interval - scheduled.duration_since(began).as_secs_f64()).max(minimum);
    }
}

fn report_job<T>(
    metrics: &Metrics,
    stop: &CancellationToken,
    name: &'static str,
    began: Instant,
    outcome: Result<T>,
) -> bool {
    let elapsed = began.elapsed();
    match outcome {
        Ok(_) => metrics.job_finished(name, elapsed, true),
        Err(error) if stop.is_cancelled() && error.kind == ErrorKind::Cancelled => return false,
        Err(error) => {
            metrics.job_finished(name, elapsed, false);
            tracing::warn!(job = name, ?error, "background job failed");
        }
    }
    true
}

async fn wait_delay(began: Instant, seconds: f64) {
    // Long legal delays can exceed the platform's timer range. Each chunk remains cancellable.
    let mut left = seconds - began.elapsed().as_secs_f64();
    while left > 0. {
        tokio::time::sleep(Duration::from_secs_f64(left.min(DAY.as_secs_f64()))).await;
        left = seconds - began.elapsed().as_secs_f64();
    }
}

async fn heartbeat(metrics: &Metrics, stop: &CancellationToken) {
    let mut next = Instant::now() + SECOND;
    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => return,
            _ = sleep_until(next) => {},
        }
        let delay = Instant::now().saturating_duration_since(next);
        metrics.heartbeat(delay);
        next += Duration::from_secs(delay.as_secs() + 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::ops::tests::config;

    #[tokio::test]
    async fn huge_first_delay_stays_pending_until_cancelled() {
        let metrics = Metrics::new(config(true));
        let stop = CancellationToken::new();
        let work = periodic_job(&metrics, &stop, "archive", 1e30, 1e30, || async {
            panic!("the archive delay has not elapsed");
            #[allow(unreachable_code)]
            Ok(())
        });
        tokio::pin!(work);
        assert!(
            tokio::time::timeout(Duration::from_millis(30), work.as_mut())
                .await
                .is_err()
        );
        stop.cancel();
        tokio::time::timeout(SECOND, work).await.unwrap();
    }
}
