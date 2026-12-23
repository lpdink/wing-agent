//! Incremental memory consolidation for loaded file sessions.

mod generation;
mod metrics;
mod schedule;

pub use metrics::DreamMetrics;
pub use schedule::{DreamInterrupt, DreamSession, DreamTransition};

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use serde_json::Value;
use tokio::{
    sync::{Semaphore, mpsc, watch},
    task::JoinSet,
};

use crate::boundary::{
    BackgroundService, CancellationToken, ErrorKind, GatewayError, Result,
    agent::AgentRequestSnapshot,
    config::ConfigSource,
    event::EventSink,
    provider::{CacheLedger, ModelProvider},
    storage::SessionFiles,
};

use tokio_util::task::TaskTracker;

use super::memory::DreamMemory;
use schedule::Job;

const CAPACITY: usize = 256;
const GENERATION_TIMEOUT: Duration = Duration::from_secs(120);
const WRITE_OBSERVE: Duration = Duration::from_secs(30);
const CACHE_CAPACITY: usize = 8;

/// Consistent, immutable request and origin read from the same live agent generation.
pub struct DreamSnapshot {
    pub request: AgentRequestSnapshot,
    pub files: Arc<dyn SessionFiles>,
    pub message_uuid: Option<String>,
    pub workspace: Option<String>,
    pub stream: bool,
    pub cache_probe: bool,
}

pub struct DreamService {
    idle: Option<Duration>,
    admit: Arc<Semaphore>,
    send: mpsc::Sender<Job>,
    receive: Mutex<Option<mpsc::Receiver<Job>>>,
    started: CancellationToken,
    stop: CancellationToken,
    execution: Arc<Execution>,
}

struct Execution {
    memory: DreamMemory,
    provider: Arc<dyn ModelProvider>,
    ledger: Arc<dyn CacheLedger>,
    generation_timeout: Duration,
    write_observe: Duration,
    slot: Semaphore,
    blocked: watch::Sender<Option<QueueBlock>>,
    cache_slots: Arc<Semaphore>,
    cache_jobs: TaskTracker,
    metrics: metrics::Counters,
}

#[derive(Clone, Copy, PartialEq)]
enum QueueBlock {
    Provider,
    Memory,
}

impl DreamService {
    /// Reads restart-scoped configuration and creates handles without starting tasks.
    pub fn new(
        config: &dyn ConfigSource,
        memory: DreamMemory,
        provider: Arc<dyn ModelProvider>,
        ledger: Arc<dyn CacheLedger>,
    ) -> Result<Arc<Self>> {
        let snapshot = config.snapshot()?;
        let idle = snapshot
            .effective()
            .get("memory")
            .and_then(|memory| memory.get("dream_idle_seconds"));
        let idle = match idle {
            None | Some(Value::Null) => None,
            Some(value) => {
                let seconds = value
                    .as_f64()
                    .filter(|seconds| *seconds > 0.0)
                    .ok_or_else(|| {
                        GatewayError::new(
                            ErrorKind::InvalidInput,
                            "invalid memory.dream_idle_seconds",
                        )
                    })?;
                // Values beyond the clock's range remain enabled with an unreachable deadline.
                Some(Duration::try_from_secs_f64(seconds).unwrap_or(Duration::MAX))
            }
        };
        let (send, receive) = mpsc::channel(CAPACITY);
        Ok(Arc::new(Self {
            idle,
            admit: Arc::new(Semaphore::new(CAPACITY)),
            send,
            receive: Mutex::new(Some(receive)),
            started: CancellationToken::new(),
            stop: CancellationToken::new(),
            execution: Arc::new(Execution {
                memory,
                provider,
                ledger,
                generation_timeout: GENERATION_TIMEOUT,
                write_observe: WRITE_OBSERVE,
                slot: Semaphore::new(1),
                blocked: watch::Sender::new(None),
                cache_slots: Arc::new(Semaphore::new(CACHE_CAPACITY)),
                cache_jobs: TaskTracker::new(),
                metrics: metrics::Counters::default(),
            }),
        }))
    }

    pub(in crate::services) fn enabled(&self) -> bool {
        self.idle.is_some()
    }

    /// Binds one loaded file-agent generation. The snapshot reader must be synchronous and cheap.
    pub fn session(
        self: &Arc<Self>,
        session_id: String,
        file_backed: bool,
        events: Arc<dyn EventSink>,
        snapshot: impl Fn() -> Result<DreamSnapshot> + Send + Sync + 'static,
    ) -> Option<DreamSession> {
        let idle = self
            .idle
            .filter(|_| file_backed && !self.stop.is_cancelled())?;
        Some(DreamSession::new(self, idle, session_id, events, snapshot))
    }

    pub(in crate::services) fn check_running(&self) -> Result<()> {
        if self.started.is_cancelled() && !self.stop.is_cancelled() {
            return Ok(());
        }
        Err(GatewayError::new(
            ErrorKind::Unavailable,
            "Dream worker stopped",
        ))
    }

    pub async fn wait_started(&self, cancel: &CancellationToken) -> Result<()> {
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(GatewayError::new(ErrorKind::Cancelled, "Dream startup cancelled")),
            () = self.stop.cancelled() => Err(GatewayError::new(ErrorKind::Unavailable, "Dream worker stopped")),
            () = self.started.cancelled() => Ok(()),
        }
    }

    pub fn metrics(&self) -> DreamMetrics {
        self.execution.metrics.snapshot()
    }
}

impl DreamService {
    async fn drive(&self, stop: CancellationToken) -> Result<()> {
        let mut receive = self
            .receive
            .lock()
            .expect("Dream receiver lock")
            .take()
            .ok_or_else(|| {
                GatewayError::new(ErrorKind::Conflict, "Dream worker already started")
            })?;
        let mut jobs = JoinSet::new();
        self.started.cancel();
        let mut failure = None;
        loop {
            tokio::select! {
                biased;
                () = stop.cancelled() => break,
                Some(settled) = jobs.join_next() => {
                    if let Err(error) = settled {
                        failure = Some(error);
                        break;
                    }
                }
                Some(job) = receive.recv() => {
                    let execution = self.execution.clone();
                    jobs.spawn(job.run(execution));
                }
            }
        }
        self.stop.cancel();
        drop(receive);
        while let Some(settled) = jobs.join_next().await {
            if let Err(error) = settled {
                failure.get_or_insert(error);
            }
        }
        self.execution.cache_jobs.close();
        self.execution.cache_jobs.wait().await;
        if let Some(error) = failure {
            tracing::error!(%error, "Dream job exited unexpectedly");
            return Err(GatewayError::new(
                ErrorKind::Internal,
                "Dream job exited unexpectedly",
            ));
        }
        Ok(())
    }
}

#[async_trait]
impl BackgroundService for DreamService {
    async fn run(&self, stop: CancellationToken) -> Result<()> {
        self.drive(stop).await
    }
}

#[cfg(test)]
mod tests;
