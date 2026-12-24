//! Session-owned agent turn execution and model request projection.

pub mod aside;
pub mod compact;
mod configuration;
mod control;
mod history;
mod prompt;
mod spill;
mod stream;
mod tool_schema;
mod tools;

pub(crate) use configuration::PreparedOwnerSettings;
pub use configuration::{
    ConfigurationCommitted, ConfigurationReceipt, ConfigurationUpdate, InstalledConfiguration,
    InstalledResources, ToolChangeUncertain,
};
pub use control::{AnswerClaim, SessionControl};

use std::{
    path::Path,
    sync::{Arc, Mutex, Weak},
};

use async_trait::async_trait;
use serde_json::{Value, json};
use tokio::{sync::Semaphore, time::Instant};

use crate::boundary::{
    CancellationToken, Document, ErrorKind, GatewayError, Result,
    agent::{
        Agent, AgentControl, AgentDependencies, AgentFactory, AgentRequestSnapshot, AgentSession,
        AgentSettings, AsideRequest, SteerDisposition, TurnInput, TurnOutcome,
    },
    config::{ModelBinding, ResourceSource},
    message::{InboundMessage, MessageSender, RequestContext},
    model::{ModelMessage, RequestSnapshot, ToolCall, ToolDefinition},
    provider::Usage,
    services::MemoryAccess,
    storage::SessionFiles,
};

use self::{
    history::{
        Append, Hydrated, Journal, Space, blocks_value, compute, decode_message, document_bytes,
        event, event_payload, event_record, hydrate, identified, media_value, message_record,
        object, usage_document,
    },
    stream::{Generated, Generation},
    tools::Execution,
};

const MAX_TOOL_DEFINITIONS: usize = 512;
const MAX_INPUT_BYTES: usize = 16 * 1024 * 1024;
const MAX_INPUTS: usize = 1024;

type PromptResources = Arc<dyn ResourceSource<Resources = crate::config::Resources>>;

pub fn new(deps: AgentDependencies) -> Result<Arc<dyn AgentFactory>> {
    Ok(Arc::new(Factory::new(deps, None, Arc::default())))
}

/// Wires the session owner, booted configuration service and process-wide aside metrics.
pub fn new_integrated(
    deps: AgentDependencies,
    config: Arc<crate::config::ConfigService>,
    owner: Arc<dyn compact::HistoryOwner>,
    aside_metrics: Arc<aside::Metrics>,
) -> Result<Arc<Factory>> {
    let mut factory = Factory::new(deps, Some(config), aside_metrics);
    factory.owner = Some(owner);
    Ok(Arc::new(factory))
}

pub(crate) fn new_staged(
    deps: AgentDependencies,
    source: Arc<crate::config::RuntimeConfigSource>,
    owner: Arc<dyn compact::HistoryOwner>,
    aside_metrics: Arc<aside::Metrics>,
) -> Arc<Factory> {
    let mut factory = Factory::new(deps, None, aside_metrics);
    factory.resources = Some(source);
    factory.owner = Some(owner);
    factory.reload_resources_explicitly = true;
    Arc::new(factory)
}

#[cfg(test)]
fn with_resources(deps: AgentDependencies, resources: PromptResources) -> Arc<dyn AgentFactory> {
    let mut factory = Factory::new(deps, None, Arc::default());
    factory.resources = Some(resources);
    Arc::new(factory)
}

#[derive(Clone)]
pub struct Factory {
    deps: Arc<AgentDependencies>,
    workers: Arc<Semaphore>,
    resources: Option<PromptResources>,
    reload_resources_explicitly: bool,
    config_service: Option<Weak<crate::config::ConfigService>>,
    owner: Option<Arc<dyn compact::HistoryOwner>>,
    asides: Arc<aside::Admission>,
    aside_metrics: Arc<aside::Metrics>,
}

struct ResourceRefresh {
    factory: Factory,
    state: Mutex<ResourceState>,
}

struct ResourceState {
    settings: AgentSettings,
    revision: u64,
    prepared: Option<Arc<(prompt::Prompt, bool)>>,
}

impl ResourceRefresh {
    fn new(factory: Factory, settings: AgentSettings) -> Self {
        Self {
            factory,
            state: Mutex::new(ResourceState {
                settings,
                revision: 0,
                prepared: None,
            }),
        }
    }

    fn reset(&self, settings: AgentSettings) {
        let mut state = self.state.lock().unwrap();
        state.settings = settings;
        state.revision = state.revision.wrapping_add(1);
        state.prepared = None;
    }

    async fn prepare(&self, cancel: &CancellationToken) -> Result<()> {
        check_cancel(cancel)?;
        let (settings, revision) = {
            let state = self.state.lock().unwrap();
            (state.settings.clone(), state.revision)
        };
        let config = self.factory.deps.config.latest_snapshot()?;
        let generation = config.generation_id();
        let prompt = self
            .factory
            .load_prompt(&settings, generation, cancel)
            .await?;
        self.factory.check_generation(generation)?;
        check_cancel(cancel)?;
        let mut state = self.state.lock().unwrap();
        if state.revision != revision {
            return Err(GatewayError::new(
                ErrorKind::Conflict,
                "session settings changed during resource refresh",
            ));
        }
        state.prepared = Some(Arc::new((prompt, prompt::steer(config.as_ref()))));
        Ok(())
    }

    fn prepared(&self) -> Option<Arc<(prompt::Prompt, bool)>> {
        self.state.lock().unwrap().prepared.clone()
    }

