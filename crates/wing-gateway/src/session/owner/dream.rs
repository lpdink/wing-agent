use std::sync::{Arc, Weak};

use async_trait::async_trait;

use crate::boundary::{
    CancellationToken, ErrorKind, Result, agent::AgentRequestSnapshot, event::EventSink,
    message::RequestContext, storage::SessionFiles,
};

use super::{Live, Sessions, error, metadata::str_field};

pub type DreamSnapshotSource = Arc<dyn Fn() -> Result<DreamSnapshot> + Send + Sync>;

/// Shared once by the gateway before it opens session admission.
pub trait DreamBridge: Send + Sync {
    fn attach(
        &self,
        session_id: String,
        events: Arc<dyn EventSink>,
        snapshot: DreamSnapshotSource,
    ) -> Option<Arc<dyn SessionDream>>;
}

pub struct DreamSnapshot {
    pub request: AgentRequestSnapshot,
    pub files: Arc<dyn SessionFiles>,
    pub message_uuid: Option<String>,
    pub workspace: Option<String>,
    pub stream: bool,
    pub cache_probe: bool,
}

#[async_trait]
pub trait DreamGuard: Send {
    async fn drain_writes(&self);
    fn commit(self: Box<Self>);
    fn fence(self: Box<Self>);
}

#[async_trait]
pub trait SessionDream: Send + Sync {
    /// Withdraws the idle candidate at admission without calling the session event sink.
    fn leave_idle(&self);
    fn start_turn(&self);
    fn main_call_committed(&self, turn_cancel: &CancellationToken);
    fn enter_idle(&self);
    /// Invalidates queued Dream work at compaction admission without calling the event sink.
    fn pause_idle_for_compaction(&self);
    fn resume_idle_after_compaction(&self);
    fn interrupting(&self) -> Box<dyn Send + '_>;
    fn reset(&self);
    fn try_release(&self) -> Result<Box<dyn DreamGuard + '_>>;
    fn begin_rewind(&self) -> Result<Box<dyn DreamGuard + '_>>;
    fn has_active(&self) -> bool;
    async fn close(&self);
}

pub(super) struct DreamSource {
    assistant_uuid: String,
    snapshot: DreamSnapshot,
}

pub(super) struct DreamAttachment {
    generation: u64,
    session: Arc<dyn SessionDream>,
}

impl Sessions {
    pub fn install_dream(&self, port: Arc<dyn DreamBridge>) -> Result<()> {
        let _admission = self.core.admission.lock().unwrap();
        let _requests = self
            .core
            .requests
            .try_acquire_many(256)
            .map_err(|_| error(ErrorKind::Conflict, "session requests already in flight"))?;
        let _controls = self
            .core
            .controls
            .try_acquire_many(64)
            .map_err(|_| error(ErrorKind::Conflict, "session controls already in flight"))?;
        if self.core.stop.is_cancelled() || !self.core.live.lock().unwrap().is_empty() {
            return Err(error(
                ErrorKind::Conflict,
                "Dream must be installed before session admission",
            ));
        }
        self.core
            .dream
            .set(port)
            .map_err(|_| error(ErrorKind::Conflict, "Dream already installed"))
    }

    /// S4 supplies only authoritative main calls after the assistant/tool batch and prefix commit.
    pub fn dream_main_call_committed(
        &self,
        context: &RequestContext,
        assistant_uuid: &str,
        stream: bool,
        cache_probe: bool,
    ) -> Result<()> {
        let Some(live) = self.core.live(&context.session_id) else {
            return Err(error(
                ErrorKind::HistoryChanged,
                "Dream session owner no longer exists",
            ));
        };
        super::native::check_current_owner(&live)?;
        live.dream_main_call_committed(context, assistant_uuid, stream, cache_probe)
    }
}

