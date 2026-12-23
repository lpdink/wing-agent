use std::{
    collections::HashMap,
    sync::{Arc, Mutex, OnceLock, RwLock},
};

use async_trait::async_trait;
use tokio::{sync::oneshot, time::Instant};

use crate::boundary::{
    CancellationToken, ErrorKind, GatewayError, Result,
    agent::{AgentControl, AgentRequestSnapshot, FeedbackAnswer},
    provider::{ModelProgress, StreamSnapshot},
    storage::SessionFiles,
};

use super::{InstalledConfiguration, check_cancel, configuration::Updates};

pub(super) struct Waiter {
    pub(super) deadline: Option<Instant>,
    pub(super) token: CancellationToken,
    pub(super) lifetime: CancellationToken,
    pub(super) answer: Option<oneshot::Sender<FeedbackAnswer>>,
    pub(super) claim: Option<Arc<()>>,
    pub(super) publishing: Option<oneshot::Receiver<()>>,
}

impl Waiter {
    fn active(&self) -> bool {
        !self.token.is_cancelled()
            && !self.lifetime.is_cancelled()
            && self.deadline.is_some_and(|end| Instant::now() < end)
            && self
                .answer
                .as_ref()
                .is_some_and(|answer| !answer.is_closed())
    }
}

pub(super) struct FrozenProgress(pub(super) StreamSnapshot);

impl ModelProgress for FrozenProgress {
    fn snapshot(&self) -> StreamSnapshot {
        StreamSnapshot {
            attempt: self.0.attempt,
            blocks: self.0.blocks.clone(),
            pending_tools: Vec::new(),
            unfinished_tool_calls: 0,
        }
    }
}

#[derive(Default)]
pub struct SessionControl {
    pub(super) session_id: String,
    pub(super) waiters: Mutex<HashMap<String, Waiter>>,
    pub(super) progress: RwLock<Option<Arc<dyn ModelProgress>>>,
    pub(super) request: RwLock<Option<PublishedRequest>>,
    pub(super) updates: Updates,
    pub(crate) dream: OnceLock<Arc<crate::services::dream::DreamSession>>,
    pub(super) resources: Option<super::ResourceRefresh>,
}

pub(super) struct PublishedRequest {
    request: AgentRequestSnapshot,
    configuration: InstalledConfiguration,
    blocked: bool,
}

impl SessionControl {
    pub(super) fn has_prepared_resources(&self) -> bool {
        self.resources
            .as_ref()
            .and_then(super::ResourceRefresh::prepared)
            .is_some()
    }

    pub(super) fn set_progress(&self, progress: Option<Arc<dyn ModelProgress>>) {
        *self.progress.write().unwrap() = progress;
    }

    pub(super) fn set_request(
        &self,
        request: AgentRequestSnapshot,
        configuration: InstalledConfiguration,
        blocked: bool,
    ) {
        let previous = self.request.write().unwrap().replace(PublishedRequest {
            request,
            configuration,
            blocked,
        });
        drop(previous);
    }

    pub(super) fn confirm_model(&self, model: &crate::boundary::config::ModelBinding) {
        let mut request = self.request.write().unwrap();
        if let Some(request) = request.as_mut()
            && request.request.model.model_id == model.model_id
            && request.request.model.provider_name == model.provider_name
        {
            request.request.model = model.clone();
        }
    }

    pub(super) fn block_request(&self) {
        if let Some(request) = self.request.write().unwrap().as_mut() {
            request.blocked = true;
        }
    }

    pub(super) fn clear_request(&self) {
        let previous = self.request.write().unwrap().take();
        drop(previous);
    }

    pub fn installed_configuration(&self) -> Result<InstalledConfiguration> {
        self.request
            .read()
            .unwrap()
            .as_ref()
            .filter(|request| !request.blocked)
            .map(|request| request.configuration.clone())
            .ok_or_else(no_request)
    }

