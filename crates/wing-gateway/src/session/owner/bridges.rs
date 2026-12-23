use super::*;
use crate::{
    config::ConfigService,
    services::ops::{AuditFact, CatalogEntry, Ops},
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

impl Sessions {
    pub fn install_wake_rejection(&self, port: Arc<dyn WakeRejection>) -> Result<()> {
        self.core
            .wake_rejection
            .set(port)
            .map_err(|_| error(ErrorKind::Conflict, "wake rejection port already installed"))
    }
}

pub(super) fn audit_accepted(ops: &Ops, id: &str, event: &crate::boundary::event::Event) {
    ops.metrics.user_message_accepted();
    let sender = match str_field(&event.fields, "sender") {
        Some("user") => Some(MessageSender::User),
        Some("agent") => Some(MessageSender::Agent),
        Some("wake") => Some(MessageSender::Wake),
        Some("system") => Some(MessageSender::System),
        Some("compaction") => Some(MessageSender::Compaction),
        Some("mixed") => Some(MessageSender::Mixed),
        _ => None,
    };
    let fact = AuditFact::UserMessage {
        at: event.created_at,
        session_id: id.into(),
        origin_session_id: str_field(&event.fields, "origin_session_id").map(str::to_owned),
        sender,
        tool_call_id: None,
    };
    if let Err(err) = ops.audit.submit(fact, &CancellationToken::new()) {
        tracing::warn!(session_id = id, %err, "committed input audit was not accepted");
    }
}

impl Core {
    pub(super) async fn record_creation(&self, id: &str, meta: &Document) {
        let Some(ops) = &self.bridges.ops else {
            return;
        };
        let Some(creation) = meta.get("creation").and_then(Value::as_object) else {
            return;
        };
        let Some(created_at) =
            str_field(creation, "created_at").and_then(|stamp| stamp.parse().ok())
        else {
            return;
        };
        let entry = CatalogEntry {
            session_id: id.into(),
            created_at,
            parent_session_id: str_field(meta, "parent_session_id").map(str::to_owned),
            forked_from: str_field(meta, "forked_from").map(str::to_owned),
            workspace: str_field(creation, "workspace").map(str::to_owned),
            template_name: str_field(creation, "template_name").map(str::to_owned),
            model_id: str_field(creation, "model_id").map(str::to_owned),
        };
        if let Err(err) = ops.catalog.record(entry, &CancellationToken::new()).await {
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
        check_active_permission(&state, context, state.dream_generation)?;
        Ok(Arc::new(TurnPermission {
            live: Arc::downgrade(&live),
            generation: state.dream_generation,
            context: context.clone(),
        }))
    }

    /// Reads the effective permission at the tool-dispatch boundary of this turn.
    pub fn turn_yolo(&self, context: &RequestContext) -> Result<bool> {
        let live = self.core.live(&context.session_id).ok_or_else(missing)?;
        native::check_current_owner(&live)?;
        let state = live.state.lock().unwrap();
        check_active_permission(&state, context, state.dream_generation)?;
        Ok(state.settings.yolo)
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