impl Live {
    pub(super) fn attach_dream(self: &Arc<Self>, bridge: Option<&Arc<dyn DreamBridge>>) {
        let Some(bridge) = bridge.filter(|_| self.stored.backend == "file") else {
            return;
        };
        let generation = {
            let state = self.state.lock().unwrap();
            if state.require_open().is_err() {
                return;
            }
            state.dream_generation
        };
        let live = Arc::downgrade(self);
        if let Some(session) = bridge.attach(
            self.id().to_owned(),
            self.bus.clone(),
            Arc::new(move || snapshot(&live, generation)),
        ) {
            let mut dream = self.dream.lock().unwrap();
            debug_assert!(dream.is_none());
            *dream = Some(DreamAttachment {
                generation,
                session,
            });
        }
    }

    pub(super) fn dream_session(&self) -> Option<Arc<dyn SessionDream>> {
        self.dream_session_at(self.state.lock().unwrap().dream_generation)
    }

    pub(super) fn dream_session_at(&self, generation: u64) -> Option<Arc<dyn SessionDream>> {
        if let Some(dream) = self.dream.lock().unwrap().as_ref() {
            return (dream.generation == generation).then(|| dream.session.clone());
        }
        self.native_dream()
            .map(|dream| dream as Arc<dyn SessionDream>)
    }

    pub(super) fn native_dream(&self) -> Option<Arc<crate::services::dream::DreamSession>> {
        self.control
            .lock()
            .unwrap()
            .native
            .as_ref()?
            .dream
            .get()
            .cloned()
    }

    pub(super) async fn close_dream(&self) {
        let attachment = {
            let mut state = self.state.lock().unwrap();
            state.dream_source = None;
            self.dream.lock().unwrap().take()
        };
        if let Some(dream) = attachment {
            dream.session.close().await;
        } else if let Some(dream) = self.native_dream() {
            dream.close().await;
        }
    }

    pub(super) fn refresh_dream_source(&self) {
        let mut state = self.state.lock().unwrap();
        let Some(source) = &mut state.dream_source else {
            return;
        };
        match self.control.lock().unwrap().port.request_snapshot() {
            Ok(request) => {
                source.snapshot.message_uuid = request
                    .prefix
                    .messages
                    .iter()
                    .rev()
                    .find_map(|message| message.uuid.clone());
                source.snapshot.request = request;
            }
            Err(err) => {
                state.dream_source = None;
                tracing::warn!(session_id = self.id(), %err, "could not refresh Dream snapshot after compact");
            }
        }
    }

    pub(super) fn dream_main_call_committed(
        &self,
        context: &RequestContext,
        assistant_uuid: &str,
        stream: bool,
        cache_probe: bool,
    ) -> Result<()> {
        let (dream, turn_cancel) = {
            let mut state = self.state.lock().unwrap();
            let Some(dream) = self.dream_session_at(state.dream_generation) else {
                return Ok(());
            };
            state.require_open()?;
            let turn_cancel = state
                .active
                .as_ref()
                .filter(|active| {
                    active.request == context.request_id && !active.cancel.is_cancelled()
                })
                .map(|active| active.cancel.clone())
                .ok_or_else(|| {
                    error(
                        ErrorKind::HistoryChanged,
                        "Dream confirmation does not match the current turn",
                    )
                })?;
            if state
                .dream_source
                .as_ref()
                .is_some_and(|source| source.assistant_uuid == assistant_uuid)
            {
                return Ok(());
            }
            let tip = state.tip.as_deref().and_then(|tip| state.history.get(tip));
            let assistant = state.history.get(assistant_uuid);
            let matches_tip = tip.is_some_and(|row| {
                str_field(&row, "uuid") == Some(assistant_uuid)
                    || str_field(&row, "role") == Some("tool")
            });
            let request = self.control.lock().unwrap().port.request_snapshot()?;
            if !matches_tip
                || assistant.is_none_or(|row| str_field(&row, "role") != Some("assistant"))
                || !request
                    .prefix
                    .messages
                    .iter()
                    .rev()
                    .find(|message| {
                        matches!(
                            message.content,
                            crate::boundary::model::ModelContent::Assistant(_)
                        )
                    })
                    .is_some_and(|message| message.uuid.as_deref() == Some(assistant_uuid))
            {
                return Err(error(
                    ErrorKind::HistoryChanged,
                    "Dream confirmation does not match the installed assistant",
                ));
            }
            let message_uuid = request
                .prefix
                .messages
                .iter()
                .rev()
                .find_map(|message| message.uuid.clone());
            state.dream_source = Some(DreamSource {
                assistant_uuid: assistant_uuid.into(),
                snapshot: DreamSnapshot {
                    request,
                    files: self.files.clone(),
                    message_uuid,
                    workspace: state
                        .settings
                        .workspace
                        .as_ref()
                        .map(|path| path.to_string_lossy().into_owned()),
                    stream,
                    cache_probe,
                },
            });
            (dream, turn_cancel)
        };
        dream.main_call_committed(&turn_cancel);
        Ok(())
    }
}

