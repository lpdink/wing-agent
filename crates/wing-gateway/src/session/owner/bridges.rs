use super::*;
use crate::{
    config::ConfigService,
    services::ops::{AuditFact, Ops},
};

/// Optional producer integrations owned by the gateway composition root.
#[derive(Default)]
pub struct SessionBridges {
    pub config: Option<Arc<ConfigService>>,
    pub ops: Option<Arc<Ops>>,
    pub feedback: Option<Arc<dyn FeedbackDelivery>>,
}

#[async_trait]
/// Atomically claims one active waiter before emitting the acknowledgement and resolving it.
pub trait FeedbackDelivery: Send + Sync {
    /// Invoke `delivered` exactly once after claiming the waiter, before releasing it to the agent.
    async fn answer(
        &self,
        control: Arc<dyn crate::boundary::agent::AgentControl>,
        answer: FeedbackAnswer,
        delivered: &mut (dyn FnMut() + Send),
        cancel: &CancellationToken,
    ) -> Result<()>;
}

/// Settles an Ask rejected before it could reach the Wake service.
/// Runs in the same per-session ordering as `WakeEvents::accept` polls for Ask.
/// The implementation records the loss synchronously without re-entering session publication.
pub trait WakeRejection: Send + Sync {
    fn rejected_ask(&self, event: &crate::boundary::event::Event, kind: ErrorKind) -> Result<()>;
}

impl WakeRejection for crate::services::WakeService {
    fn rejected_ask(&self, event: &crate::boundary::event::Event, _: ErrorKind) -> Result<()> {
        self.report_rejected_ask(event.session_id.as_deref().unwrap_or_default())
    }
}

impl Sessions {
    pub fn install_wake_rejection(&self, port: Arc<dyn WakeRejection>) -> Result<()> {
        self.core
            .wake_rejection
            .set(port)
            .map_err(|_| error(ErrorKind::Conflict, "wake rejection port already installed"))
    }
}

impl Core {
    pub(super) async fn record_creation(&self, id: &str, meta: &Document) {
        let Some(ops) = &self.bridges.ops else {
            return;
        };
        let result = ops
            .catalog
            .record_confirmed_creation(id.into(), meta, &CancellationToken::new())
            .await;
        if let Err(err) = result {
            tracing::warn!(session_id=id,%err,"committed session could not be registered in catalog");
        }
    }

    pub(super) fn audit_feedback(
        &self,
        id: &str,
        tool_call_id: String,
        origin: Option<String>,
        sender: Option<MessageSender>,
    ) {
        let Some(ops) = &self.bridges.ops else {
            return;
        };
        let fact = AuditFact::UserMessage {
            at: chrono::Local::now().naive_local(),
            session_id: id.into(),
            origin_session_id: origin,
            sender,
            tool_call_id: Some(tool_call_id),
        };
        if let Err(err) = ops.audit.submit(fact, &CancellationToken::new()) {
            tracing::warn!(session_id=id,%err,"delivered feedback audit was not accepted");
        }
    }
}

struct TurnPermission {
    live: std::sync::Weak<Live>,
    generation: u64,
    tool_epoch: CancellationToken,
    context: RequestContext,
}

impl Sessions {
    /// Issues a permission capability from the active Agent owner scope.
    pub fn turn_permission(
        &self,
        context: &RequestContext,
    ) -> Result<Arc<dyn crate::tools::SessionYolo>> {
        let live = self.core.live(&context.session_id).ok_or_else(missing)?;
        native::check_current_owner(&live)?;
        let state = live.state.lock().unwrap();
        Self::issue_turn_permission(&live, &state, context)
    }

    pub(super) fn issue_turn_permission(
        live: &Arc<Live>,
        state: &State,
        context: &RequestContext,
    ) -> Result<Arc<dyn crate::tools::SessionYolo>> {
        check_active_permission(state, context, state.dream_generation)?;
        Ok(Arc::new(TurnPermission {
            live: Arc::downgrade(live),
            generation: state.dream_generation,
            tool_epoch: state
                .active
                .as_ref()
                .ok_or_else(missing)?
                .tool_epoch
                .clone(),
            context: context.clone(),
        }))
    }

    /// Reads the effective permission at the tool-dispatch boundary of this turn.
    pub fn turn_yolo(&self, context: &RequestContext) -> Result<bool> {
        let live = self.core.live(&context.session_id).ok_or_else(missing)?;
        native::check_current_owner(&live)?;
        let state = live.state.lock().unwrap();
        check_active_permission(&state, context, state.dream_generation)?;
        Ok(state
            .tool_restriction
            .as_ref()
            .map_or(state.settings.yolo, |policy| policy.yolo))
    }
}

impl TurnPermission {
    async fn grant(&self, context: &RequestContext, cancel: &CancellationToken) -> Result<()> {
        if context.session_id != self.context.session_id
            || context.request_id != self.context.request_id
        {
            return Err(error(
                ErrorKind::Conflict,
                "permission capability does not match the request",
            ));
        }
        let live = self.live.upgrade().ok_or_else(missing)?;
        let _gate = live.gate.lock(cancel).await?;
        if self.tool_epoch.is_cancelled() {
            return Err(error(ErrorKind::Cancelled, "tool permission was revoked"));
        }
        apply_yolo(&live, context, self.generation)
    }
}

#[async_trait]
impl crate::tools::SessionYolo for TurnPermission {
    async fn enable(&self, context: &RequestContext, cancel: &CancellationToken) -> Result<()> {
        self.grant(context, cancel).await
    }
}

fn check_active_permission(state: &State, context: &RequestContext, generation: u64) -> Result<()> {
    state.require_open()?;
    if generation != state.dream_generation
        || !state.active.as_ref().is_some_and(|active| {
            active.request == context.request_id && !active.cancel.is_cancelled()
        })
    {
        return Err(error(
            ErrorKind::Conflict,
            "permission request does not match the active turn",
        ));
    }
    Ok(())
}

fn apply_yolo(live: &Live, context: &RequestContext, generation: u64) -> Result<()> {
    {
        let mut state = live.state.lock().unwrap();
        check_active_permission(&state, context, generation)?;
        if state.settings.yolo {
            return Ok(());
        }
        state.settings.yolo = true;
        state.apply_permission = true;
    }
    live.bus.send(
        &Audience::Session,
        event(
            live.id(),
            &context.request_id,
            "session_state_changed",
            object(json!({"yolo":true})),
            false,
        ),
    );
    Ok(())
}

impl Sessions {
    async fn grant_session_yolo(
        &self,
        context: &RequestContext,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let context = context.clone();
        self.admit(cancel, true, move |core, cancel| async move {
            let live = core.require_live(&context.session_id, &cancel).await?;
            let _gate = live.gate.lock(&cancel).await?;
            let generation = live.state.lock().unwrap().dream_generation;
            apply_yolo(&live, &context, generation)
        })
        .await
    }
}

#[async_trait]
impl crate::tools::SessionYolo for Sessions {
    async fn enable(&self, context: &RequestContext, cancel: &CancellationToken) -> Result<()> {
        self.grant_session_yolo(context, cancel).await
    }
}
