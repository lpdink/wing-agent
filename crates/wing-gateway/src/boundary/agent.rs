use std::{path::PathBuf, sync::Arc};

use async_trait::async_trait;

use super::{
    CancellationToken, Document, Result,
    config::{ConfigSource, ModelBinding},
    event::EventSink,
    message::{InboundMessage, RequestContext},
    model::RequestSnapshot,
    provider::{CacheLedger, ModelProvider, StreamSnapshot},
    services::MemoryAccess,
    storage::{HistoryLog, SessionFiles, SpillStore},
    tools::ToolExecutor,
};

pub struct AgentDependencies {
    pub config: Arc<dyn ConfigSource>,
    pub provider: Arc<dyn ModelProvider>,
    pub tools: Arc<dyn ToolExecutor>,
    pub cache: Arc<dyn CacheLedger>,
    pub spills: Arc<dyn SpillStore>,
}

#[derive(Clone)]
pub struct AgentSettings {
    pub model: ModelBinding,
    pub workspace: Option<PathBuf>,
    pub system_prompt: String,
    pub append_system_prompt: Option<String>,
    pub tool_refs: Vec<String>,
    pub skill_patterns: Vec<String>,
    pub rule_patterns: Vec<String>,
    pub max_turns: Option<i64>,
    pub yolo: bool,
    pub thinking: Option<bool>,
    pub reasoning_effort: Option<String>,
}

pub struct AgentSession {
    pub session_id: String,
    pub settings: AgentSettings,
    pub history: Arc<dyn HistoryLog>,
    pub files: Arc<dyn SessionFiles>,
    pub events: Arc<dyn EventSink>,
    pub memory: Option<Arc<dyn MemoryAccess>>,
}

pub struct TurnInput {
    pub context: RequestContext,
    pub messages: Vec<InboundMessage>,
}

pub struct FeedbackAnswer {
    pub context: RequestContext,
    pub tool_call_id: String,
    pub content: String,
    pub origin_session_id: Option<String>,
}

#[async_trait]
pub trait AgentControl: Send + Sync {
    async fn answer(&self, answer: FeedbackAnswer, cancel: &CancellationToken) -> Result<()>;
    fn live_snapshot(&self) -> StreamSnapshot;
    fn request_snapshot(&self) -> Result<AgentRequestSnapshot>;
}

pub enum TurnOutcome {
    /// Prepares the BASE turn_result payload. Session ownership finalizes metadata and publication.
    Settled(Document),
    Interrupted,
}

#[async_trait]
pub trait Agent: Send {
    fn control(&self) -> Arc<dyn AgentControl>;
    async fn configure(
        &mut self,
        settings: AgentSettings,
        cancel: &CancellationToken,
    ) -> Result<()>;
    async fn run_turn(
        &mut self,
        input: TurnInput,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome>;
    async fn compact(
        &mut self,
        context: RequestContext,
        instruction: Option<String>,
        cancel: CancellationToken,
    ) -> Result<Document>;
    /// Joins any remaining work before session ownership is released.
    async fn close(self: Box<Self>) -> Result<()>;
}

pub struct AgentRequestSnapshot {
    pub prefix: RequestSnapshot,
    pub model: ModelBinding,
    pub thinking: Option<bool>,
    pub reasoning_effort: Option<String>,
}

pub struct AsideRequest {
    pub context: RequestContext,
    pub question: String,
    pub purpose: Option<String>,
    pub snapshot: AgentRequestSnapshot,
    pub files: Arc<dyn SessionFiles>,
    pub events: Arc<dyn EventSink>,
}

#[async_trait]
pub trait AgentFactory: Send + Sync {
    async fn aside(&self, request: AsideRequest, cancel: CancellationToken) -> Result<Document>;

    async fn open(
        &self,
        session: AgentSession,
        cancel: &CancellationToken,
    ) -> Result<Box<dyn Agent>>;
}
