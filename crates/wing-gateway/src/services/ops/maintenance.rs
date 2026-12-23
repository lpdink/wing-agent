use std::{
    future::Future,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use tokio::time::{Instant, sleep_until};

use crate::boundary::{
    BackgroundService, CancellationToken, ErrorKind, GatewayError, Result,
    services::{ServiceDependencies, SessionMaintenance},
    storage::{HistorySource, SessionStore},
};

use super::{ErrorSignal, Metrics, Ops, cancelled};

const DAY: Duration = Duration::from_secs(86_400);
const SECOND: Duration = Duration::from_secs(1);

pub struct Maintenance {
    ops: Arc<Ops>,
    sessions: Arc<dyn SessionMaintenance>,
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

#[async_trait]
impl BackgroundService for Maintenance {
    async fn run(&self, stop: CancellationToken) -> Result<()> {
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
            periodic(
                metrics,
                &stop,
                "usage-rollup",
                Duration::from_secs(15),
                DAY,
                || self.advance_rollup(&stop)
            ),
            heartbeat(metrics, &stop),
        );
        Ok(())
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
    let mut next = Instant::now() + initial;
    loop {
        tokio::select! {
            biased;
            _ = stop.cancelled() => return,
            _ = sleep_until(next) => {},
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
        next = began
            .checked_add(interval)
            .unwrap_or_else(Instant::now)
            .max(Instant::now());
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
