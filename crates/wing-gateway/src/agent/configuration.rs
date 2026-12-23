use std::sync::{Arc, Mutex};

use tokio::sync::oneshot;

use crate::boundary::{
    CancellationToken, ErrorKind, GatewayError, Result, agent::AgentSettings,
    message::RequestContext, model::ToolDefinition,
};

use super::{Runtime, SessionControl, check_cancel};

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

#[derive(Default)]
pub(super) struct Updates(Mutex<UpdateState>);

#[derive(Default)]
struct UpdateState {
    closed: bool,
    pending: Option<Pending>,
}

impl Updates {
    pub(super) fn close(&self) {
        let mut state = self.0.lock().unwrap();
        state.closed = true;
        if let Some(pending) = state.pending.take() {
            let _ = pending.receipt.send(Err(closed()));
        }
    }
}

impl SessionControl {
    /// Admission reserves one slot. Only the writer's receipt confirms application.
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
        let mut state = self.updates.0.lock().unwrap();
        if state.closed {
            return Err(closed());
        }
        if state.pending.is_some() {
            return Err(GatewayError::new(
                ErrorKind::Overloaded,
                "agent already has a pending configuration update",
            ));
        }
        let (receipt, result) = oneshot::channel();
        state.pending = Some(Pending {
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
        let pending = self.control.updates.0.lock().unwrap().pending.take();
        if let Some(pending) = pending {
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