    fn finish(&self, prepared: &Arc<(prompt::Prompt, bool)>) -> bool {
        let mut state = self.state.lock().unwrap();
        if state
            .prepared
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, prepared))
        {
            state.prepared = None;
            return true;
        }
        false
    }
}

impl Factory {
    fn new(
        deps: AgentDependencies,
        config_service: Option<Arc<crate::config::ConfigService>>,
        aside_metrics: Arc<aside::Metrics>,
    ) -> Self {
        Self {
            deps: Arc::new(deps),
            workers: Arc::new(Semaphore::new(2)),
            resources: None,
            reload_resources_explicitly: false,
            config_service: config_service.as_ref().map(Arc::downgrade),
            owner: None,
            asides: Arc::default(),
            aside_metrics,
        }
    }
}

pub struct Runtime {
    factory: Factory,
    control: Arc<SessionControl>,
    journal: Arc<Journal>,
    settings: Arc<AgentSettings>,
    files: Arc<dyn SessionFiles>,
    memory: Option<Arc<dyn MemoryAccess>>,
    tools: Arc<[ToolDefinition]>,
    declared_tools: Arc<[ToolDefinition]>,
    prompt: prompt::Prompt,
    steer: bool,
    reload: bool,
    fenced: bool,
    draft_reset: u64,
    provider_attempt: Option<u32>,
    request_blocked: bool,
    pending_tool_pair: Option<PendingToolPair>,
    window: compact::Window,
    compaction: compact::Compaction,
}

#[async_trait]
impl AgentFactory for Factory {
    async fn open(
        &self,
        session: AgentSession,
        cancel: &CancellationToken,
    ) -> Result<Box<dyn Agent>> {
        Ok(Box::new(self.open_controlled(session, cancel).await?))
    }

    async fn aside(&self, request: AsideRequest, cancel: CancellationToken) -> Result<Document> {
        aside::run(self, request, cancel).await
    }
}

impl Factory {
    /// Opens the single writer and exposes the typed session control boundary to S3.
    pub async fn open_controlled(
        &self,
        session: AgentSession,
        cancel: &CancellationToken,
    ) -> Result<Runtime> {
        self.open_runtime(session, self.owner.clone(), cancel).await
    }

    async fn open_runtime(
        &self,
        session: AgentSession,
        owner: Option<Arc<dyn compact::HistoryOwner>>,
        cancel: &CancellationToken,
    ) -> Result<Runtime> {
        check_cancel(cancel)?;
        let (config, generation) = self.configuration()?;
        self.check_provider(
            config.as_ref(),
            &session.settings.model.provider_name,
            cancel,
        )
        .await?;
        let steer = prompt::steer(config.as_ref());
        let tools = self.resolve_tools(&session.settings)?;
        let prompt = self
            .load_prompt(&session.settings, generation, cancel)
            .await?;
        self.check_generation(generation)?;
        check_cancel(cancel)?;
        let history = hydrate(session.history.as_ref(), &self.workers, cancel).await?;
        let mut runtime = Runtime {
            factory: self.clone(),
            control: Arc::new(SessionControl {
                session_id: session.session_id,
                resources: Some(ResourceRefresh::new(self.clone(), session.settings.clone())),
                ..SessionControl::default()
            }),
            journal: Arc::new(Journal::new(
                session.history,
                session.events,
                self.workers.clone(),
                &history,
            )),
            settings: Arc::new(session.settings),
            files: session.files,
            memory: session.memory,
            declared_tools: tools.clone(),
            tools,
            prompt,
            steer,
            reload: false,
            fenced: false,
            draft_reset: 0,
            provider_attempt: None,
            request_blocked: false,
            pending_tool_pair: None,
            window: compact::Window::default(),
            compaction: compact::Compaction::with_owner(owner),
        };
        runtime.install_history(history, cancel).await?;
        self.check_generation(generation)?;
        check_cancel(cancel)?;
        runtime.report_context_opened();
        Ok(runtime)
    }

    fn resolve_tools(&self, settings: &AgentSettings) -> Result<Arc<[ToolDefinition]>> {
        if settings.tool_refs.len() > MAX_TOOL_DEFINITIONS {
            return Err(GatewayError::new(
                ErrorKind::Overloaded,
                "agent tool selection exceeds its limit",
            ));
        }
        let mut tools =
            crate::config::resolve_tools(self.deps.tools.as_ref(), &settings.tool_refs)?;
        tools.sort_by(|a, b| a.effective_llm_name().cmp(b.effective_llm_name()));
        Ok(tools.into())
    }
}

#[async_trait]
impl Agent for Runtime {
    fn control(&self) -> Arc<dyn AgentControl> {
        self.control.clone()
    }

    async fn configure(
        &mut self,
        settings: AgentSettings,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.apply_configuration(
            RequestContext {
                session_id: self.control.session_id.clone(),
                request_id: String::new(),
                client_id: None,
            },
            ConfigurationUpdate::Settings {
                settings: Box::new(settings),
                rebind_tools: false,
            },
            true,
            cancel,
        )
        .await
    }

    async fn apply_resource_refresh(&mut self, cancel: &CancellationToken) -> Result<()> {
        self.apply_prepared_resources(cancel).await
    }