fn snapshot(live: &Weak<Live>, generation: u64) -> Result<DreamSnapshot> {
    let live = live.upgrade().ok_or_else(|| {
        error(
            ErrorKind::HistoryChanged,
            "Dream session owner no longer exists",
        )
    })?;
    let state = live.state.lock().unwrap();
    state.require_open()?;
    if state.dream_generation != generation {
        return Err(error(
            ErrorKind::HistoryChanged,
            "Dream agent generation was replaced",
        ));
    }
    let source = state.dream_source.as_ref().ok_or_else(|| {
        error(
            ErrorKind::Unavailable,
            "Dream has no committed main call settings",
        )
    })?;
    let snapshot = &source.snapshot;
    Ok(DreamSnapshot {
        request: AgentRequestSnapshot {
            prefix: snapshot.request.prefix.clone(),
            model: snapshot.request.model.clone(),
            thinking: snapshot.request.thinking,
            reasoning_effort: snapshot.request.reasoning_effort.clone(),
        },
        files: snapshot.files.clone(),
        message_uuid: snapshot.message_uuid.clone(),
        workspace: snapshot.workspace.clone(),
        stream: snapshot.stream,
        cache_probe: snapshot.cache_probe,
    })
}

#[async_trait]
impl SessionDream for crate::services::dream::DreamSession {
    fn leave_idle(&self) {
        self.leave_idle();
    }
    fn start_turn(&self) {
        self.start_turn();
    }
    fn main_call_committed(&self, cancel: &CancellationToken) {
        self.main_call_committed(cancel);
    }
    fn enter_idle(&self) {
        self.enter_idle();
    }
    fn pause_idle_for_compaction(&self) {
        self.pause_idle_for_compaction();
    }
    fn resume_idle_after_compaction(&self) {
        self.resume_idle_after_compaction();
    }
    fn interrupting(&self) -> Box<dyn Send + '_> {
        Box::new(self.interrupting())
    }
    fn reset(&self) {
        self.reset();
    }
    fn try_release(&self) -> Result<Box<dyn DreamGuard + '_>> {
        Ok(Box::new(self.try_release()?))
    }
    fn begin_rewind(&self) -> Result<Box<dyn DreamGuard + '_>> {
        Ok(Box::new(self.begin_rewind()?))
    }
    fn has_active(&self) -> bool {
        self.has_active()
    }
    async fn close(&self) {
        self.close().await;
    }
}

#[async_trait]
impl DreamGuard for crate::services::dream::DreamTransition<'_> {
    async fn drain_writes(&self) {
        self.drain_writes().await;
    }
    fn commit(self: Box<Self>) {
        (*self).commit();
    }
    fn fence(self: Box<Self>) {
        (*self).fence();
    }
}

#[cfg(test)]
mod tests;
