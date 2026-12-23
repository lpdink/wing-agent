use std::{path::PathBuf, sync::Arc};

use super::{Document, Result};

#[derive(Clone, Debug)]
pub struct Paths {
    pub core: PathBuf,
    pub sessions: PathBuf,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ProviderProtocol {
    OpenAi,
    Anthropic,
}

pub struct ProviderConfig {
    pub name: String,
    pub protocol: ProviderProtocol,
    pub base_url: String,
    pub api_key: String,
    /// Remaining validated and defaulted fields of BASE ProviderConfig.
    pub options: Document,
}

#[derive(Clone, Debug)]
pub struct ModelBinding {
    pub model_id: Option<String>,
    pub model_name: String,
    pub provider_name: String,
    pub display_name: Option<String>,
    pub vision: bool,
    pub context_window_tokens: usize,
    pub keep_recent_tokens: usize,
}

#[derive(Clone, Debug, Default)]
pub struct AgentOverrides {
    pub model_id: Option<String>,
    pub system_prompt: Option<String>,
    pub append_system_prompt: Option<String>,
    pub tools: Option<Vec<String>>,
    pub max_turns: Option<i64>,
    pub effort: Option<String>,
    pub yolo: Option<bool>,
}

pub struct AgentTemplate {
    pub name: String,
    pub model: ModelBinding,
    pub system_prompt: String,
    pub tool_refs: Vec<String>,
    pub skill_patterns: Vec<String>,
    pub rule_patterns: Vec<String>,
    pub max_turns: Option<i64>,
    pub yolo: Option<bool>,
}

pub trait ConfigSnapshot: Send + Sync {
    fn model(&self, id: &str) -> Result<ModelBinding>;
    fn provider(&self, name: &str) -> Result<Arc<ProviderConfig>>;
    fn template(&self, name: Option<&str>) -> Result<AgentTemplate>;
    fn expand_prompt(&self, name: &str, arguments: &str) -> Option<String>;
    /// Validated effective configuration for domain-specific policies. May contain secrets.
    fn effective(&self) -> &Document;
}

pub trait ConfigSource: Send + Sync {
    /// Returns one immutable generation. New reads after reload obtain the new generation.
    fn snapshot(&self) -> Result<Arc<dyn ConfigSnapshot>>;
}