    async fn run_turn(
        &mut self,
        mut input: TurnInput,
        cancel: CancellationToken,
    ) -> Result<TurnOutcome> {
        self.check_not_fenced()?;
        if input.context.session_id != self.control.session_id {
            return Err(GatewayError::new(
                ErrorKind::InvalidInput,
                "turn session does not match agent",
            ));
        }
        if self.pending_tool_pair.is_some()
            || self.reload
            || self.compaction.owner.is_some()
            || self.control.has_prepared_resources()
        {
            let reload = async {
                check_cancel(&cancel)?;
                if self.pending_tool_pair.is_some() {
                    self.recover_tool_pair(&input.context, &cancel).await?;
                } else if self.reload || self.compaction.owner.is_some() {
                    self.reconcile_history(&input.context, &cancel).await?;
                }
                self.apply_prepared_resources(&cancel).await?;
                check_cancel(&cancel)
            }
            .await;
            if let Err(error) = reload {
                if error.kind == ErrorKind::WriteUncertain {
                    self.fence();
                } else {
                    self.report_unwritten_input(&input, &error, &cancel);
                }
                if error.kind == ErrorKind::Cancelled && cancel.is_cancelled() {
                    if let Err(error) = self.stop_compaction(&input.context, true).await {
                        self.publish_failure(&input.context, &error);
                    }
                    return self.interrupted();
                }
                self.publish_failure(&input.context, &error);
                return Err(error);
            }
            self.reload = false;
        }
        let mut turn = Turn {
            rounds: 0,
            start: Instant::now(),
            usage: TurnUsage::default(),
            result: String::new(),
        };
        let context = input.context.clone();
        let work = self.run(&mut input, &mut turn, &cancel).await;
        self.control.set_progress(None);
        if cancel.is_cancelled()
            && let Err(error) = self.stop_compaction(&context, true).await
        {
            self.publish_failure(&context, &error);
        }
        match work {
            Ok(End::Interrupted) => self.interrupted(),
            Ok(End::FailedProvider(error)) => {
                self.settle(&context, turn, "error_during_execution", Some(error.detail))
                    .await
            }
            Ok(End::Success) => self.settle(&context, turn, "success", None).await,
            Ok(End::MaxTurns) => {
                let limit = self.settings.max_turns.unwrap_or_default();
                self.settle(
                    &context,
                    turn,
                    "error_max_turns",
                    Some(format!("Reached max turns limit: {limit}")),
                )
                .await
            }
            Err(error) if error.kind == ErrorKind::Cancelled && cancel.is_cancelled() => {
                self.interrupted()
            }
            Err(error) if error.kind == ErrorKind::WriteUncertain => {
                self.fence();
                self.publish_failure(&context, &error);
                Err(error)
            }
            Err(error) if cancel.is_cancelled() => {
                self.publish_failure(&context, &error);
                self.interrupted()
            }
            Err(error) if error.kind == ErrorKind::Lagged => {
                self.reload = true;
                self.publish_failure(&context, &error);
                Err(error)
            }
            Err(error) => {
                tracing::warn!(kind = ?error.kind, "agent turn failed");
                self.settle(&context, turn, "error_during_execution", Some(error.detail))
                    .await
            }
        }
    }

    async fn compact(
        &mut self,
        context: RequestContext,
        instruction: Option<String>,
        cancel: CancellationToken,
    ) -> Result<Document> {
        let result = async {
            self.take_configuration(true).await?;
            self.recover_tool_pair(&context, &cancel).await?;
            self.apply_prepared_resources(&cancel).await?;
            self.manual_compact(&context, instruction, &cancel).await
        }
        .await;
        match result {
            Err(error) if error.kind == ErrorKind::Cancelled => Err(GatewayError::new(
                ErrorKind::Conflict,
                "compaction interrupted",
            )),
            Err(error) if error.kind == ErrorKind::WriteUncertain => {
                self.fence();
                self.publish_failure(&context, &error);
                Err(error)
            }
            other => other,
        }
    }

    async fn close(mut self: Box<Self>) -> Result<()> {
        if let Some(dream) = self.control.dream.get() {
            dream.close().await;
        }
        self.control.updates.close();
        self.control.clear_request();
        self.control.set_progress(None);
        let context = RequestContext {
            session_id: self.control.session_id.clone(),
            request_id: String::new(),
            client_id: None,
        };
        self.stop_compaction(&context, false).await?;
        if let Some(pair) = &self.pending_tool_pair {
            let error =
                pair.pending_error("session closed before the tool result could be confirmed");
            self.publish_failure(&pair.context, &error);
            return Err(error);
        }
        Ok(())
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        self.control.updates.close();
        self.control.clear_request();
        self.control.set_progress(None);
    }
}

#[derive(Default)]
struct TurnUsage {
    input: u64,
    output: u64,
    cached: u64,
}

struct Turn {
    rounds: u64,
    start: Instant,
    usage: TurnUsage,
    result: String,
}

impl Turn {
    fn record_usage(&mut self, usage: Option<&Usage>) {
        if let Some(usage) = usage {
            self.usage.input = self.usage.input.saturating_add(usage.prompt_tokens);
            self.usage.output = self.usage.output.saturating_add(usage.completion_tokens);
            self.usage.cached = self.usage.cached.saturating_add(usage.cached_tokens);
        }
    }
}

enum End {
    Success,
    MaxTurns,
    Interrupted,
    FailedProvider(GatewayError),
}

impl Runtime {
    pub fn session_control(&self) -> Arc<SessionControl> {
        self.control.clone()
    }

    fn fence(&mut self) {
        self.fenced = true;
        self.control.clear_request();
        self.control.updates.close();
    }

    fn check_not_fenced(&self) -> Result<()> {
        if self.fenced {
            return Err(GatewayError::new(
                ErrorKind::WriteUncertain,
                "agent requires recovery after an uncertain history write",
            ));
        }
        Ok(())
    }

    fn interrupted(&mut self) -> Result<TurnOutcome> {
        self.reload = true;
        Ok(TurnOutcome::Interrupted)
    }