    pub(crate) fn dream_snapshot(
        &self,
        files: Arc<dyn SessionFiles>,
    ) -> Result<crate::services::dream::DreamSnapshot> {
        let stored = self.request.read().unwrap();
        let stored = stored
            .as_ref()
            .filter(|state| !state.blocked)
            .ok_or_else(no_request)?;
        let request = stored.snapshot();
        Ok(crate::services::dream::DreamSnapshot {
            message_uuid: request
                .prefix
                .messages
                .last()
                .and_then(|message| message.uuid.clone()),
            workspace: stored
                .configuration
                .settings
                .workspace
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned()),
            request,
            files,
            stream: true,
            cache_probe: true,
        })
    }

    pub(super) fn stored_prefix(&self) -> Result<crate::boundary::model::RequestSnapshot> {
        self.request
            .read()
            .unwrap()
            .as_ref()
            .map(|state| state.request.prefix.clone())
            .ok_or_else(no_request)
    }

    /// Claims one waiter without waking it. Dropping the claim releases it.
    pub fn prepare_answer<'a>(
        &'a self,
        answer: FeedbackAnswer,
        cancel: &CancellationToken,
    ) -> Result<AnswerClaim<'a>> {
        check_cancel(cancel)?;
        if answer.context.session_id != self.session_id {
            return Err(inactive());
        }
        let mut waiters = self.waiters.lock().unwrap();
        let waiter = waiters.get_mut(&answer.tool_call_id).ok_or_else(inactive)?;
        if !waiter.active() || waiter.claim.is_some() {
            return Err(inactive());
        }
        let identity = Arc::new(());
        waiter.claim = Some(identity.clone());
        Ok(AnswerClaim {
            control: self,
            tool_call_id: answer.tool_call_id.clone(),
            answer: Some(answer),
            identity,
            cancel: cancel.clone(),
        })
    }
}

#[must_use = "an uncommitted claim releases the waiter"]
pub struct AnswerClaim<'a> {
    control: &'a SessionControl,
    tool_call_id: String,
    answer: Option<FeedbackAnswer>,
    identity: Arc<()>,
    cancel: CancellationToken,
}

impl AnswerClaim<'_> {
    /// Runs the owner's synchronous delivered admission before waking the waiter.
    /// The answer wins a later timeout or interrupt once delivered admission starts.
    pub fn commit_after(
        mut self,
        delivered: impl FnOnce(&FeedbackAnswer) -> Result<()>,
    ) -> Result<()> {
        let answer = self.answer.take().unwrap();
        let (publishing, published) = oneshot::channel();
        let tx = {
            let mut waiters = self.control.waiters.lock().unwrap();
            check_cancel(&self.cancel)?;
            let waiter = waiters.get_mut(&self.tool_call_id).ok_or_else(inactive)?;
            if !waiter.active() || !self.matches(waiter) {
                return Err(inactive());
            }
            waiter.publishing = Some(published);
            waiter.answer.take().unwrap()
        };
        let result = delivered(&answer);
        let mut waiters = self.control.waiters.lock().unwrap();
        let waiter = waiters.get_mut(&self.tool_call_id).ok_or_else(inactive)?;
        waiter.publishing = None;
        match result {
            Ok(()) => tx.send(answer).map_err(|_| inactive()),
            Err(error) => {
                waiter.answer = Some(tx);
                Err(error)
            }
        }?;
        drop(publishing);
        Ok(())
    }

    pub fn cancel(self) {}

    fn matches(&self, waiter: &Waiter) -> bool {
        waiter
            .claim
            .as_ref()
            .is_some_and(|claim| Arc::ptr_eq(claim, &self.identity))
    }
}

impl Drop for AnswerClaim<'_> {
    fn drop(&mut self) {
        if let Some(waiter) = self
            .control
            .waiters
            .lock()
            .unwrap()
            .get_mut(&self.tool_call_id)
            && self.matches(waiter)
        {
            waiter.claim = None;
        }
    }
}

#[async_trait]
impl AgentControl for SessionControl {
    async fn answer(&self, answer: FeedbackAnswer, cancel: &CancellationToken) -> Result<()> {
        self.prepare_answer(answer, cancel)?
            .commit_after(|_| Ok(()))
    }

    async fn refresh_resources(&self, cancel: &CancellationToken) -> Result<()> {
        let owner = self.resources.as_ref().ok_or_else(|| {
            GatewayError::new(ErrorKind::Unavailable, "resource refresh is unavailable")
        })?;
        owner.prepare(cancel).await
    }

    fn live_snapshot(&self) -> StreamSnapshot {
        let progress = self.progress.read().unwrap().clone();
        progress.map_or_else(StreamSnapshot::default, |progress| progress.snapshot())
    }

    fn request_snapshot(&self) -> Result<AgentRequestSnapshot> {
        let request = self.request.read().unwrap();
        Ok(request
            .as_ref()
            .filter(|request| !request.blocked)
            .ok_or_else(no_request)?
            .snapshot())
    }
}

impl PublishedRequest {
    fn snapshot(&self) -> AgentRequestSnapshot {
        AgentRequestSnapshot {
            prefix: self.request.prefix.clone(),
            model: self.request.model.clone(),
            thinking: self.request.thinking,
            reasoning_effort: self.request.reasoning_effort.clone(),
        }
    }
}

fn no_request() -> GatewayError {
    GatewayError::new(
        ErrorKind::Unavailable,
        "agent request snapshot is unavailable",
    )
}

pub(super) fn inactive() -> GatewayError {
    GatewayError::new(
        ErrorKind::InvalidInput,
        "feedback_waiter_inactive: no active waiter for this tool call",
    )
}
