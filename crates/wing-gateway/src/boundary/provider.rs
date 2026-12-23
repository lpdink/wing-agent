use std::sync::Arc;

use async_trait::async_trait;

use super::{
    CancellationToken, Document, Result, ResultStream,
    config::ModelBinding,
    model::{CachePart, ContentBlock, ModelMessage, RequestSnapshot},
    storage::MediaReader,
};

pub struct ModelRequest {
    pub snapshot: RequestSnapshot,
    pub tail: Option<ModelMessage>,
    pub model: ModelBinding,
    pub session_id: Option<String>,
    pub media: Option<Arc<dyn MediaReader>>,
    pub thinking: Option<bool>,
    pub reasoning_effort: Option<String>,
    pub stream: bool,
    pub cache_probe: bool,
}

#[derive(Clone, Debug, Default)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cached_tokens: u64,
    pub first_chunk_rt_ms: f64,
    pub tokens_per_sec: f64,
    pub model: String,
    pub request_id: String,
    pub stop_reason: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ToolDelta {
    pub id: String,
    pub name: String,
    pub args_fragment: String,
    pub is_final: bool,
}

#[derive(Default)]
pub struct StreamSnapshot {
    pub attempt: Option<u32>,
    pub blocks: Vec<ContentBlock>,
    pub pending_tools: Vec<ToolDelta>,
    pub unfinished_tool_calls: usize,
}

pub enum ModelFrame {
    AttemptStarted(u32),
    Text(String),
    Reasoning(String),
    ToolDelta(ToolDelta),
    Usage(Usage),
    Completed {
        blocks: Vec<ContentBlock>,
        usage: Usage,
        tool_attempted: bool,
        cache_parts: Vec<CachePart>,
    },
}

pub trait ModelProgress: Send + Sync {
    fn snapshot(&self) -> StreamSnapshot;
}

pub struct ModelCall {
    pub frames: ResultStream<ModelFrame>,
    pub progress: Arc<dyn ModelProgress>,
}

#[async_trait]
pub trait ModelProvider: Send + Sync {
    async fn generate(&self, request: ModelRequest, cancel: CancellationToken)
    -> Result<ModelCall>;

    /// Associates the real outer request ID with this call's observations.
    async fn generate_for_request(
        &self,
        request: ModelRequest,
        _request_id: Option<&str>,
        cancel: CancellationToken,
    ) -> Result<ModelCall> {
        self.generate(request, cancel).await
    }
}

pub struct CacheObservation {
    pub session_id: String,
    pub parts: Vec<CachePart>,
    pub purpose: String,
    pub model: String,
    pub provider: String,
    pub prompt_tokens: u64,
    pub cached_tokens: u64,
    pub advance_head: bool,
}

#[async_trait]
pub trait CacheLedger: Send + Sync {
    async fn record(
        &self,
        observation: CacheObservation,
        cancel: &CancellationToken,
    ) -> Result<Option<Document>>;
    async fn report(
        &self,
        session_id: &str,
        limit: usize,
        cancel: &CancellationToken,
    ) -> Result<Document>;
    async fn clear(&self, session_id: &str, cancel: &CancellationToken) -> Result<()>;
}