    async fn install_history(
        &mut self,
        history: Hydrated,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.install_compaction_state(history, cancel).await
    }

    fn install_prefix(&self, messages: Arc<[ModelMessage]>) {
        self.control.set_request(
            AgentRequestSnapshot {
                prefix: RequestSnapshot {
                    messages,
                    tools: self.declared_tools.clone(),
                    cache_parts: self.prompt.parts.clone(),
                },
                model: self.settings.model.clone(),
                thinking: self.settings.thinking,
                reasoning_effort: self.settings.reasoning_effort.clone(),
            },
            InstalledConfiguration {
                settings: self.settings.clone(),
                resources: self.prompt.resources.clone(),
                executable_tools: self.tools.clone(),
            },
            self.request_blocked || self.pending_tool_pair.is_some(),
        );
    }

    fn can_call(&self, turns: u64) -> bool {
        self.settings
            .max_turns
            .is_none_or(|limit| turns < limit.max(0) as u64)
    }

    async fn run(
        &mut self,
        input: &mut TurnInput,
        turn: &mut Turn,
        cancel: &CancellationToken,
    ) -> Result<End> {
        if let Err(error) = self.take_configuration(false).await {
            self.report_unwritten_input(input, &error, cancel);
            return Err(error);
        }
        let initial = match self
            .commit_input(&input.context, &input.messages, true, cancel)
            .await
        {
            Ok(initial) => initial,
            Err(error) => {
                self.report_unwritten_input(input, &error, cancel);
                return Err(error);
            }
        };
        let mut just_compacted = self.publish_input(&input.context, initial).await?;
        input.messages.clear();
        let context = input.context.clone();
        let mut overflow_recovered = false;
        loop {
            if cancel.is_cancelled() {
                return Ok(End::Interrupted);
            }
            self.take_configuration(false).await?;
            if !self.can_call(turn.rounds) {
                return Ok(End::MaxTurns);
            }
            let generated = match self
                .generate_validated(&context, turn, std::mem::take(&mut just_compacted), cancel)
                .await
            {
                Err(error) if !overflow_recovered && compact::is_context_overflow(&error) => {
                    match self.recover_overflow(&context, cancel).await {
                        Ok(true) => {
                            overflow_recovered = true;
                            just_compacted = true;
                            continue;
                        }
                        Ok(false) => return Err(error),
                        Err(recovery)
                            if matches!(
                                recovery.kind,
                                ErrorKind::Cancelled
                                    | ErrorKind::WriteUncertain
                                    | ErrorKind::Lagged
                            ) =>
                        {
                            return Err(recovery);
                        }
                        Err(recovery) => {
                            return Err(GatewayError::new(
                                error.kind,
                                format!("{error}; context recovery failed: {recovery}"),
                            ));
                        }
                    }
                }
                Err(error) if compact::is_context_overflow(&error) => {
                    self.discard_terminal_draft(&context, self.provider_attempt)
                        .await;
                    return Err(error);
                }
                other => other?,
            };
            let mut generation_settings = self.settings.clone();
            let called_model = match &generated {
                Generation::Complete(generated) => generated.model.as_ref(),
                Generation::Interrupted { partial, .. } => partial.model.as_ref(),
                _ => None,
            };
            if let Some(model) = called_model {
                Arc::make_mut(&mut generation_settings).model = model.clone();
            }
            let generated = match generated {
                Generation::Complete(generated) => generated,
                Generation::Interrupted {
                    partial,
                    terminal_error,
                } => {
                    if terminal_error.is_some() {
                        turn.record_usage(partial.usage.as_ref());
                    }
                    if !partial.blocks.is_empty() {
                        let mut assistant = self
                            .prepare_assistant(&context, partial, &generation_settings)
                            .await?;
                        let calls = std::mem::take(&mut assistant.calls);
                        let executions =
                            calls.iter().map(|_| Execution::interrupted(None)).collect();
                        self.commit_assistant(
                            &context,
                            assistant,
                            calls,
                            executions,
                            &generation_settings.model,
                            cancel,
                        )
                        .await?;
                    }
                    return Ok(terminal_error.map_or(End::Interrupted, End::FailedProvider));
                }
                Generation::MaxTurns => return Ok(End::MaxTurns),
                Generation::Incomplete { .. } => {
                    unreachable!("validated generation resolved incomplete stream")
                }
            };
            turn.record_usage(generated.usage.as_ref());
            let mut assistant = self
                .prepare_assistant(&context, generated, &generation_settings)
                .await?;
            let calls = std::mem::take(&mut assistant.calls);
            if !assistant.text.is_empty() {
                turn.result = std::mem::take(&mut assistant.text);
            }
            let used_tools = !calls.is_empty();
            if used_tools {
                if !cancel.is_cancelled() {
                    self.take_configuration_before_tools().await?;
                }
                let reservation = self
                    .journal
                    .reserve_tools(Space {
                        bytes: assistant
                            .record_bytes
                            .saturating_add(64 * 1024 + 8192)
                            .saturating_add(calls.len() * 1024 * 1024),
                        rows: 1 + calls.len() + 3,
                    })
                    .await;
                if let Err(error) = reservation {
                    self.discard_terminal_draft(&context, self.provider_attempt)
                        .await;
                    return Err(error);
                }
                if let Err(error) = self.publish_delta(assistant.event.take().unwrap()) {
                    self.journal.release_tools().await;
                    self.discard_terminal_draft(&context, self.provider_attempt)
                        .await;
                    return Err(error);
                }
            }
            let executions = self
                .execute_batch(&context, &calls, &generation_settings, cancel)
                .await;
            let stopped = cancel.is_cancelled();
            if stopped {
                assistant
                    .record
                    .insert("stop_reason".into(), json!("interrupted"));
            }
            let executions = self
                .commit_assistant(
                    &context,
                    assistant,
                    calls,
                    executions,
                    &generation_settings.model,
                    cancel,
                )
                .await?;
            let mut failure = None;
            let executed = executions.into_iter().fold(false, |executed, execution| {
                if let Some(error) = execution.failure
                    && (failure.is_none() || error.kind == ErrorKind::WriteUncertain)
                {
                    failure = Some(error);
                }
                executed || execution.executed
            });
            if let Some(error) = failure {
                return Err(error);
            }
            if stopped || cancel.is_cancelled() {
                self.publish_stats(&context);
                return Ok(End::Interrupted);
            }
            turn.rounds += 1;
            self.take_configuration(false).await?;
            if executed {
                just_compacted = self.steer(input, turn.rounds, cancel).await?;
            }
            self.publish_stats(&context);
            if !used_tools {
                return Ok(End::Success);
            }
        }
    }

