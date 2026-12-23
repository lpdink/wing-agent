use std::sync::Arc;

use async_trait::async_trait;

use super::{
    CancellationToken, Document, Result,
    config::ConfigSource,
    event::Event,
    provider::ModelProvider,
    storage::{Database, HistorySource},
};

#[async_trait]
pub trait MemoryAccess: Send + Sync {
    async fn write(
        &self,
        action: &str,
        options: Document,
        cancel: &CancellationToken,
    ) -> Result<serde_json::Value>;
    async fn query(&self, options: Document, cancel: &CancellationToken) -> Result<Document>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WakeSessionState {
    Missing,
    Archived,
    Live { will_run_again: bool },
}

pub struct WakeDelivery {
    pub session_id: String,
    pub content: String,
    pub request_id: String,
    pub origin_session_id: Option<String>,
}

#[async_trait]
pub trait WakeSessions: Send + Sync {
    /// Resolves existing facts without hydrating, reserving or starting a session.
    async fn state(&self, session_id: &str, cancel: &CancellationToken)
    -> Result<WakeSessionState>;
    async fn deliver(&self, wake: WakeDelivery, cancel: &CancellationToken) -> Result<()>;
}

pub enum WakeSignal {
    Ask(Event),
    TurnResult(Event),
}

#[async_trait]
pub trait WakeEvents: Send + Sync {
    /// Confirms bounded handoff of a complete live signal or reports an explicit failure.
    async fn accept(&self, signal: WakeSignal, cancel: &CancellationToken) -> Result<()>;
    /// Transfers locally pending Done intent at the receiver's admission boundary.
    async fn accept_done(
        &self,
        signal: Event,
        cancel: &CancellationToken,
        transferred: &mut (dyn FnMut() + Send),
    ) -> Result<()> {
        let result = self.accept(WakeSignal::TurnResult(signal), cancel).await;
        transferred();
        result
    }

    /// Admits an Ask only while its source queue generation remains valid.
    async fn accept_ask(
        &self,
        signal: Event,
        cancel: &CancellationToken,
        current: &(dyn Fn() -> bool + Send + Sync),
    ) -> Result<()> {
        if !current() {
            return Err(super::GatewayError::new(
                super::ErrorKind::Cancelled,
                "Ask wake handoff was revoked",
            ));
        }
        self.accept(WakeSignal::Ask(signal), cancel).await
    }

    /// Records local Ask rejection without publishing a successful Ask signal.
    fn report_rejected_ask(&self, _session_id: &str) -> Result<()> {
        Err(super::GatewayError::new(
            super::ErrorKind::Unavailable,
            "Ask loss owner is unavailable",
        ))
    }

    /// Cancels active triggers targeting or sourced from a session after archive commits.
    async fn cancel_for_session(
        &self,
        session_id: &str,
        cancel: &CancellationToken,
    ) -> Result<usize>;
}

#[async_trait]
pub trait SessionMaintenance: Send + Sync {
    async fn evict_idle(&self, cancel: &CancellationToken) -> Result<Vec<String>>;
    async fn archive_stale(&self, cancel: &CancellationToken) -> Result<Vec<String>>;
    async fn compress_archived(&self, cancel: &CancellationToken) -> Result<usize>;
    async fn flush_usage(&self, cancel: &CancellationToken) -> Result<()>;
}

pub struct ServiceDependencies {
    pub config: Arc<dyn ConfigSource>,
    pub database: Arc<dyn Database>,
    pub history: Arc<dyn HistorySource>,
    pub provider: Arc<dyn ModelProvider>,
    pub wake_sessions: Arc<dyn WakeSessions>,
    pub maintenance: Arc<dyn SessionMaintenance>,
    pub memory: Arc<dyn MemoryAccess>,
}
