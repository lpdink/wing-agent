use std::{
    collections::HashSet,
    future::Future,
    sync::{Arc, Mutex, OnceLock, Weak},
};

use async_trait::async_trait;
use serde_json::json;

use super::{
    Core, Sessions, State, error, inactive_feedback,
    live::{Bus, Live, ToolRestriction, event},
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
        CancellationToken, Document, ErrorKind, GatewayError, Result,
        agent::{
            Agent, AgentControl, AgentDependencies, AgentSession, AgentSettings, FeedbackAnswer,
        },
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
    pub(super) done_loss: Arc<OnceLock<DoneLossReporter>>,
}

pub struct IntegratedServices {
    pub memory: Option<Arc<dyn crate::boundary::services::MemoryAccess>>,
    pub wake: Arc<dyn WakeEvents>,
    pub ops: Arc<Ops>,
    pub tools: Arc<crate::tools::Tools>,
    pub dream: Arc<DreamService>,
    pub aside_metrics: Arc<agent::aside::Metrics>,
}

impl Native {
    pub(super) fn recover_tool_references(
        &self,
        sid: &str,
        references: &[String],
    ) -> Result<Option<Vec<String>>> {
        let mut names = HashSet::new();
        let mut collision = false;
        let mut usable = Vec::with_capacity(references.len());
        for reference in references {
            match self.tools.resolve(reference) {
                Ok(tool) => {
                    if !names.insert(tool.effective_llm_name().to_owned()) {
                        tracing::warn!(
                            session_id = sid,
                            tool_reference = reference,
                            llm_name = tool.effective_llm_name(),
                            "recorded tools have conflicting LLM bindings"
                        );
                        collision = true;
                    }
                    usable.push(reference.clone());
                }
                Err(err) if matches!(err.kind, ErrorKind::NotFound | ErrorKind::InvalidInput) => {
                    tracing::warn!(
                        session_id = sid,
                        tool_reference = reference,
                        "recorded tool reference is unavailable during recovery"
                    );
                }
                Err(err) => return Err(err),
            }
        }
        Ok((!collision).then_some(usable))
    }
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
            done_loss: Arc::new(OnceLock::new()),
        }),
    );
    let _ = owner.core.set(Arc::downgrade(&sessions.core));
    let _ = tool_bridge.sessions.set(Arc::downgrade(&sessions));
    Ok(sessions)
}

pub(super) type DoneLossReporter = Arc<dyn Fn(&Event) -> Result<()> + Send + Sync>;

impl Sessions {
    /// Connects the Wake loss owner for already durable Done facts rejected before handoff.
    pub fn install_done_loss_reporter(
        &self,
        report: impl Fn(&Event) -> Result<()> + Send + Sync + 'static,
    ) -> Result<()> {
        let native = self
            .core
            .native
            .as_ref()
            .ok_or_else(|| error(ErrorKind::Conflict, "native session owner is required"))?;
        native.done_loss.set(Arc::new(report)).map_err(|_| {
            error(
                ErrorKind::Conflict,
                "Wake Done loss reporter is already installed",
            )
        })
    }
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
        check_current_owner(&live)?;
        let (tool_cancel, permission) = {
            let state = live.state.lock().unwrap();
            state.require_open()?;
            let active = state
                .active
                .as_ref()
                .filter(|active| {
                    active.request == context.request_id
                        && !active.cancel.is_cancelled()
                        && !state.replacing
                })
                .ok_or_else(|| error(ErrorKind::Cancelled, "tool turn is no longer active"))?;
            let (refs, yolo) = state.tool_restriction.as_ref().map_or(
                (&state.settings.tool_refs, state.settings.yolo),
                |restriction| (&restriction.refs, restriction.yolo),
            );
            let definition = &request.definition;
            if !refs.iter().any(|reference| {
                tool_key(reference) == (definition.namespace.as_str(), definition.name.as_str())
            }) {
                return Ok(revoked_tool());
            }
            request.yolo = yolo && (request.yolo || state.apply_permission);
            (
                active.tool_epoch.child_token(),
                Sessions::issue_turn_permission(&live, &state, context)?,
            )
        };
        let execution =
            self.tools
                .execute_with_session_yolo(request, tool_cancel.clone(), permission);
        tokio::pin!(execution);
        let result = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                tool_cancel.cancel();
                execution.await
            }
            result = &mut execution => result,
        };
        match result {
            Err(err)
                if err.kind == ErrorKind::Cancelled
                    && tool_cancel.is_cancelled()
                    && !cancel.is_cancelled() =>
            {
                Ok(revoked_tool())
            }
            result => result,
        }
    }
}

