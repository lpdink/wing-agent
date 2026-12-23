//! Session-owned agent turn execution and model request projection.

mod control;
mod history;
mod prompt;
mod spill;
mod stream;
mod tools;

use std::{
    path::Path,
    sync::{Arc, Mutex},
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
    config::ResourceSource,
    message::{InboundMessage, MessageSender, RequestContext},
    model::{ModelMessage, RequestSnapshot, ToolCall, ToolDefinition},
    provider::Usage,
    services::MemoryAccess,
    storage::SessionFiles,
};

use self::{
    control::Control,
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
    Ok(factory(deps, None))
}

pub(crate) fn with_resources(
    deps: AgentDependencies,
    resources: PromptResources,
) -> Arc<dyn AgentFactory> {
    factory(deps, Some(resources))
}

fn factory(deps: AgentDependencies, resources: Option<PromptResources>) -> Arc<dyn AgentFactory> {
    Arc::new(Factory {
        deps: Arc::new(deps),
        workers: Arc::new(Semaphore::new(2)),
        resources,
    })
}

#[derive(Clone)]
struct Factory {
    deps: Arc<AgentDependencies>,
    workers: Arc<Semaphore>,
    resources: Option<PromptResources>,
}

struct ResourceRefresh {
    factory: Factory,
    state: Mutex<ResourceState>,
}

struct ResourceState {
    settings: AgentSettings,
    revision: u64,
    prepared: Option<prompt::Prompt>,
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
        let prompt = self.factory.load_prompt(&settings, cancel).await?;
        check_cancel(cancel)?;
        let mut state = self.state.lock().unwrap();
        if state.revision != revision {
            return Err(GatewayError::new(
                ErrorKind::Conflict,
                "session settings changed during resource refresh",
            ));
        }
        state.prepared = Some(prompt);
        Ok(())
    }

    fn take(&self) -> Option<prompt::Prompt> {
        self.state.lock().unwrap().prepared.take()
    }
}

struct Runtime {
    factory: Factory,
    control: Arc<Control>,
    journal: Arc<Journal>,
    settings: AgentSettings,
    files: Arc<dyn SessionFiles>,
    memory: Option<Arc<dyn MemoryAccess>>,
    tools: Arc<[ToolDefinition]>,
    prompt: prompt::Prompt,
    history_bytes: usize,
    prompt_tokens: Option<u64>,
    steer: bool,
    reload: bool,
    fenced: bool,
}

#[async_trait]
impl AgentFactory for Factory {
    async fn open(
        &self,
        session: AgentSession,
        cancel: &CancellationToken,
    ) -> Result<Box<dyn Agent>> {
        check_cancel(cancel)?;
        let config = self.deps.config.snapshot()?;
        let steer = config
            .effective()
            .get("steer")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        let tools = self.resolve_tools(&session.settings)?;
        let prompt = self.load_prompt(&session.settings, cancel).await?;
        let history = hydrate(session.history.as_ref(), &self.workers, cancel).await?;
        let mut runtime = Runtime {
            factory: self.clone(),
            control: Arc::new(Control {
                session_id: session.session_id,
                resources: Some(ResourceRefresh::new(self.clone(), session.settings.clone())),
                ..Control::default()
            }),
            journal: Arc::new(Journal::new(
                session.history,
                session.events,
                self.workers.clone(),
                &history,
            )),
            settings: session.settings,
            files: session.files,
            memory: session.memory,
            tools,
            prompt,
            history_bytes: 0,
            prompt_tokens: None,
            steer,
            reload: false,
            fenced: false,
        };
        runtime.install_history(history, cancel).await?;
        Ok(Box::new(runtime))
    }

    async fn aside(&self, _: AsideRequest, cancel: CancellationToken) -> Result<Document> {
        check_cancel(&cancel)?;
        Err(GatewayError::new(
            ErrorKind::Unavailable,
            "aside is unavailable in this agent implementation",
        ))
    }
}

impl Factory {
    async fn load_prompt(
        &self,
        settings: &AgentSettings,
        cancel: &CancellationToken,
    ) -> Result<prompt::Prompt> {
        let settings = settings.clone();
        let resources = match &self.resources {
            Some(source) => Some(
                source
                    .clone()
                    .load_resources(
                        settings.workspace.clone(),
                        settings.skill_patterns.clone(),
                        settings.rule_patterns.clone(),
                    )
                    .await?,
            ),
            None => None,
        };
        compute(&self.workers, cancel, move || match resources {
            Some(resources) => prompt::from_resources(&settings, resources),
            None => prompt::load(&settings),
        })
        .await
    }

