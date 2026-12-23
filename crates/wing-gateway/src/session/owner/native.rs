use std::{
    future::Future,
    sync::{Arc, Mutex, OnceLock, Weak},
};

use async_trait::async_trait;
use serde_json::json;

use super::{
    Core, Sessions, State, error, inactive_feedback,
    live::{Bus, event},
    metadata::object,
};
use crate::{
    agent::{
        self, Factory, SessionControl,
        compact::{
            CompactionSignal, ContextStats, HistoryOwner, RefreshCause, RefreshCut, TailUpdate,
        },
    },
    boundary::{
        CancellationToken, Document, ErrorKind, Result,
        agent::{Agent, AgentControl, AgentDependencies, AgentSession, FeedbackAnswer},
        event::{Audience, Event, EventSink},
        services::WakeEvents,
        session::SessionDependencies,
        tools::{ToolExecutor, ToolOutput, ToolRequest},
    },
    config::RuntimeConfigSource,
    services::{
        dream::DreamService,
        ops::{AuditFact, Ops},
    },
    storage::Storage,
};

use super::{SessionBridges, build};

pub(super) struct Native {
    pub(super) agents: Arc<Factory>,
    pub(super) storage: Arc<Storage>,
    pub(super) tools: Arc<dyn crate::boundary::tools::ToolExecutor>,
    dream: Arc<DreamService>,
}

pub struct IntegratedServices {
    pub memory: Option<Arc<dyn crate::boundary::services::MemoryAccess>>,
    pub wake: Arc<dyn WakeEvents>,
    pub ops: Arc<Ops>,
    pub tools: Arc<crate::tools::Tools>,
    pub dream: Arc<DreamService>,
    pub aside_metrics: Arc<agent::aside::Metrics>,
}

pub fn new_integrated(
    storage: Arc<Storage>,
    config: Arc<RuntimeConfigSource>,
    mut agent: AgentDependencies,
    services: IntegratedServices,
) -> Result<Arc<Sessions>> {
    let IntegratedServices {
        memory,
        wake,
        ops,
        tools,
        dream,
        aside_metrics,
    } = services;
    let owner = Arc::new(Owner {
        core: OnceLock::new(),
        ops: ops.clone(),
    });
    let tool_bridge = Arc::new(SessionTools {
        tools,
        sessions: OnceLock::new(),
    });
    agent.tools = tool_bridge.clone();
    let source = agent.config.clone();
    let cache = agent.cache.clone();
    let agents = agent::new_staged(agent, config.clone(), owner.clone(), aside_metrics);
    let deps = SessionDependencies {
        file_store: storage.file.clone(),
        memory_store: storage.memory.clone(),
        config: source,
        agents: agents.clone(),
        memory,
        cache,
        wake,
    };
    let sessions = build(
        deps,
        SessionBridges {
            config: None,
            ops: Some(ops),
            feedback: None,
        },
        Some(Native {
            agents,
            storage,
            tools: tool_bridge.clone(),
            dream,
        }),
    );
    let _ = owner.core.set(Arc::downgrade(&sessions.core));
    let _ = tool_bridge.sessions.set(Arc::downgrade(&sessions));
    Ok(sessions)
}

struct SessionTools {
    tools: Arc<crate::tools::Tools>,
    sessions: OnceLock<Weak<Sessions>>,
}

#[async_trait]
impl ToolExecutor for SessionTools {
    fn resolve(&self, reference: &str) -> Result<crate::boundary::model::ToolDefinition> {
        self.tools.resolve(reference)
    }

    async fn execute(
        &self,
        mut request: ToolRequest,
        cancel: CancellationToken,
    ) -> Result<ToolOutput> {
        let sessions =
            self.sessions.get().and_then(Weak::upgrade).ok_or_else(|| {
                error(ErrorKind::Unavailable, "tool session owner is unavailable")
            })?;
        let context = &request.context;
        let live = sessions
            .core
            .live(&context.session_id)
            .ok_or_else(|| error(ErrorKind::Unavailable, "tool session is no longer live"))?;
        {
            let state = live.state.lock().unwrap();
            if !state.active.as_ref().is_some_and(|active| {
                active.request == context.request_id && !active.cancel.is_cancelled()
            }) {
                return Err(error(ErrorKind::Cancelled, "tool turn is no longer active"));
            }
            request.yolo = state.settings.yolo;
        }
        self.tools
            .execute_with_session_yolo(request, cancel, sessions)
            .await
    }
}

struct DreamEvents(Weak<dyn EventSink>);

