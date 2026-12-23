use std::{collections::BTreeSet, path::PathBuf, sync::Arc};

use async_trait::async_trait;

use super::{
    CancellationToken, Result,
    agent::AgentFactory,
    config::ConfigSource,
    event::EventSubscription,
    message::InboundMessage,
    provider::CacheLedger,
    services::{MemoryAccess, WakeEvents},
    storage::{SessionFiles, SessionStore},
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SessionStatus {
    Inactive,
    Idle,
    Working,
    Waiting,
}

pub struct SessionSubscription {
    pub session_id: String,
    pub client_id: String,
    pub replay: bool,
    pub kinds: Option<BTreeSet<String>>,
}

#[async_trait]
pub trait SessionPort: Send + Sync {
    /// Confirms admission to the inbox or an active feedback waiter.
    async fn post(&self, message: InboundMessage, cancel: &CancellationToken) -> Result<()>;
    async fn interrupt(&self, session_id: &str, cancel: &CancellationToken) -> Result<()>;
    async fn subscribe(
        &self,
        request: SessionSubscription,
        cancel: CancellationToken,
    ) -> Result<EventSubscription>;
}

pub struct SessionResources {
    pub session_id: String,
    pub workspace: Option<PathBuf>,
    pub files: Arc<dyn SessionFiles>,
}

#[async_trait]
pub trait SessionAccess: Send + Sync {
    /// Finds an existing live session's resources without requiring agent hydration.
    async fn resources(
        &self,
        session_id: &str,
        cancel: &CancellationToken,
    ) -> Result<SessionResources>;
}

pub struct SessionDependencies {
    pub file_store: Arc<dyn SessionStore>,
    pub memory_store: Arc<dyn SessionStore>,
    pub config: Arc<dyn ConfigSource>,
    pub agents: Arc<dyn AgentFactory>,
    pub memory: Option<Arc<dyn MemoryAccess>>,
    pub cache: Arc<dyn CacheLedger>,
    pub wake: Arc<dyn WakeEvents>,
}