fn revoked_tool() -> ToolOutput {
    ToolOutput {
        content: "Tool permission was revoked.".into(),
        media: Vec::new(),
        success: false,
    }
}

pub(super) fn tool_key(reference: &str) -> (&str, &str) {
    reference.rsplit_once('.').unwrap_or(("default", reference))
}

#[derive(Debug, thiserror::Error)]
#[error("session has no active tool policy to restrict")]
pub(super) struct ActiveRestrictionEnded;

fn removes_tool_permission(old: &AgentSettings, next: &AgentSettings) -> bool {
    (old.yolo && !next.yolo)
        || old.tool_refs.iter().any(|old| {
            !next
                .tool_refs
                .iter()
                .any(|new| tool_key(old) == tool_key(new))
        })
}

fn rotate_tool_epoch(active: &mut super::live::Active) {
    active.tool_epoch.cancel();
    active.tool_epoch = active.cancel.child_token();
}

impl Live {
    pub(super) async fn commit_active_restriction(
        &self,
        context: &crate::boundary::message::RequestContext,
        refs: Option<Vec<String>>,
        yolo: Option<bool>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        if cancel.is_cancelled() {
            return Err(error(ErrorKind::Cancelled, "tool restriction cancelled"));
        }
        self.gate.check_generation(self.stored.generation())?;
        let control = self.control.lock().unwrap().native.clone().ok_or_else(|| {
            error(
                ErrorKind::Conflict,
                "an active tool restriction requires a native session",
            )
        })?;
        let (before, previous) = {
            let state = self.state.lock().unwrap();
            state.require_open()?;
            if context.session_id != self.id()
                || context.request_id.is_empty()
                || yolo == Some(true) && !state.settings.yolo
                || refs.iter().flatten().any(|wanted| {
                    !state
                        .settings
                        .tool_refs
                        .iter()
                        .any(|old| tool_key(wanted) == tool_key(old))
                })
            {
                return Err(error(
                    ErrorKind::InvalidInput,
                    "tool change is not a restriction of this session",
                ));
            }
            if state.replacing || state.tool_restriction.is_some() || state.compact_tool_update {
                return Err(error(
                    ErrorKind::Conflict,
                    "session configuration cannot be restricted",
                ));
            }
            if state
                .active
                .as_ref()
                .is_none_or(|turn| turn.finishing || turn.cancel.is_cancelled())
            {
                return Err(GatewayError {
                    kind: ErrorKind::Conflict,
                    detail: ActiveRestrictionEnded.to_string(),
                    source: Some(ActiveRestrictionEnded.into()),
                });
            }
            (state.meta.clone(), state.settings.clone())
        };
        let mut settings = previous.clone();
        let mut meta = (*before).clone();
        if let Some(refs) = refs {
            meta.insert("tools".into(), json!(refs));
            settings.tool_refs = refs;
        }
        if let Some(yolo) = yolo {
            meta.insert("yolo".into(), json!(yolo));
            settings.yolo = yolo;
        }
        let candidate = control
            .prepare_restriction(&previous, settings.clone(), cancel)
            .await?;
        let _serial = control.lock_owner_settings(cancel).await?;
        use super::operations::configuration::{ToolSettingsIntent, persist_owner_settings};
        let intent =
            ToolSettingsIntent::prepare(self, &before, &meta, &previous, &settings, cancel).await?;
        let provisional = self.begin_settings_restriction(&settings, true);
        let stored = persist_owner_settings(self, intent, &meta, cancel).await;
        self.finish_active_settings(
            provisional,
            stored.is_ok().then_some((meta, settings)),
            yolo.is_some(),
        );
        stored?;
        control.commit_owner_settings(context.clone(), candidate);
        self.notify_list();
        Ok(())
    }

    pub(super) fn begin_settings_restriction(
        &self,
        settings: &AgentSettings,
        provisional: bool,
    ) -> bool {
        let mut state = self.state.lock().unwrap();
        if !provisional || !removes_tool_permission(&state.settings, settings) {
            return false;
        }
        let refs = state
            .settings
            .tool_refs
            .iter()
            .filter(|old| {
                settings
                    .tool_refs
                    .iter()
                    .any(|new| tool_key(old) == tool_key(new))
            })
            .cloned()
            .collect();
        state.tool_restriction = Some(ToolRestriction {
            refs,
            yolo: state.settings.yolo && settings.yolo,
        });
        if let Some(active) = &mut state.active {
            rotate_tool_epoch(active);
        }
        true
    }

