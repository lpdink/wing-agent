use std::{path::PathBuf, sync::Arc, time::Duration};

use async_trait::async_trait;
use tokio::{sync::oneshot, time::Instant};

use super::{
    CancellationToken, Document, ErrorKind, GatewayError, Result,
    config::ModelBinding,
    json::OwnedDocument,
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

pub enum ToolEvent {
    Fact { kind: String, fields: Document },
    Notice { kind: String, fields: Document },
}

#[async_trait]
pub trait ToolEvents: Send + Sync {
    /// Publishes through the active Agent using the invocation's request and tool call IDs.
    /// Facts acknowledge history commit before publication. Notices are live-only.
    async fn emit(&self, event: ToolEvent) -> Result<()>;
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
    pub events: Arc<dyn ToolEvents>,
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
    pub arguments: OwnedDocument,
}

pub struct RemoteResult {
    pub call_id: String,
    pub result: String,
    pub is_error: bool,
}

pub struct RemoteWrite {
    pub call: RemoteCall,
    pub deadline: Instant,
    pub cancel: CancellationToken,
}

impl RemoteWrite {
    pub fn check_active(&self) -> Result<()> {
        if self.cancel.is_cancelled() {
            return Err(GatewayError::new(
                ErrorKind::Cancelled,
                "remote tool call cancelled",
            ));
        }
        if Instant::now() >= self.deadline {
            return Err(GatewayError::new(
                ErrorKind::TimedOut,
                "remote tool call timed out",
            ));
        }
        Ok(())
    }
}

pub trait ToolHostWriter: Send + Sync {
    /// Queues a call for the connection writer. The receiver reports the socket write or its failure.
    fn try_send(&self, write: RemoteWrite) -> Result<oneshot::Receiver<Result<()>>>;
}

pub trait ToolHosts: Send + Sync {
    fn attach(&self, client_id: &str, writer: Arc<dyn ToolHostWriter>) -> Result<()>;
    fn complete(&self, client_id: &str, result: RemoteResult) -> Result<()>;
    fn detach(&self, client_id: &str, reason: &str);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_write_rechecks_deadline_and_cancellation_after_queueing() {
        let mut write = RemoteWrite {
            call: RemoteCall {
                call_id: "call".into(),
                name: "Read".into(),
                arguments: OwnedDocument::default(),
            },
            deadline: Instant::now() + Duration::from_secs(60),
            cancel: CancellationToken::new(),
        };
        assert!(write.check_active().is_ok());
        write.deadline = Instant::now();
        assert_eq!(write.check_active().unwrap_err().kind, ErrorKind::TimedOut);
        write.deadline = Instant::now() + Duration::from_secs(60);
        write.cancel.cancel();
        assert_eq!(write.check_active().unwrap_err().kind, ErrorKind::Cancelled);
    }
}
