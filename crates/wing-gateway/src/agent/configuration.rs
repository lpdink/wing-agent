use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
};

use tokio::sync::oneshot;

use crate::boundary::{
    CancellationToken, ErrorKind, GatewayError, Result, agent::AgentSettings,
    message::RequestContext, model::ToolDefinition,
};

use super::{Runtime, SessionControl, check_cancel, prompt::Prompt};

/// A change to apply on the session writer's next safe boundary.
pub enum ConfigurationUpdate {
    Resources,
    Settings {
        settings: Box<AgentSettings>,
        rebind_tools: bool,
    },
}

/// The loaded resources of the installed request, including the S7 display summary.
#[derive(Clone, Debug)]
pub struct InstalledResources {
    pub generation: Option<u64>,
    pub system_prompt: Arc<str>,
    pub skills: Arc<[String]>,
    pub rules: Arc<[String]>,
    pub skills_info: Arc<str>,
}

/// All effective settings and executable tools accompanying the published prefix.
#[derive(Clone)]
pub struct InstalledConfiguration {
    pub settings: Arc<AgentSettings>,
    pub resources: InstalledResources,
    pub executable_tools: Arc<[ToolDefinition]>,
}

#[derive(Debug, thiserror::Error)]
#[error("tool reminder {reminder_uuid} has an uncertain write result")]
pub struct ToolChangeUncertain {
    pub reminder_uuid: String,
    #[source]
    pub write_error: GatewayError,
}

#[derive(Debug, thiserror::Error)]
#[error("tool reminder {reminder_uuid} committed, but request resources could not be refreshed")]
pub struct ConfigurationCommitted {
    pub reminder_uuid: String,
    #[source]
    pub refresh_error: GatewayError,
}

pub struct ConfigurationReceipt(oneshot::Receiver<Result<()>>);

impl ConfigurationReceipt {
    pub async fn confirmed(self) -> Result<()> {
        self.0.await.map_err(|_| closed())?
    }
}

pub(super) struct Pending {
    context: RequestContext,
    update: ConfigurationUpdate,
    cancel: CancellationToken,
    receipt: oneshot::Sender<Result<()>>,
}

#[derive(Clone)]
pub(crate) struct PreparedOwnerSettings {
    pub(super) settings: AgentSettings,
    pub(super) tools: Arc<[ToolDefinition]>,
    pub(super) prompt: Prompt,
    pub(super) steer: bool,
}

#[derive(Default)]
pub(super) struct Updates {
    state: Mutex<UpdateState>,
    serial: tokio::sync::Mutex<()>,
}

#[derive(Default)]
struct UpdateState {
    closed: bool,
    pending: VecDeque<Pending>,
    committed: Option<(RequestContext, PreparedOwnerSettings)>,
}

impl Updates {
    pub(super) fn close(&self) {
        let mut state = self.state.lock().unwrap();
        state.closed = true;
        state.committed = None;
        for pending in state.pending.drain(..) {
            let _ = pending.receipt.send(Err(closed()));
        }
    }
}

impl SessionControl {
    pub(crate) async fn lock_owner_settings(
        &self,
        cancel: &CancellationToken,
    ) -> Result<tokio::sync::MutexGuard<'_, ()>> {
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(GatewayError::new(ErrorKind::Cancelled, "configuration update cancelled")),
            guard = self.updates.serial.lock() => Ok(guard),
        }
    }

    pub(crate) fn commit_owner_settings(
        &self,
        context: RequestContext,
        settings: PreparedOwnerSettings,
    ) {
        let mut state = self.updates.state.lock().unwrap();
        for pending in state.pending.drain(..) {
            let _ = pending.receipt.send(Err(GatewayError::new(
                ErrorKind::Conflict,
                "configuration was superseded",
            )));
        }
        if !state.closed {
            state.committed = Some((context, settings));
        }
    }

    pub(crate) async fn prepare_restriction(
        &self,
        previous: &AgentSettings,
        settings: AgentSettings,
        cancel: &CancellationToken,
    ) -> Result<PreparedOwnerSettings> {
        let resources = self.resources.as_ref().ok_or_else(closed)?;
        resources
            .factory
            .prepare_owner_settings(previous, settings, cancel)
            .await
    }

    pub(crate) fn owner_settings_view(
        &self,
    ) -> Option<(Arc<[ToolDefinition]>, InstalledResources)> {
        let state = self.updates.state.lock().unwrap();
        state
            .committed
            .as_ref()
            .map(|(_, prepared)| (prepared.tools.clone(), prepared.prompt.resources.clone()))
    }

    pub(crate) fn discard_owner_settings(&self) {
        self.updates.state.lock().unwrap().committed = None;
    }

    /// Only the writer's receipt confirms application.
    pub fn queue_configuration(
        &self,
        context: RequestContext,
        update: ConfigurationUpdate,
        cancel: CancellationToken,
    ) -> Result<ConfigurationReceipt> {
        check_cancel(&cancel)?;
        if context.session_id != self.session_id || context.request_id.is_empty() {
            return Err(GatewayError::new(
                ErrorKind::InvalidInput,
                "configuration request does not match the agent",
            ));
        }
        let mut state = self.updates.state.lock().unwrap();
        if state.closed {
            return Err(closed());
        }
        let (receipt, result) = oneshot::channel();
        state.pending.push_back(Pending {
            context,
            update,
            cancel,
            receipt,
        });
        Ok(ConfigurationReceipt(result))
    }
}

