use std::sync::Arc;

use super::{Document, storage::MediaRef};

#[derive(Clone, Debug)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Document,
    pub arguments_error: Option<String>,
}

#[derive(Clone, Debug)]
pub enum ContentBlock {
    Text(String),
    Thinking {
        text: String,
        signature: Option<String>,
        redacted: bool,
    },
    ToolUse(ToolCall),
}

#[derive(Clone, Debug)]
pub enum ModelContent {
    System(String),
    User {
        text: String,
        media: Vec<MediaRef>,
        origin_session_id: Option<String>,
    },
    Assistant(Vec<ContentBlock>),
    Tool {
        tool_call_id: String,
        text: String,
        media: Vec<MediaRef>,
    },
}

#[derive(Clone, Debug)]
pub struct ModelMessage {
    pub uuid: Option<String>,
    pub content: ModelContent,
}

#[derive(Clone, Debug)]
pub struct CacheSource {
    pub path: String,
    pub mtime: Option<String>,
    pub size: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct CachePart {
    pub label: String,
    pub sha: String,
    pub chars: usize,
    pub source: Option<CacheSource>,
}

#[derive(Clone)]
pub struct RequestSnapshot {
    pub messages: Arc<[ModelMessage]>,
    pub tools: Arc<[ToolDefinition]>,
    pub cache_parts: Arc<[CachePart]>,
}

#[derive(Clone, Debug)]
pub struct ToolDefinition {
    pub name: String,
    pub namespace: String,
    pub llm_name: Option<String>,
    pub description: String,
    /// BASE ToolParam documents, in declaration order.
    pub params: Vec<Document>,
    pub strict_args: bool,
}

impl ToolDefinition {
    pub fn effective_llm_name(&self) -> &str {
        self.llm_name.as_deref().unwrap_or(&self.name)
    }
}