impl EventSink for DreamEvents {
    fn publish(&self, audience: Audience, event: Event) -> Result<()> {
        self.0
            .upgrade()
            .ok_or_else(|| error(ErrorKind::Cancelled, "Dream session event owner closed"))?
            .publish(audience, event)
    }
}

pub(super) fn attach_dream(
    service: &Arc<DreamService>,
    control: &Arc<SessionControl>,
    session_id: String,
    file_backed: bool,
    files: Arc<dyn crate::boundary::storage::SessionFiles>,
    events: Weak<dyn EventSink>,
) {
    let snapshot = Arc::downgrade(control);
    if let Some(dream) = service.session(
        session_id,
        file_backed,
        Arc::new(DreamEvents(events)),
        move || {
            snapshot
                .upgrade()
                .ok_or_else(|| error(ErrorKind::Unavailable, "Dream agent generation is closed"))?
                .dream_snapshot(files.clone())
        },
    ) {
        let _ = control.dream.set(Arc::new(dream));
    }
}

pub(super) struct OpenedAgent {
    pub(super) agent: Box<dyn Agent>,
    pub(super) control: InstalledControl,
    hydration: Hydration,
}

#[derive(Clone)]
pub(super) struct InstalledControl {
    pub(super) port: Arc<dyn AgentControl>,
    pub(super) native: Option<Arc<SessionControl>>,
}

pub(super) fn answer(
    control: &SessionControl,
    answer: FeedbackAnswer,
    delivered: impl FnOnce(),
    cancel: &CancellationToken,
) -> Result<()> {
    control
        .prepare_answer(answer, cancel)
        .and_then(|claim| {
            claim.commit_after(|_| {
                delivered();
                Ok(())
            })
        })
        .map_err(|err| {
            if err.kind == ErrorKind::InvalidInput {
                inactive_feedback()
            } else {
                err
            }
        })
}

#[derive(Default)]
struct Hydration {
    tip: Option<Option<String>>,
    stats: Option<Document>,
}

impl OpenedAgent {
    pub(super) fn install_projection(&self, state: &mut State) {
        self.hydration.apply(state);
    }
}

impl Hydration {
    fn apply(&self, state: &mut State) {
        if let Some(tip) = &self.tip {
            state.tip.clone_from(tip);
        }
        if let Some(stats) = &self.stats {
            state.stats.clone_from(stats);
        }
    }
}

tokio::task_local! {
    static OPENING: (String, Mutex<Hydration>);
    static ACTIVE_OWNER: Arc<Bus>;
}

pub(super) async fn with_owner<T>(live: &super::Live, future: impl Future<Output = T>) -> T {
    ACTIVE_OWNER.scope(live.bus.clone(), future).await
}

impl Core {
    pub(super) async fn open_agent(
        &self,
        session: AgentSession,
        file_backed: bool,
        cancel: &CancellationToken,
    ) -> Result<OpenedAgent> {
        let (agent, native, hydration) = if let Some(native) = &self.native {
            OPENING
                .scope((session.session_id.clone(), Mutex::default()), async {
                    let files = session.files.clone();
                    let events = Arc::downgrade(&session.events);
                    let session_id = session.session_id.clone();
                    let runtime = native.agents.open_controlled(session, cancel).await?;
                    let control = runtime.session_control();
                    attach_dream(
                        &native.dream,
                        &control,
                        session_id,
                        file_backed,
                        files,
                        events,
                    );
                    let hydration =
                        OPENING.with(|(_, value)| std::mem::take(&mut *value.lock().unwrap()));
                    Ok::<_, crate::boundary::GatewayError>((
                        Box::new(runtime) as Box<dyn Agent>,
                        Some(control),
                        hydration,
                    ))
                })
                .await?
        } else {
            (
                self.deps.agents.open(session, cancel).await?,
                None,
                Hydration::default(),
            )
        };
        let control = InstalledControl {
            port: agent.control(),
            native,
        };
        Ok(OpenedAgent {
            agent,
            control,
            hydration,
        })
    }
}

struct Owner {
    core: OnceLock<Weak<Core>>,
    ops: Arc<Ops>,
}

impl Owner {
    fn live(&self, id: &str) -> Result<Arc<super::Live>> {
        self.core
            .get()
            .and_then(Weak::upgrade)
            .and_then(|core| core.live(id))
            .filter(|live| {
                ACTIVE_OWNER
                    .try_with(|owner| Arc::ptr_eq(owner, &live.bus))
                    .unwrap_or(false)
            })
            .ok_or_else(|| {
                error(
                    ErrorKind::HistoryChanged,
                    "session history owner is no longer installed",
                )
            })
    }

