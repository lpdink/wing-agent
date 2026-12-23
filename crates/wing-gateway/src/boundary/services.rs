use std::sync::Arc;

use async_trait::async_trait;

use super::{
    CancellationToken, Document, Result, ResultStream,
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
    /// Live Ask/TurnResult feed independent of WS subscriptions; no historical replay.
    async fn observe(&self, cancel: CancellationToken) -> Result<ResultStream<Event>>;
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
