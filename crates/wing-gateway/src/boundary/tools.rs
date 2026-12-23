use std::{path::PathBuf, sync::Arc, time::Duration};

use async_trait::async_trait;

use super::{
    CancellationToken, Document, Result,
    config::ModelBinding,
    message::RequestContext,
    model::{ToolCall, ToolDefinition},
    services::MemoryAccess,
    storage::{MediaRef, SessionFiles},
};

pub struct Ask {
    pub tool_call_id: String,
    pub questions: Vec<Document>,
    pub timeout: Duration,
}

#[async_trait]
pub trait ToolFeedback: Send + Sync {
    /// Registers a waiter before publishing Ask and removes it on settlement or cancellation.
    async fn ask(&self, request: Ask, cancel: &CancellationToken) -> Result<String>;
    fn interruption_hint(&self, tool_call_id: &str, hint: String);
}

pub struct ToolRequest {
    pub context: RequestContext,
    pub definition: ToolDefinition,
    pub call: ToolCall,
    pub workspace: Option<PathBuf>,
    pub model: ModelBinding,
    pub yolo: bool,
    pub files: Option<Arc<dyn SessionFiles>>,
    pub memory: Option<Arc<dyn MemoryAccess>>,
    pub feedback: Arc<dyn ToolFeedback>,
}

pub struct ToolOutput {
    pub content: String,
    pub media: Vec<MediaRef>,
    pub success: bool,
}

#[async_trait]
pub trait ToolExecutor: Send + Sync {
    fn resolve(&self, reference: &str) -> Result<ToolDefinition>;
    async fn execute(&self, request: ToolRequest, cancel: CancellationToken) -> Result<ToolOutput>;
}

pub struct RemoteCall {
    pub call_id: String,
    pub name: String,
    pub arguments: Document,
}

pub struct RemoteResult {
    pub call_id: String,
    pub result: String,
    pub is_error: bool,
}

pub trait ToolHostWriter: Send + Sync {
    fn try_send(&self, call: RemoteCall) -> Result<()>;
}

pub trait ToolHosts: Send + Sync {
    fn attach(&self, client_id: &str, writer: Arc<dyn ToolHostWriter>) -> Result<()>;
    fn complete(&self, client_id: &str, result: RemoteResult) -> Result<()>;
    fn detach(&self, client_id: &str, reason: &str);
}
