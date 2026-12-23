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
    storage::{Database, HistorySource, SessionStore},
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
    history: Arc<dyn HistorySource>,
    eviction_interval: Duration,
    archive_interval: Duration,
    archive_start: Duration,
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
        let seconds = |section, field, default, permit_zero| -> Result<Duration> {
            let raw = sessions
                .and_then(|s| s.get(section))
                .and_then(|s| s.get(field));
            let duration = raw
                .map_or(Some(default), serde_json::Value::as_f64)
                .and_then(|value| Duration::try_from_secs_f64(value).ok())
                .filter(|duration| {
                    (permit_zero || !duration.is_zero())
                        && Instant::now().checked_add(*duration).is_some()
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
            history: deps.history.clone(),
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
        let sweep = storage.sweep_spills(stop).await?;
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
        reclaim_main(self.database.as_ref(), stop)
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

    async fn advance_rollup(&self, cancel: &CancellationToken) -> Result<()> {
        loop {
            cancelled(cancel)?;
            match self.ops.rollup.advance(16, cancel).await {
                Ok(true) => return Ok(()),
                Ok(false) => {
                    tokio::select! {
                        _ = cancel.cancelled() => return cancelled(cancel),
                        _ = tokio::time::sleep(Duration::from_millis(25)) => {},
                    }
                }
                Err(error) => {
                    if !cancel.is_cancelled() {
                        self.ops.metrics.error(ErrorSignal::UsageRollupFailed);
                    }
                    return Err(error);
                }
            }
        }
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
            periodic(
                metrics,
                &stop,
                "session-eviction",
                self.eviction_interval,
                self.eviction_interval,
                || self.sessions.evict_idle(&stop)
            ),
            periodic(
                metrics,
                &stop,
                "session-archive",
                self.archive_start,
                self.archive_interval,
                || self.sessions.archive_stale(&stop)
            ),
            periodic(
                metrics,
                &stop,
                "archive-compress",
                Duration::from_secs(30),
                Duration::from_secs(60),
                || self.sessions.compress_archived(&stop)
            ),
            periodic(
                metrics,
                &stop,
                "session-catalog",
                Duration::ZERO,
                DAY,
                || self
                    .ops
                    .catalog
                    .backfill(&self.stores, self.history.as_ref(), &stop)
            ),
            periodic_with_request(
                metrics,
                &stop,
                "usage-rollup",
                Duration::from_secs(15),
                DAY,
                || self.advance_rollup(&stop),
                Some(&self.ops.rollup.requested),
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
    periodic_with_request(metrics, stop, name, initial, interval, run, None).await;
}

async fn periodic_with_request<T, F: Future<Output = Result<T>>>(
    metrics: &Metrics,
    stop: &CancellationToken,
    name: &'static str,
    initial: Duration,
    interval: Duration,
    run: impl Fn() -> F,
    request: Option<&Notify>,
) {
    let mut next = Instant::now() + initial.max(MIN_TICK);
    let mut request_after = Instant::now();
    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => return,
            _ = sleep_until(next) => {},
            _ = async {
                if let Some(request) = request {
                    sleep_until(request_after).await;
                    request.notified().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {},
        }
        let began = Instant::now();
        let outcome = run().await;
        let elapsed = began.elapsed();
        match outcome {
            Ok(_) => metrics.job_finished(name, elapsed, true),
            Err(error) if stop.is_cancelled() && error.kind == ErrorKind::Cancelled => return,
            Err(error) => {
                metrics.job_finished(name, elapsed, false);
                tracing::warn!(job = name, ?error, "background job failed");
            }
        }
        request_after = Instant::now() + SECOND;
        next = began
            .checked_add(interval)
            .unwrap_or_else(Instant::now)
            .max(Instant::now() + MIN_TICK);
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