    async fn steer(
        &mut self,
        input: &mut TurnInput,
        rounds: u64,
        cancel: &CancellationToken,
    ) -> Result<bool> {
        let Some(batch) = input
            .reserve_steer(self.steer, self.can_call(rounds), cancel)
            .await?
        else {
            return Ok(false);
        };
        let result = self
            .commit_input(&input.context, batch.messages(), false, cancel)
            .await;
        let disposition = match &result {
            Ok(_) => SteerDisposition::Committed,
            Err(error) if error.kind == ErrorKind::WriteUncertain => SteerDisposition::Uncertain,
            Err(_) => SteerDisposition::Retry,
        };
        if let Err(error) = batch.settle(disposition).await {
            let cause = match result {
                Ok(events) => self
                    .publish_committed(std::iter::once(events.committed).chain(events.facts))
                    .err()
                    .map_or_else(|| "input committed".into(), |publish| publish.detail),
                Err(append) => append.detail,
            };
            return Err(GatewayError::new(
                ErrorKind::WriteUncertain,
                format!(
                    "steer {disposition:?} reservation could not be confirmed ({cause}): {}",
                    error.detail
                ),
            ));
        }
        self.publish_input(&input.context, result?).await
    }

    async fn commit_input(
        &mut self,
        context: &RequestContext,
        messages: &[InboundMessage],
        initial: bool,
        cancel: &CancellationToken,
    ) -> Result<InputEvents> {
        check_cancel(cancel)?;
        if messages.is_empty() || messages.len() > MAX_INPUTS {
            return Err(GatewayError::new(
                ErrorKind::InvalidInput,
                "invalid turn input batch size",
            ));
        }
        let mut bytes = 0_usize;
        for message in messages {
            bytes = bytes.saturating_add(message.content.len());
            if message.context.session_id != context.session_id
                || message.context.request_id.is_empty()
                || message.tool_call_id.is_some()
            {
                return Err(GatewayError::new(
                    ErrorKind::InvalidInput,
                    "invalid ordinary input in turn batch",
                ));
            }
        }
        if bytes > MAX_INPUT_BYTES {
            return Err(GatewayError::new(
                ErrorKind::Overloaded,
                "turn input exceeds its byte budget",
            ));
        }
        let owned = messages
            .iter()
            .map(|message| InboundMessage {
                context: message.context.clone(),
                content: message.content.clone(),
                media: message.media.clone(),
                tool_call_id: None,
                origin_session_id: message.origin_session_id.clone(),
                sender: message.sender,
            })
            .collect::<Vec<_>>();
        let workspace = self.settings.workspace.clone();
        let context_for_input = context.clone();
        let (mut events, mut records, input_tokens) =
            compute(&self.factory.workers, cancel, move || {
                let (events, records) =
                    prepare_input(&context_for_input, &owned, workspace.as_deref(), initial)?;
                let (_, tokens) = compact::project(&[Arc::new(records[0].clone())], None)?;
                Ok((events, records, tokens))
            })
            .await?;
        let cut = if self.can_call(0) {
            self.pending_cut(context, input_tokens, false, cancel)
                .await?
        } else {
            None
        };
        if let Some(cut) = cut {
            self.apply_pending(context, cut, records, cancel).await?;
            events.compacted = true;
        } else {
            records.extend(events.started.iter().map(event_record));
            self.commit_messages(records, Append::Regular, cancel)
                .await?;
        }
        Ok(events)
    }