    fn resolve_tools(&self, settings: &AgentSettings) -> Result<Arc<[ToolDefinition]>> {
        if settings.tool_refs.len() > MAX_TOOL_DEFINITIONS {
            return Err(GatewayError::new(
                ErrorKind::Overloaded,
                "agent tool selection exceeds its limit",
            ));
        }
        let mut tools = indexmap::IndexMap::new();
        for reference in &settings.tool_refs {
            let tool = self.deps.tools.resolve(reference)?;
            let name = tool.effective_llm_name().to_owned();
            if let Some(existing) = tools.get(&name) {
                let existing: &ToolDefinition = existing;
                if tool.namespace != existing.namespace || tool.name != existing.name {
                    return Err(GatewayError::new(
                        ErrorKind::Conflict,
                        format!("ambiguous agent tool name: {name}"),
                    ));
                }
            } else {
                tools.insert(name, tool);
            }
        }
        let mut tools: Vec<_> = tools.into_values().collect();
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
        self.check_not_fenced()?;
        check_cancel(cancel)?;
        let tools = self.factory.resolve_tools(&settings)?;
        let request = self.control.request_snapshot()?;
        let messages = request.prefix.messages;
        let prompt = self.factory.load_prompt(&settings, cancel).await?;
        let (prompt, messages) = compute(&self.factory.workers, cancel, move || {
            let messages = std::iter::once(prompt.message())
                .chain(messages.iter().skip(1).cloned())
                .collect();
            Ok((prompt, messages))
        })
        .await?;
        check_cancel(cancel)?;
        if let Some(owner) = &self.control.resources {
            owner.reset(settings.clone());
        }
        self.settings = settings;
        self.tools = tools;
        self.prompt = prompt;
        self.install_prefix(messages);
        Ok(())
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
        if let Some(prompt) = self
            .control
            .resources
            .as_ref()
            .and_then(ResourceRefresh::take)
        {
            let prefix = self.control.request_snapshot()?.prefix.messages;
            self.prompt = prompt;
            if !self.reload {
                self.install_prefix(
                    std::iter::once(self.prompt.message())
                        .chain(prefix.iter().skip(1).cloned())
                        .collect(),
                );
            }
        }
        if self.reload {
            let reload = async {
                check_cancel(&cancel)?;
                let history = self.journal.reload(&cancel).await?;
                self.install_history(history, &cancel).await?;
                check_cancel(&cancel)
            }
            .await;
            if let Err(error) = reload {
                if error.kind != ErrorKind::WriteUncertain {
                    self.publish_dropped(&input.context, &input.messages);
                }
                if error.kind == ErrorKind::Cancelled && cancel.is_cancelled() {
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
        match work {
            Ok(End::Interrupted) => self.interrupted(),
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
                self.fenced = true;
                self.control.set_request(None);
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
        _: RequestContext,
        _: Option<String>,
        cancel: CancellationToken,
    ) -> Result<Document> {
        check_cancel(&cancel)?;
        Err(GatewayError::new(
            ErrorKind::Unavailable,
            "context compaction is unavailable in this agent implementation",
        ))
    }

    async fn close(self: Box<Self>) -> Result<()> {
        self.control.set_request(None);
        self.control.set_progress(None);
        // Agent's exclusive owner waits for run_turn before close can obtain the handle.
        Ok(())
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

#[derive(Debug, PartialEq, Eq)]
enum End {
    Success,
    MaxTurns,
    Interrupted,
}

impl Runtime {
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
        let system = self.prompt.message();
        let messages = compute(&self.factory.workers, cancel, move || {
            Ok(std::iter::once(system).chain(history.messages).collect())
        })
        .await?;
        self.prompt_tokens = history.prompt_tokens;
        self.history_bytes = history.bytes;
        self.install_prefix(messages);
        Ok(())
    }

    fn install_prefix(&self, messages: Arc<[ModelMessage]>) {
        self.control.set_request(Some(AgentRequestSnapshot {
            prefix: RequestSnapshot {
                messages,
                tools: self.tools.clone(),
                cache_parts: self.prompt.parts.clone(),
            },
            model: self.settings.model.clone(),
            thinking: self.settings.thinking,
            reasoning_effort: self.settings.reasoning_effort.clone(),
        }));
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
        let initial = match self
            .commit_input(&input.context, &input.messages, true, cancel)
            .await
        {
            Ok(initial) => initial,
            Err(error) => {
                if error.kind != ErrorKind::WriteUncertain {
                    self.publish_dropped(&input.context, &input.messages);
                }
                return Err(error);
            }
        };
        self.publish_input(initial)?;
        input.messages.clear();
        let context = input.context.clone();
        loop {
            if cancel.is_cancelled() {
                return Ok(End::Interrupted);
            }
            if !self.can_call(turn.rounds) {
                return Ok(End::MaxTurns);
            }
            self.check_context_budget()?;
            let mut generated = match self.generate_validated(&context, turn, cancel).await? {
                Generation::Complete(generated) => generated,
                Generation::Interrupted(partial) => {
                    if !partial.blocks.is_empty() {
                        let calls = partial.calls();
                        let executions = calls
                            .iter()
                            .map(|_| Execution::interrupted(None))
                            .collect::<Vec<_>>();
                        self.commit_assistant(
                            &context,
                            partial,
                            calls,
                            executions,
                            &CancellationToken::new(),
                        )
                        .await?;
                    }
                    return Ok(End::Interrupted);
                }
                Generation::Incomplete { .. } => {
                    unreachable!("validated generation resolved incomplete stream")
                }
            };
            let calls = generated.calls();
            let text = generated.text();
            if !text.is_empty() {
                turn.result = text;
            }
            turn.record_usage(generated.usage.as_ref());
            if !calls.is_empty() {
                self.journal
                    .reserve_tools(Space {
                        bytes: generated
                            .encoded_bytes
                            .saturating_add(8192)
                            .saturating_add(calls.len() * 1024 * 1024),
                        rows: 1 + calls.len(),
                    })
                    .await?;
            }
            let executions = self.execute_batch(&context, &calls, cancel).await;
            let stopped = cancel.is_cancelled();
            if stopped {
                generated.stop_reason = Some("interrupted".into());
            }
            let used_tools = !calls.is_empty();
            let executions = self
                .commit_assistant(
                    &context,
                    generated,
                    calls,
                    executions,
                    &CancellationToken::new(),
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
            if executed {
                self.steer(input, turn.rounds, cancel).await?;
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
    ) -> Result<()> {
        let Some(batch) = input
            .reserve_steer(self.steer, self.can_call(rounds), cancel)
            .await?
        else {
            return Ok(());
        };
        let result = self
            .commit_input(&input.context, batch.messages(), false, cancel)
            .await;
        let disposition = match &result {
            Ok(_) => SteerDisposition::Committed,
            Err(error)
                if matches!(
                    error.kind,
                    ErrorKind::WriteUncertain
                        | ErrorKind::InvalidInput
                        | ErrorKind::HistoryTooLarge
                        | ErrorKind::Overloaded
                ) =>
            {
                SteerDisposition::Uncertain
            }
            Err(_) => SteerDisposition::Retry,
        };
        let settlement = batch.settle(disposition).await;
        let result = match result {
            Ok(events) => self.publish_input(events),
            Err(error) => Err(error),
        };
        if let Err(error) = settlement {
            let cause = result
                .as_ref()
                .err()
                .map_or("input committed", |append| append.detail.as_str());
            return Err(GatewayError::new(
                ErrorKind::WriteUncertain,
                format!(
                    "steer {disposition:?} reservation could not be confirmed ({cause}): {}",
                    error.detail
                ),
            ));
        }
        if disposition == SteerDisposition::Uncertain {
            return result.map_err(|error| {
                GatewayError::new(
                    ErrorKind::WriteUncertain,
                    format!(
                        "steer request IDs isolated for owner recovery: {}",
                        error.detail
                    ),
                )
            });
        }
        result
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
        let context = context.clone();
        let workspace = self.settings.workspace.clone();
        let (events, records) = compute(&self.factory.workers, cancel, move || {
            prepare_input(&context, &owned, workspace.as_deref(), initial)
        })
        .await?;
        self.commit_messages(records, Append::Regular, cancel)
            .await?;
        Ok(events)
    }

    fn publish_input(&self, events: InputEvents) -> Result<()> {
        self.publish_committed(std::iter::once(events.committed).chain(events.facts))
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
        let current = self.control.request_snapshot()?.prefix.messages;
        let previous = self.history_bytes;
        let (records, messages, bytes) = compute(&self.factory.workers, cancel, move || {
            let (mut projected, mut bytes) = (Vec::new(), previous);
            for record in &records {
                let Some(id) = record.get("uuid").and_then(Value::as_str) else {
                    continue;
                };
                if record.get("role").and_then(Value::as_str) == Some("event") {
                    continue;
                }
                let message = decode_message(record, id).map_err(|()| {
                    GatewayError::new(ErrorKind::Internal, "could not project new history message")
                })?;
                bytes = bytes.saturating_add(document_bytes(record)?);
                projected.push(message);
            }
            if bytes > history::MAX_HISTORY_BYTES {
                return Err(GatewayError::new(
                    ErrorKind::HistoryTooLarge,
                    "agent context exceeds its byte budget",
                ));
            }
            Ok((
                records,
                current.iter().cloned().chain(projected).collect(),
                bytes,
            ))
        })
        .await?;
        self.journal.append(records, kind, cancel).await?;
        self.history_bytes = bytes;
        self.install_prefix(messages);
        Ok(())
    }

    async fn commit_assistant(
        &mut self,
        context: &RequestContext,
        generated: Generated,
        calls: Vec<ToolCall>,
        executions: Vec<Execution>,
        cancel: &CancellationToken,
    ) -> Result<Vec<Execution>> {
        let model = self.settings.model.model_name.clone();
        let workspace = self.settings.workspace.clone();
        let ctx = context.clone();
        let (records, events, executions, prompt_tokens) = compute(&self.factory.workers, cancel, move || {
            let record = message_record("assistant", object(json!({
                "content_blocks": blocks_value(&generated.blocks), "usage": generated.usage.as_ref().map(usage_document),
                "stop_reason": generated.stop_reason, "workspace": workspace.as_deref().map(Path::to_string_lossy),
                "model_name": generated.usage.as_ref().is_none_or(|usage| usage.model.is_empty()).then_some(&model),
            })));
            let assistant = identified(event(&ctx, "assistant_turn", object(json!({
                "content_blocks": generated.wire_blocks(), "ts": record.get("ts"),
                "model": model, "stop_reason": generated.wire_stop_reason(), "usage": generated.usage_wire(),
            }))));
            let records = std::iter::once(record).chain(calls.iter().zip(&executions).map(|(call, execution)| execution.record(call))).collect();
            let mut events = vec![assistant];
            for (call, execution) in calls.iter().zip(&executions) {
                if execution.interrupted && !execution.executed {
                    events.push(execution.result_event(&ctx, &model, call));
                }
                events.push(execution.committed_event(&ctx, call));
            }
            let tokens = generated.usage.as_ref().map(|usage| usage.prompt_tokens).filter(|&n| n > 0);
            Ok((records, events, executions, tokens))
        }).await?;
        if let Err(mut error) = self.commit_messages(records, Append::Pair, cancel).await {
            if executions.iter().any(|execution| execution.executed) {
                error.detail = format!(
                    "{}; tool execution already began and effects may have been applied",
                    error.detail
                );
            }
            if error.kind == ErrorKind::WriteUncertain
                && let Some(cause) =
                    executions
                        .iter()
                        .filter(|item| item.executed)
                        .find_map(|item| {
                            item.failure
                                .as_ref()
                                .filter(|cause| cause.kind == ErrorKind::WriteUncertain)
                        })
            {
                error.detail = cause.detail.clone();
            }
            return Err(error);
        }
        self.control.set_progress(None);
        self.prompt_tokens = prompt_tokens.or(self.prompt_tokens);
        self.publish_committed(events)?;
        Ok(executions)
    }

    fn check_context_budget(&self) -> Result<()> {
        let limit = self.settings.model.context_window_tokens as u64;
        if limit > 0 && self.context_tokens() >= limit {
            return Err(GatewayError::new(
                ErrorKind::HistoryTooLarge,
                "context window is full; automatic compaction is unavailable",
            ));
        }
        Ok(())
    }

    fn context_tokens(&self) -> u64 {
        self.prompt_tokens
            .unwrap_or((self.history_bytes / 4) as u64)
    }

    fn publish_stats(&self, context: &RequestContext) {
        if let Ok(snapshot) = self.control.request_snapshot() {
            let _ = self.journal.publish(event(context, "context_stats", object(json!({
                "message_count": snapshot.prefix.messages.len() - 1, "total_tokens": self.context_tokens(),
                "context_window_tokens": self.settings.model.context_window_tokens,
                "system_prompt_parts": [],
            }))));
        }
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
                self.fenced = true;
                self.control.set_request(None);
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

struct InputEvents {
    committed: crate::boundary::event::Event,
    facts: Vec<crate::boundary::event::Event>,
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
    let mut facts: Vec<_> = messages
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
    if initial {
        facts.push(identified(event(context, "turn_started", Document::new())));
    }
    let records = std::iter::once(user)
        .chain(facts.iter().map(event_record))
        .collect();
    Ok((InputEvents { committed, facts }, records))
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
