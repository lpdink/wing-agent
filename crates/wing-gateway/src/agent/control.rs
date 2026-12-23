use std::{
    collections::HashMap,
    sync::{Arc, Mutex, RwLock},
};

use async_trait::async_trait;
use tokio::{sync::oneshot, time::Instant};

use crate::boundary::{
    CancellationToken, ErrorKind, GatewayError, Result,
    agent::{AgentControl, AgentRequestSnapshot, FeedbackAnswer},
    provider::{ModelProgress, StreamSnapshot},
};

use super::check_cancel;

pub(super) struct Waiter {
    pub(super) deadline: Option<Instant>,
    pub(super) token: CancellationToken,
    pub(super) lifetime: CancellationToken,
    pub(super) answer: Option<oneshot::Sender<FeedbackAnswer>>,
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
pub(super) struct Control {
    pub(super) session_id: String,
    pub(super) waiters: Mutex<HashMap<String, Waiter>>,
    pub(super) progress: RwLock<Option<Arc<dyn ModelProgress>>>,
    pub(super) request: RwLock<Option<AgentRequestSnapshot>>,
    pub(super) resources: Option<super::ResourceRefresh>,
}

impl Control {
    pub(super) fn set_progress(&self, progress: Option<Arc<dyn ModelProgress>>) {
        *self.progress.write().unwrap() = progress;
    }

    pub(super) fn set_request(&self, snapshot: Option<AgentRequestSnapshot>) {
        let previous = std::mem::replace(&mut *self.request.write().unwrap(), snapshot);
        drop(previous);
    }
}

#[async_trait]
impl AgentControl for Control {
    async fn answer(&self, answer: FeedbackAnswer, cancel: &CancellationToken) -> Result<()> {
        check_cancel(cancel)?;
        if answer.context.session_id != self.session_id {
            return Err(inactive());
        }
        let mut waiters = self.waiters.lock().unwrap();
        let waiter = waiters.get_mut(&answer.tool_call_id).ok_or_else(inactive)?;
        if waiter.token.is_cancelled()
            || waiter.lifetime.is_cancelled()
            || waiter.deadline.is_none_or(|end| Instant::now() >= end)
        {
            return Err(inactive());
        }
        waiter
            .answer
            .take()
            .ok_or_else(inactive)?
            .send(answer)
            .map_err(|_| inactive())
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
        let request = request.as_ref().ok_or_else(|| {
            GatewayError::new(
                ErrorKind::Unavailable,
                "agent request snapshot is unavailable",
            )
        })?;
        Ok(AgentRequestSnapshot {
            prefix: request.prefix.clone(),
            model: request.model.clone(),
            thinking: request.thinking,
            reasoning_effort: request.reasoning_effort.clone(),
        })
    }
}

pub(super) fn inactive() -> GatewayError {
    GatewayError::new(
        ErrorKind::InvalidInput,
        "feedback_waiter_inactive: no active waiter for this tool call",
    )
}