impl Runtime {
    /// S3 calls this with exclusive ownership when idle or after a turn settles.
    pub async fn take_up_configuration(&mut self) -> Result<()> {
        self.take_configuration(true).await
    }

    pub(super) async fn take_configuration(&mut self, idle: bool) -> Result<()> {
        let control = self.control.clone();
        let _serial = control.updates.serial.lock().await;
        let committed = control.updates.state.lock().unwrap().committed.clone();
        if let Some((context, prepared)) = committed {
            let cancel = CancellationToken::new();
            if let Err(error) = self
                .apply_owner_settings(&context, prepared, idle, &cancel)
                .await
            {
                if error.kind == ErrorKind::WriteUncertain {
                    self.fence();
                }
                self.publish_failure(&context, &error);
                return Err(error);
            }
            control.discard_owner_settings();
        }
        self.take_queued_configuration(idle).await
    }

    pub(super) async fn take_configuration_before_tools(&mut self) -> Result<()> {
        if self
            .control
            .updates
            .state
            .lock()
            .unwrap()
            .pending
            .is_empty()
        {
            return Ok(());
        }
        let control = self.control.clone();
        let _serial = control.updates.serial.lock().await;
        self.take_queued_configuration(false).await
    }

    async fn take_queued_configuration(&mut self, idle: bool) -> Result<()> {
        let queued = self.control.updates.state.lock().unwrap().pending.len();
        for _ in 0..queued {
            let pending = self
                .control
                .updates
                .state
                .lock()
                .unwrap()
                .pending
                .pop_front();
            let Some(pending) = pending else { break };
            let result = self
                .apply_configuration(pending.context, pending.update, idle, &pending.cancel)
                .await;
            let fatal = result
                .as_ref()
                .err()
                .filter(|error| error.kind == ErrorKind::WriteUncertain)
                .map(|error| GatewayError::new(error.kind, error.detail.clone()));
            let _ = pending.receipt.send(result);
            if let Some(error) = fatal {
                return Err(error);
            }
        }
        Ok(())
    }

    pub(super) async fn apply_configuration(
        &mut self,
        context: RequestContext,
        update: ConfigurationUpdate,
        idle: bool,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.check_not_fenced()?;
        check_cancel(cancel)?;
        let (incoming, rebind, reload_resources) = match update {
            ConfigurationUpdate::Resources => (None, false, true),
            ConfigurationUpdate::Settings {
                settings,
                rebind_tools,
            } => (Some(*settings), rebind_tools, false),
        };
        let result = async {
            self.recover_tool_pair(&context, cancel).await?;
            if self.reload || (idle && self.compaction.owner.is_some()) {
                self.reconcile_history(&context, cancel).await?;
            }
            self.refresh_configuration(incoming, rebind, reload_resources, cancel)
                .await
        }
        .await;
        if let Err(error) = &result {
            if error.kind == ErrorKind::WriteUncertain {
                self.fence();
            }
            if error.kind == ErrorKind::WriteUncertain
                || error
                    .source
                    .as_ref()
                    .is_some_and(|source| source.is::<ConfigurationCommitted>())
            {
                self.publish_failure(&context, error);
            }
        }
        result
    }
}

fn closed() -> GatewayError {
    GatewayError::new(ErrorKind::Unavailable, "agent configuration writer closed")
}