    pub(super) fn finish_active_settings(
        &self,
        provisional: bool,
        installed: Option<(Document, AgentSettings)>,
        yolo_changed: bool,
    ) {
        let mut state = self.state.lock().unwrap();
        state.tool_restriction = None;
        if let Some((meta, settings)) = installed {
            if !provisional
                && removes_tool_permission(&state.settings, &settings)
                && let Some(active) = &mut state.active
            {
                rotate_tool_epoch(active);
            }
            if yolo_changed {
                state.apply_permission = false;
            }
            if let Some(dream) = self.dream_session_at(state.dream_generation) {
                dream.leave_idle();
            }
            state.meta = Arc::new(meta);
            state.settings = settings;
            state.dream_source = None;
            state.revision = state.revision.wrapping_add(1);
        }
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
    rejected_roots: Vec<String>,
    stats: Option<Document>,
}

impl OpenedAgent {
    pub(super) fn install_projection(&self, state: &mut State) {
        state.dream_generation = state.dream_generation.wrapping_add(1);
        state.dream_source = None;
        self.hydration.apply(state);
        if self.control.native.is_some()
            && self.hydration.tip.is_none()
            && let Ok(snapshot) = self.control.port.request_snapshot()
        {
            let model_tip = snapshot
                .prefix
                .messages
                .iter()
                .rev()
                .find_map(|message| message.uuid.as_deref());
            state.tip = state.history.resolve_tip(state.tip.as_deref(), model_tip);
        }
    }
}

impl Hydration {
    fn apply(&self, state: &mut State) {
        state.history.reject_roots(&self.rejected_roots);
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
    static ACTIVE_OWNER: (Arc<Bus>, u64);
}

pub(super) fn check_current_owner(live: &super::Live) -> Result<()> {
    let generation = live.state.lock().unwrap().dream_generation;
    if ACTIVE_OWNER
        .try_with(|(owner, expected)| Arc::ptr_eq(owner, &live.bus) && generation == *expected)
        .unwrap_or(false)
    {
        Ok(())
    } else {
        Err(error(
            ErrorKind::HistoryChanged,
            "session owner is no longer installed",
        ))
    }
}

pub(super) async fn with_owner<T>(live: &super::Live, future: impl Future<Output = T>) -> T {
    let generation = live.state.lock().unwrap().dream_generation;
    ACTIVE_OWNER
        .scope((live.bus.clone(), generation), future)
        .await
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
            .filter(|live| check_current_owner(live).is_ok())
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

    async fn read_confirmed_tail(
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
        if state.sanitize_history {
            return Ok(TailUpdate::Reopen);
        }
        Ok(state
            .history
            .confirmed_tail(rows, tip, state.tip.as_deref()))
    }

    async fn record_compaction_recovery(
        &self,
        id: &str,
        tip: Option<&str>,
        rejected_roots: &[String],
    ) -> Result<()> {
        if Self::during_open(id, |opening| {
            opening.tip = Some(tip.map(str::to_owned));
            opening.rejected_roots.extend_from_slice(rejected_roots);
        }) {
            return Ok(());
        }
        let live = self.live(id)?;
        let history = live.state.lock().unwrap().history.clone();
        if history.needs_payloads(tip) {
            let records = live.log.physical_records(live.stop.child_token()).await?;
            history.restore_payloads(tip, records).await?;
        }
        let mut state = live.state.lock().unwrap();
        history.reject_roots(rejected_roots);
        if tip.is_some_and(|tip| history.is_rejected(tip)) {
            state.sanitize_history = true;
            state.tip = history.latest_visible_tip();
            return Err(error(
                ErrorKind::HistoryChanged,
                "agent history tip belongs to a rejected branch",
            ));
        }
        state.tip = tip.map(str::to_owned);
        Ok(())
    }

    fn refresh_history(&self, cut: RefreshCut) -> Result<()> {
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
        self.read_confirmed_tail(id, rows, tip, cancel).await
    }

    async fn recovered_compaction(
        &self,
        id: &str,
        tip: Option<&str>,
        rejected_roots: &[String],
    ) -> Result<()> {
        self.record_compaction_recovery(id, tip, rejected_roots)
            .await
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
        self.refresh_history(cut)
    }
}

#[cfg(test)]
mod tests;
