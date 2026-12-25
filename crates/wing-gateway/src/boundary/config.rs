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
    pub(crate) extensions_from_catalog: bool,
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
    fn generation_id(&self) -> Option<u64> {
        None
    }

    fn model(&self, id: &str) -> Result<ModelBinding>;
    fn provider(&self, name: &str) -> Result<Arc<ProviderConfig>>;
    fn template(&self, name: Option<&str>) -> Result<AgentTemplate>;
    fn expand_prompt(&self, name: &str, arguments: &str) -> Option<String>;
    fn restore_recorded_model(
        &self,
        _id: Option<&str>,
        _provider: Option<&str>,
        _name: Option<&str>,
        _fallback: &ModelBinding,
    ) -> Option<ModelBinding> {
        None
    }
    /// Validated effective configuration for domain-specific policies. May contain secrets.
    fn effective(&self) -> &Document;
}

pub trait ConfigSource: Send + Sync {
    /// Returns one immutable generation. New reads after reload obtain the new generation.
    fn snapshot(&self) -> Result<Arc<dyn ConfigSnapshot>>;

    /// Checks preparation against the live generation even within a pinned request.
    fn latest_snapshot(&self) -> Result<Arc<dyn ConfigSnapshot>> {
        self.snapshot()
    }

    /// Provider defaults come from the generation that can actually accept calls.
    fn runtime_provider(&self, name: &str) -> Result<Arc<ProviderConfig>> {
        self.snapshot()?.provider(name)
    }

    fn prompt_source(&self) -> Option<&dyn PromptSource> {
        None
    }
}

/// Send admission reads the latest command file and distinguishes a missing command from an error.
#[async_trait::async_trait]
pub trait PromptSource: Send + Sync {
    async fn expand_prompt(&self, name: String, arguments: String) -> Result<Option<String>>;
}

/// Loads the rules and skills for one workspace on the configuration I/O boundary.
#[async_trait::async_trait]
pub trait ResourceSource: Send + Sync {
    type Resources: Send;

    async fn load_resources(
        self: Arc<Self>,
        workspace: Option<PathBuf>,
        skill_patterns: Vec<String>,
        rule_patterns: Vec<String>,
    ) -> Result<Self::Resources>;
}