    async fn publish_input(&self, context: &RequestContext, events: InputEvents) -> Result<bool> {
        let ids = if events.compacted {
            events.committed.fields["origin_request_ids"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        } else {
            Vec::new()
        };
        let published =
            self.publish_committed(std::iter::once(events.committed).chain(events.facts));
        if events.compacted {
            self.refresh_history(context, compact::RefreshCause::Compaction, ids)
                .await?;
        }
        published?;
        if let Some(started) = events.started {
            if events.compacted {
                self.journal
                    .append(
                        vec![event_record(&started)],
                        Append::Regular,
                        &CancellationToken::new(),
                    )
                    .await?;
            }
            self.publish_committed([started])?;
        }
        Ok(events.compacted)
    }

    fn publish_committed(
        &self,
        events: impl IntoIterator<Item = crate::boundary::event::Event>,
    ) -> Result<()> {
        let mut fault = None;
        for event in events {
            let kind = event.kind.clone();
            if let Err(error) = self.journal.publish(event) {
                fault.get_or_insert_with(|| {
                    GatewayError::new(
                        ErrorKind::Lagged,
                        format!(
                            "committed {kind} could not be published; refresh session history: {}",
                            error.detail
                        ),
                    )
                });
            }
        }
        fault.map_or(Ok(()), Err)
    }

    fn report_unwritten_input(
        &self,
        input: &TurnInput,
        error: &GatewayError,
        cancel: &CancellationToken,
    ) {
        if error.kind != ErrorKind::WriteUncertain
            && (self.compaction.owner.is_none()
                || cancel.is_cancelled()
                || !matches!(
                    error.kind,
                    ErrorKind::HistoryTooLarge | ErrorKind::InvalidInput | ErrorKind::Overloaded
                ))
        {
            self.publish_dropped(&input.context, &input.messages);
        }
    }

    fn publish_dropped(&self, context: &RequestContext, messages: &[InboundMessage]) {
        if messages.is_empty() {
            return;
        }
        let ids: Vec<_> = messages
            .iter()
            .map(|message| &message.context.request_id)
            .collect();
        let _ = self.journal.publish(event(
            context,
            "user_messages_dropped",
            object(json!({"origin_request_ids": ids})),
        ));
    }

    async fn commit_messages(
        &mut self,
        records: Vec<Document>,
        kind: Append,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let current = self.control.stored_prefix()?.messages;
        let messages = self
            .append_messages(current, records, kind, cancel, || Ok(()))
            .await?;
        self.install_prefix(messages);
        Ok(())
    }

    async fn append_messages(
        &mut self,
        current: Arc<[ModelMessage]>,
        records: Vec<Document>,
        kind: Append,
        cancel: &CancellationToken,
        precommit: impl FnOnce() -> Result<()> + Send,
    ) -> Result<Arc<[ModelMessage]>> {
        let (records, raw, messages, estimate) =
            history::compute_projection(&self.factory.workers, kind, cancel, move || {
                let raw = records
                    .iter()
                    .filter(|row| row["role"] != "event")
                    .cloned()
                    .map(Arc::new)
                    .collect::<Vec<_>>();
                let (projected, estimate) = compact::project(&raw, None)?;
                Ok((
                    records,
                    raw,
                    current.iter().cloned().chain(projected).collect(),
                    estimate,
                ))
            })
            .await?;
        self.journal
            .append_checked(records, kind, cancel, precommit)
            .await?;
        self.window.records.extend(raw);
        self.window.estimate = self.window.estimate.saturating_add(estimate);
        Ok(messages)
    }

    async fn commit_rejected_text(&mut self, generated: Generated) -> Result<()> {
        let token = CancellationToken::new();
        let model = generated
            .model
            .as_ref()
            .unwrap_or(&self.settings.model)
            .model_name
            .clone();
        let workspace = self.settings.workspace.clone();
        let (record, tokens) = compute(&self.factory.workers, &token, move || {
            Ok((
                assistant_record(&generated, &model, workspace.as_deref()),
                prompt_tokens(&generated),
            ))
        })
        .await?;
        self.commit_messages(vec![record], Append::Pair, &token)
            .await?;
        if let Some(tokens) = tokens {
            self.window.anchor = Some((self.window.records.len() - 1, tokens));
        }
        Ok(())
    }

    async fn prepare_assistant(
        &self,
        context: &RequestContext,
        generated: Generated,
        generation_settings: &AgentSettings,
    ) -> Result<AssistantOutput> {
        let model = generation_settings.model.model_name.clone();
        let workspace = generation_settings.workspace.clone();
        let context = context.clone();
        history::compute_projection(&self.factory.workers, Append::Pair, &CancellationToken::new(), move || {
            let record = assistant_record(&generated, &model, workspace.as_deref());
            let record_bytes = document_bytes(&record)?;
            let event = identified(event(&context, "assistant_turn", object(json!({
                "content_blocks": generated.wire_blocks(), "ts": record.get("ts"),
                "model": model, "stop_reason": generated.wire_stop_reason(), "usage": generated.usage_wire(),
            }))));
            let calls = generated.calls();
            let dream_confirmed = generated.dream_call_confirmed(&calls);
            Ok(AssistantOutput { record, event: Some(event), prompt_tokens: prompt_tokens(&generated),
                calls, text: generated.text(), record_bytes, dream_confirmed })
        }).await
    }

    async fn commit_assistant(
        &mut self,
        context: &RequestContext,
        assistant: AssistantOutput,
        calls: Vec<ToolCall>,
        executions: Vec<Execution>,
        model: &ModelBinding,
        turn_cancel: &CancellationToken,
    ) -> Result<Vec<Execution>> {
        let calls_count = calls.len();
        let model_name = model.model_name.clone();
        let event_context = context.clone();
        let cancel = CancellationToken::new();
        let (records, events, executions, ids) =
            history::compute_projection(&self.factory.workers, Append::Pair, &cancel, move || {
                let mut events: Vec<_> = assistant.event.into_iter().collect();
                let mut ids = Vec::new();
                for (call, execution) in calls.iter().zip(&executions) {
                    if execution.executed {
                        ids.push(call.id.clone());
                    }
                    if !execution.notified {
                        events.push(execution.result_event(&event_context, &model_name, call));
                        events.push(execution.turn_event(&event_context, call));
                    }
                }
                let records: Arc<[Document]> = std::iter::once(assistant.record)
                    .chain(
                        calls
                            .iter()
                            .zip(&executions)
                            .map(|(call, execution)| execution.record(call)),
                    )
                    .collect();
                Ok((records, events, executions, ids))
            })
            .await?;
        let dream_confirmed = assistant.dream_confirmed
            && calls_count == executions.len()
            && executions.iter().all(|execution| !execution.interrupted);
        let pair = PendingToolPair {
            context: context.clone(),
            records,
            ids,
            prompt_tokens: assistant.prompt_tokens,
            model: model.clone(),
            calls_count,
            dream_cancel: dream_confirmed.then(|| turn_cancel.clone()),
        };
        if let Err(mut error) = self.append_tool_pair(&pair).await {
            if error.kind == ErrorKind::WriteUncertain {
                if let Some(cause) = executions
                    .iter()
                    .filter_map(|execution| execution.failure.as_ref())
                    .find(|cause| cause.kind == ErrorKind::WriteUncertain)
                {
                    error.detail = cause.detail.clone();
                }
                if !pair.ids.is_empty() {
                    error.detail = pair.effect_detail(&error.detail);
                }
            } else if !pair.ids.is_empty() {
                error.detail = pair.effect_detail(&error.detail);
                self.control.block_request();
                let context = pair.context.clone();
                self.pending_tool_pair = Some(pair);
                if let Err(refresh) = self.refresh_tool_pair_history(&context).await {
                    self.publish_failure(&context, &refresh);
                }
                self.publish_failure(&context, &error);
            } else {
                self.journal.release_tools().await;
                self.discard_terminal_draft(&pair.context, self.provider_attempt)
                    .await;
            }
            return Err(error);
        }
        self.publish_committed(events)?;
        Ok(executions)
    }

    async fn append_tool_pair(&mut self, pair: &PendingToolPair) -> Result<()> {
        let cancel = CancellationToken::new();
        let retained = pair.records.clone();
        let records =
            history::compute_projection(&self.factory.workers, Append::Pair, &cancel, move || {
                Ok(retained.to_vec())
            })
            .await?;
        self.commit_messages(records, Append::Pair, &cancel).await?;
        self.control.confirm_model(&pair.model);
        self.control.set_progress(None);
        if let Some(tokens) = pair.prompt_tokens {
            self.window.anchor = Some((self.window.records.len() - 1 - pair.calls_count, tokens));
        }
        if let (Some(dream), Some(turn_cancel)) = (self.control.dream.get(), &pair.dream_cancel) {
            dream.main_call_committed(turn_cancel);
        }
        Ok(())
    }

    async fn refresh_tool_pair_history(&self, context: &RequestContext) -> Result<()> {
        self.control.set_progress(None);
        self.refresh_history(context, compact::RefreshCause::ToolPair, Vec::new())
            .await
    }

    pub(super) async fn recover_tool_pair(
        &mut self,
        context: &RequestContext,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let Some(pair) = &self.pending_tool_pair else {
            return Ok(());
        };
        if self.compaction.retired() {
            return Err(
                pair.pending_error("history owner changed before the result could be confirmed")
            );
        }
        self.sync_confirmed_tail(cancel).await.map_err(|error| {
            if error.kind == ErrorKind::HistoryChanged {
                self.pending_tool_pair
                    .as_ref()
                    .unwrap()
                    .pending_error(&error.detail)
            } else {
                error
            }
        })?;
        check_cancel(cancel)?;
        let pair = self.pending_tool_pair.take().unwrap();
        match self.append_tool_pair(&pair).await {
            Ok(()) => {
                self.refresh_tool_pair_history(context).await?;
                let _ = self.journal.publish(event(context, "notice", object(json!({
                    "level": "info", "message": "Previously executed tool results were saved without rerunning the tools."
                }))));
                Ok(())
            }
            Err(mut error) if error.kind == ErrorKind::WriteUncertain => {
                error.detail = pair.effect_detail(&error.detail);
                Err(error)
            }
            Err(error) => {
                let pending = pair.pending_error(&error.detail);
                self.pending_tool_pair = Some(pair);
                Err(pending)
            }
        }
    }

    fn publish_stats(&self, context: &RequestContext) {
        let _ = self.journal.publish(event(
            context,
            "context_stats",
            self.context_stats().fields(),
        ));
    }

    fn publish_failure(&self, context: &RequestContext, error: &GatewayError) {
        let _ = self.journal.publish(event(
            context,
            "notice",
            object(json!({ "level": "error", "message": error.detail })),
        ));
    }

    async fn settle(
        &mut self,
        context: &RequestContext,
        turn: Turn,
        subtype: &str,
        detail: Option<String>,
    ) -> Result<TurnOutcome> {
        let detail = detail.map(|mut detail| {
            detail.truncate(detail.floor_char_boundary(2048));
            detail
        });
        let error = detail
            .as_ref()
            .filter(|_| subtype == "error_during_execution")
            .map(|message| {
                identified(event(
                    context,
                    "error",
                    object(json!({"status_code": 500, "message": message})),
                ))
            });
        let errors: Vec<_> = detail.iter().collect();
        let result = identified(event(
            context,
            "turn_result",
            object(json!({
                "subtype": subtype, "is_error": detail.is_some(), "result": (detail.is_none()).then_some(turn.result),
                "num_turns": turn.rounds, "duration_ms": elapsed_ms(turn.start),
                "usage": {"input_tokens": turn.usage.input, "output_tokens": turn.usage.output, "cached_tokens": turn.usage.cached},
                "errors": errors,
            })),
        ));
        if let Err(mut failure) = self
            .journal
            .append(
                vec![event_record(&result)],
                Append::Result,
                &CancellationToken::new(),
            )
            .await
        {
            if failure.kind == ErrorKind::WriteUncertain {
                self.fence();
            } else {
                self.reload = true;
            }
            if let Some(detail) = detail {
                failure.detail = format!(
                    "{detail}; turn conclusion could not be confirmed: {}",
                    failure.detail
                );
            }
            self.publish_failure(context, &failure);
            return Err(failure);
        }
        let mut payload = event_payload(&result);
        self.reload = true;
        if let Some(error) = error {
            payload.insert("error_event".into(), Value::Object(event_payload(&error)));
        }
        Ok(TurnOutcome::Settled(payload))
    }
}

struct PendingToolPair {
    context: RequestContext,
    records: Arc<[Document]>,
    ids: Vec<String>,
    prompt_tokens: Option<u64>,
    model: ModelBinding,
    calls_count: usize,
    dream_cancel: Option<CancellationToken>,
}

impl PendingToolPair {
    fn effect_detail(&self, detail: &str) -> String {
        let ids = self
            .ids
            .iter()
            .map(|id| &id[..id.floor_char_boundary(192)])
            .take(8)
            .collect::<Vec<_>>()
            .join(", ");
        format!(
            "{detail}; tool results from request {} could not be confirmed ({ids}, {} executed); effects may have been applied",
            self.context.request_id,
            self.ids.len()
        )
    }

