use std::{
    future::Future,
    sync::{
        Arc, OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use tokio::{
    sync::Notify,
    time::{Instant, sleep_until},
};

use crate::boundary::{
    BackgroundService, CancellationToken, ErrorKind, GatewayError, Result,
    services::{ServiceDependencies, SessionMaintenance},
    storage::{Database, SessionStore},
};

use crate::storage::{Storage, database::reclaim_main};

use super::{ErrorSignal, Metrics, Ops, cancelled};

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
        let ops = self.ops.clone();
        crate::platform::default_executor::run(cancel, move |active| async move {
            loop {
                cancelled(&active)?;
                match ops.rollup.advance(16, &active).await {
                    Ok(true) => return Ok(()),
                    Ok(false) => tokio::task::yield_now().await,
                    Err(error) => {
                        if !active.is_cancelled() {
                            ops.metrics.error(ErrorSignal::UsageRollupFailed);
                        }
                        return Err(error);
                    }
                }
            }
        })
        .await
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
                FollowUp::Regular,
            ),
            periodic_job(
                metrics,
                &stop,
                "session-archive",
                self.archive_start,
                self.archive_interval,
                || self.sessions.archive_stale(&stop),
                FollowUp::Regular,
            ),
            periodic(
                metrics,
                &stop,
                "archive-compress",
                Duration::from_secs(30),
                Duration::from_secs(60),
                || {
                    let sessions = self.sessions.clone();
                    crate::platform::default_executor::run(&stop, move |active| async move {
                        sessions.compress_archived(&active).await
                    })
                }
            ),
            periodic_job(
                metrics,
                &stop,
                "session-catalog",
                0.,
                DAY.as_secs_f64(),
                || self.backfill_catalog(&stop),
                FollowUp::CatalogRetry,
            ),
            periodic_job(
                metrics,
                &stop,
                "usage-rollup",
                15.,
                DAY.as_secs_f64(),
                || self.advance_rollup(&stop),
                FollowUp::Requested(&self.ops.rollup.requested),
            ),
            periodic(metrics, &stop, "db-reclaim", RECLAIM_START, DAY, || {
                self.reclaim(&stop)
            }),
            periodic(
                metrics,
                &stop,
                "spill-retention",
                Duration::ZERO,
                SPILL_INTERVAL,
                || { self.sweep_spills(&stop) }
            ),
            self.reap_terminals(&stop),
            heartbeat(metrics, &stop),
        );
        Ok(())
    }
}

#[async_trait]
impl BackgroundService for Maintenance {
    async fn run(&self, stop: CancellationToken) -> Result<()> {
        self.maintain(stop).await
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
        FollowUp::Regular,
    )
    .await;
}

enum FollowUp<'a> {
    Regular,
    Requested(&'a Notify),
    CatalogRetry,
}

async fn periodic_job<T, F: Future<Output = Result<T>>>(
    metrics: &Metrics,
    stop: &CancellationToken,
    name: &'static str,
    initial: f64,
    interval: f64,
    run: impl Fn() -> F,
    follow_up: FollowUp<'_>,
) {
    let minimum = MIN_TICK.as_secs_f64();
    let mut scheduled = Instant::now();
    let mut delay = initial.max(minimum);
    let mut failed_attempts = 0;
    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => return,
            _ = wait_delay(scheduled, delay) => {},
            _ = async {
                if let FollowUp::Requested(request) = follow_up {
                    request.notified().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {},
        }
        let began = Instant::now();
        let outcome = run().await;
        let elapsed = began.elapsed();
        let succeeded = outcome.is_ok();
        match outcome {
            Ok(_) => metrics.job_finished(name, elapsed, true),
            Err(error) if stop.is_cancelled() && error.kind == ErrorKind::Cancelled => return,
            Err(error) => {
                metrics.job_finished(name, elapsed, false);
                tracing::warn!(job = name, ?error, "background job failed");
            }
        }
        scheduled = Instant::now();
        if !succeeded
            && matches!(follow_up, FollowUp::CatalogRetry)
            && failed_attempts < CATALOG_RETRIES
        {
            delay = f64::from(1_u32 << failed_attempts);
            failed_attempts += 1;
        } else {
            failed_attempts = 0;
            delay = (interval - scheduled.duration_since(began).as_secs_f64()).max(minimum);
        }
    }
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
        let work = periodic_job(
            &metrics,
            &stop,
            "archive",
            1e30,
            1e30,
            || async {
                panic!("the archive delay has not elapsed");
                #[allow(unreachable_code)]
                Ok(())
            },
            FollowUp::Regular,
        );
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
