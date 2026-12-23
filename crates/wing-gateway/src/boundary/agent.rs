use std::{path::PathBuf, sync::Arc};

use async_trait::async_trait;

use super::{
    CancellationToken, Document, ErrorKind, GatewayError, Result,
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
    pub inbox: Box<dyn TurnInbox>,
}

impl TurnInput {
    /// At the committed tool-batch boundary, takes input only if another model call can run.
    pub async fn reserve_steer(
        &mut self,
        steer: bool,
        can_call_model: bool,
        cancel: &CancellationToken,
    ) -> Result<Option<Box<dyn SteerBatch>>> {
        if !steer || !can_call_model {
            return Ok(None);
        }
        if cancel.is_cancelled() {
            return Err(GatewayError::new(ErrorKind::Cancelled, "steer cancelled"));
        }
        self.inbox.try_reserve(cancel).await
    }
}

#[async_trait]
pub trait TurnInbox: Send {
    /// Reserves the pending ordinary inputs in acceptance order, without waiting for new input.
    async fn try_reserve(
        &mut self,
        cancel: &CancellationToken,
    ) -> Result<Option<Box<dyn SteerBatch>>>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SteerDisposition {
    Committed,
    Retry,
    Uncertain,
}

#[async_trait]
pub trait SteerBatch: Send {
    fn messages(&self) -> &[InboundMessage];
    /// Acknowledges commit, requeues a known rollback, or fences the affected IDs for recovery.
    async fn settle(self: Box<Self>, disposition: SteerDisposition) -> Result<()>;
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
    /// Prepare prompt resources against the current settings for the next turn boundary.
    async fn refresh_resources(&self, _cancel: &CancellationToken) -> Result<()> {
        Err(super::GatewayError::new(
            super::ErrorKind::Unavailable,
            "resource refresh is unavailable",
        ))
    }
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
    /// Installs a prepared resource update on the exclusive writer if one is pending.
    async fn apply_resource_refresh(&mut self, _cancel: &CancellationToken) -> Result<()> {
        Ok(())
    }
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

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    #[derive(Default)]
    struct InboxState {
        pending: Vec<InboundMessage>,
        fenced: Vec<InboundMessage>,
    }

    struct Inbox(Arc<Mutex<InboxState>>);

    struct Batch {
        messages: Vec<InboundMessage>,
        inbox: Arc<Mutex<InboxState>>,
    }

    #[async_trait]
    impl TurnInbox for Inbox {
        async fn try_reserve(
            &mut self,
            _: &CancellationToken,
        ) -> Result<Option<Box<dyn SteerBatch>>> {
            let messages = std::mem::take(&mut self.0.lock().unwrap().pending);
            Ok((!messages.is_empty()).then(|| {
                Box::new(Batch {
                    messages,
                    inbox: self.0.clone(),
                }) as _
            }))
        }
    }

    #[async_trait]
    impl SteerBatch for Batch {
        fn messages(&self) -> &[InboundMessage] {
            &self.messages
        }

        async fn settle(mut self: Box<Self>, disposition: SteerDisposition) -> Result<()> {
            let mut inbox = self.inbox.lock().unwrap();
            match disposition {
                SteerDisposition::Committed => {}
                SteerDisposition::Retry => {
                    self.messages.append(&mut inbox.pending);
                    inbox.pending = std::mem::take(&mut self.messages);
                }
                SteerDisposition::Uncertain => inbox.fenced.append(&mut self.messages),
            }
            Ok(())
        }
    }

    fn context(request_id: &str) -> RequestContext {
        RequestContext {
            session_id: "session".into(),
            request_id: request_id.into(),
            client_id: None,
        }
    }

    fn message(request_id: &str) -> InboundMessage {
        InboundMessage {
            context: context(request_id),
            content: request_id.into(),
            media: Vec::new(),
            tool_call_id: None,
            origin_session_id: None,
            sender: None,
        }
    }

    #[tokio::test]
    async fn steer_consumes_late_inputs_only_at_eligible_boundaries() {
        let inbox = Arc::new(Mutex::new(InboxState::default()));
        let mut turn = TurnInput {
            context: context("initial"),
            messages: vec![message("initial")],
            inbox: Box::new(Inbox(inbox.clone())),
        };
        let cancel = CancellationToken::new();
        assert!(
            turn.reserve_steer(true, true, &cancel)
                .await
                .unwrap()
                .is_none()
        );
        inbox.lock().unwrap().pending.push(message("late"));
        assert!(
            turn.reserve_steer(false, true, &cancel)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            turn.reserve_steer(true, false, &cancel)
                .await
                .unwrap()
                .is_none()
        );

        let batch = turn
            .reserve_steer(true, true, &cancel)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(batch.messages()[0].context.request_id, "late");
        inbox.lock().unwrap().pending.push(message("later"));
        batch.settle(SteerDisposition::Retry).await.unwrap();
        let batch = turn
            .reserve_steer(true, true, &cancel)
            .await
            .unwrap()
            .unwrap();
        let ids: Vec<_> = batch
            .messages()
            .iter()
            .map(|m| m.context.request_id.as_str())
            .collect();
        assert_eq!(ids, ["late", "later"]);
        batch.settle(SteerDisposition::Committed).await.unwrap();
        assert!(
            turn.reserve_steer(true, true, &cancel)
                .await
                .unwrap()
                .is_none()
        );
    }

    #[tokio::test]
    async fn cancelled_steer_leaves_pending_input_and_uncertain_commit_is_not_retried() {
        let inbox = Arc::new(Mutex::new(InboxState {
            pending: vec![message("late")],
            fenced: Vec::new(),
        }));
        let mut turn = TurnInput {
            context: context("initial"),
            messages: Vec::new(),
            inbox: Box::new(Inbox(inbox.clone())),
        };
        let cancel = CancellationToken::new();
        let batch = turn
            .reserve_steer(true, true, &cancel)
            .await
            .unwrap()
            .unwrap();
        cancel.cancel();
        batch.settle(SteerDisposition::Uncertain).await.unwrap();
        inbox.lock().unwrap().pending.push(message("next"));
        let cancelled = turn.reserve_steer(true, true, &cancel).await;
        assert!(matches!(cancelled, Err(error) if error.kind == ErrorKind::Cancelled));
        let state = inbox.lock().unwrap();
        assert_eq!(state.fenced[0].context.request_id, "late");
        assert_eq!(state.pending[0].context.request_id, "next");
    }
}