    fn pending_error(&self, detail: &str) -> GatewayError {
        GatewayError::new(ErrorKind::Conflict, self.effect_detail(detail))
            .with_code("tool_pair_pending")
    }
}

struct AssistantOutput {
    record: Document,
    event: Option<crate::boundary::event::Event>,
    prompt_tokens: Option<u64>,
    calls: Vec<ToolCall>,
    text: String,
    record_bytes: usize,
    dream_confirmed: bool,
}

fn assistant_record(generated: &Generated, model: &str, workspace: Option<&Path>) -> Document {
    message_record(
        "assistant",
        object(json!({
            "content_blocks": blocks_value(&generated.blocks),
            "usage": generated.usage.as_ref().map(usage_document),
            "stop_reason": generated.stop_reason,
            "workspace": workspace.map(Path::to_string_lossy),
            "model_name": generated.usage.as_ref().is_none_or(|usage| usage.model.is_empty()).then_some(model),
        })),
    )
}

fn prompt_tokens(generated: &Generated) -> Option<u64> {
    generated
        .usage
        .as_ref()
        .map(|usage| usage.prompt_tokens)
        .filter(|&n| n > 0)
}

struct InputEvents {
    committed: crate::boundary::event::Event,
    facts: Vec<crate::boundary::event::Event>,
    started: Option<crate::boundary::event::Event>,
    compacted: bool,
}

fn prepare_input(
    context: &RequestContext,
    messages: &[InboundMessage],
    workspace: Option<&Path>,
    initial: bool,
) -> Result<(InputEvents, Vec<Document>)> {
    let content = messages
        .iter()
        .map(|message| message.content.as_str())
        .filter(|text| !text.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    let media = messages
        .iter()
        .flat_map(|message| message.media.iter().cloned())
        .collect::<Vec<_>>();
    if content.is_empty() && media.is_empty() {
        return Err(GatewayError::new(
            ErrorKind::InvalidInput,
            "message content or media is required",
        ));
    }
    let first = &messages[0];
    let origin = first.origin_session_id.as_deref().filter(|&origin| {
        messages
            .iter()
            .all(|message| message.origin_session_id.as_deref() == Some(origin))
    });
    let first_sender = sender(first);
    let sender_kind = if messages
        .iter()
        .all(|message| sender(message) == first_sender)
    {
        first_sender
    } else {
        "mixed"
    };
    let user = message_record(
        "user",
        object(json!({
            "content": content, "media": (!media.is_empty()).then(|| media_value(&media, true)),
            "sender": sender_kind, "origin_session_id": origin, "workspace": workspace.map(Path::to_string_lossy),
        })),
    );
    let origin_ids = messages
        .iter()
        .map(|message| &message.context.request_id)
        .collect::<Vec<_>>();
    let committed = event(
        context,
        "user_message_committed",
        object(json!({
            "message_uuid": user.get("uuid"), "ts": user.get("ts"), "origin_request_ids": origin_ids,
            "content": content, "sender": sender_kind, "media": media_value(&media, false), "origin_session_id": origin,
        })),
    );
    let facts: Vec<_> = messages
        .iter()
        .map(|message| {
            identified(event(
                context,
                "user_message_accepted",
                object(json!({
                    "origin_request_id": message.context.request_id, "content": message.content,
                    "sender": sender(message), "origin_session_id": message.origin_session_id,
                })),
            ))
        })
        .collect();
    let started = initial.then(|| identified(event(context, "turn_started", Document::new())));
    let records = std::iter::once(user)
        .chain(facts.iter().map(event_record))
        .collect();
    Ok((
        InputEvents {
            committed,
            facts,
            started,
            compacted: false,
        },
        records,
    ))
}

fn sender(input: &InboundMessage) -> &'static str {
    match input.sender {
        Some(MessageSender::Agent) => "agent",
        Some(MessageSender::Wake) => "wake",
        Some(MessageSender::System) => "system",
        Some(MessageSender::Compaction) => "compaction",
        Some(MessageSender::Mixed) => "mixed",
        Some(MessageSender::User) => "user",
        None if input
            .origin_session_id
            .as_ref()
            .is_some_and(|origin| !origin.is_empty()) =>
        {
            "agent"
        }
        None => "user",
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis().try_into().unwrap_or(u64::MAX)
}

fn cancelled() -> GatewayError {
    GatewayError::new(ErrorKind::Cancelled, "agent turn cancelled")
}

fn check_cancel(cancel: &CancellationToken) -> Result<()> {
    if cancel.is_cancelled() {
        Err(cancelled())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests;
