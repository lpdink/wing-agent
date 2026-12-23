use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::boundary::{
    CancellationToken, Document, ErrorKind, GatewayError, Result,
    message::MessageSender,
    provider::Usage,
    storage::{SessionStore, StoredSession},
};

#[derive(Clone, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct SessionUsage {
    pub user_messages: u64,
    pub human_messages: u64,
    pub llm_calls: u64,
    pub tool_calls: u64,
    pub turns: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cached_tokens: u64,
    pub llm_time_ms: u64,
    pub tool_time_ms: u64,
}

/// Held mutably by the session owner that also controls metadata and its storage generation.
pub struct UsageTracker {
    usage: SessionUsage,
    last_flush: Instant,
    dirty: bool,
    sealed: bool,
}

impl UsageTracker {
    pub fn new(initial: SessionUsage) -> Self {
        Self {
            usage: initial,
            last_flush: Instant::now(),
            dirty: false,
            sealed: false,
        }
    }

    pub fn snapshot(&self) -> &SessionUsage {
        &self.usage
    }

    pub fn accepted(&mut self, sender: Option<MessageSender>) {
        self.usage.user_messages = self.usage.user_messages.saturating_add(1);
        if sender == Some(MessageSender::User) {
            self.usage.human_messages = self.usage.human_messages.saturating_add(1);
        }
        self.dirty = true;
    }

    pub fn llm(&mut self, usage: &Usage, duration_ms: u64) {
        let counts = &mut self.usage;
        counts.llm_calls = counts.llm_calls.saturating_add(1);
        counts.prompt_tokens = counts.prompt_tokens.saturating_add(usage.prompt_tokens);
        counts.completion_tokens = counts
            .completion_tokens
            .saturating_add(usage.completion_tokens);
        counts.cached_tokens = counts.cached_tokens.saturating_add(usage.cached_tokens);
        counts.llm_time_ms = counts.llm_time_ms.saturating_add(duration_ms);
        self.dirty = true;
    }

    pub fn tool(&mut self, duration_ms: Option<u64>) {
        if let Some(duration_ms) = duration_ms {
            self.usage.tool_calls = self.usage.tool_calls.saturating_add(1);
            self.usage.tool_time_ms = self.usage.tool_time_ms.saturating_add(duration_ms);
            self.dirty = true;
        }
    }

    pub fn turn(&mut self) {
        self.usage.turns = self.usage.turns.saturating_add(1);
        self.dirty = true;
    }

    pub fn due(&self) -> bool {
        self.dirty && !self.sealed && self.last_flush.elapsed() >= Duration::from_secs(10)
    }

    pub fn seal(&mut self) {
        self.sealed = true;
    }

    /// The caller awaits the generation-bound metadata commit before exposing that write as saved.
    pub async fn flush(
        &mut self,
        store: &dyn SessionStore,
        session: &StoredSession,
        metadata: &mut Document,
        cancel: &CancellationToken,
    ) -> Result<bool> {
        if self.sealed || !self.dirty {
            return Ok(false);
        }
        self.last_flush = Instant::now();
        let mut candidate = metadata.clone();
        candidate.insert(
            "usage".into(),
            serde_json::to_value(&self.usage).map_err(|error| GatewayError {
                kind: ErrorKind::Internal,
                detail: "could not encode session usage".into(),
                source: Some(error.into()),
            })?,
        );
        store
            .save_metadata(session, candidate.clone(), cancel)
            .await?;
        *metadata = candidate;
        self.dirty = false;
        Ok(true)
    }
}