    fn during_open(id: &str, apply: impl FnOnce(&mut Hydration)) -> bool {
        OPENING
            .try_with(|(opening, hydration)| {
                if opening != id {
                    return false;
                }
                apply(&mut hydration.lock().unwrap());
                true
            })
            .unwrap_or(false)
    }
}

fn stats(value: &ContextStats) -> Document {
    object(json!({
        "message_count": value.message_count, "total_tokens": value.total_tokens,
        "context_window_tokens": value.context_window_tokens, "system_prompt_parts": [],
    }))
}

#[async_trait]
impl HistoryOwner for Owner {
    async fn confirmed_tail(
        &self,
        id: &str,
        rows: usize,
        tip: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<TailUpdate> {
        if cancel.is_cancelled() {
            return Err(error(ErrorKind::Cancelled, "session tail read cancelled"));
        }
        let live = self.live(id)?;
        live.stored
            .store
            .open_log(&live.stored.entry, cancel)
            .await?;
        let state = live.state.lock().unwrap();
        if state.fenced {
            return Err(error(
                ErrorKind::WriteUncertain,
                "session history requires recovery",
            ));
        }
        Ok(state
            .history
            .confirmed_tail(rows, tip, state.tip.as_deref()))
    }

    async fn recovered_compaction(
        &self,
        id: &str,
        tip: Option<&str>,
        _rejected_roots: &[String],
    ) -> Result<()> {
        if Self::during_open(id, |opening| opening.tip = Some(tip.map(str::to_owned))) {
            return Ok(());
        }
        let live = self.live(id)?;
        live.state.lock().unwrap().tip = tip.map(str::to_owned);
        Ok(())
    }

    fn context_opened(&self, id: &str, value: &ContextStats) {
        if !Self::during_open(id, |opening| opening.stats = Some(stats(value)))
            && let Ok(live) = self.live(id)
        {
            live.state.lock().unwrap().stats = stats(value);
        }
    }

    fn generation_retry(&self, exhausted: bool) {
        if exhausted {
            self.ops.metrics.llm_failed("invalid_generation");
        } else {
            self.ops.metrics.llm_retry("generation");
        }
    }

    fn compaction_observed(&self, id: &str, mode: &'static str, signal: CompactionSignal<'_>) {
        let automatic = mode != "manual";
        let metrics = &self.ops.metrics;
        match signal {
            CompactionSignal::Started => metrics.compaction_started(automatic),
            CompactionSignal::Generation {
                outcome,
                elapsed,
                usage,
            } => metrics.compaction_generation(automatic, outcome, elapsed, usage),
            CompactionSignal::Output(format) => metrics.compaction_output(automatic, format),
            CompactionSignal::Finished(outcome) => metrics.compaction_finished(automatic, outcome),
            CompactionSignal::Applied {
                model,
                original_tokens: Some(original_tokens),
                compressed_tokens: Some(compressed_tokens),
            } if !automatic => {
                let fact = AuditFact::Compaction {
                    at: chrono::Local::now().naive_local(),
                    session_id: id.into(),
                    model: Some(model.into()),
                    original_tokens,
                    compressed_tokens,
                };
                if let Err(error) = self.ops.audit.submit(fact, &CancellationToken::new()) {
                    tracing::warn!(session_id = id, %error, "committed compaction audit was not accepted");
                }
            }
            CompactionSignal::Applied { .. } => {}
        }
    }

    async fn refresh(&self, cut: RefreshCut) -> Result<()> {
        let live = self.live(&cut.context.session_id)?;
        let mut state = live.state.lock().unwrap();
        if state.tip != cut.confirmed_tip
            || state.fenced
            || cut
                .committed_input_ids
                .iter()
                .any(|id| state.pending.contains_key(id))
        {
            live.bus.subscribers.retire_lagged();
            return Err(error(
                ErrorKind::HistoryChanged,
                "session refresh cut does not match confirmed history",
            ));
        }
        if let RefreshCause::ProviderRetry { reset, .. } = cut.cause {
            if state
                .active
                .as_ref()
                .is_none_or(|active| active.request != cut.context.request_id)
            {
                live.bus.subscribers.retire_lagged();
                return Err(error(
                    ErrorKind::HistoryChanged,
                    "session refresh does not match the active turn",
                ));
            }
            if reset <= state.draft_reset {
                return Ok(());
            }
            state.draft_reset = reset;
        }
        state.clear_stream();
        state.stats = stats(&cut.stats);
        state.revision = state.revision.wrapping_add(1);
        live.bus.refresh(
            &Audience::Session,
            &state,
            event(
                live.id(),
                &cut.context.request_id,
                "session_history_refreshed",
                Document::new(),
                false,
            ),
        );
        Ok(())
    }
}
