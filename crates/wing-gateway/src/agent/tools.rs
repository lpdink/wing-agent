use std::{
    future::Future,
    panic::AssertUnwindSafe,
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use futures_util::{FutureExt, StreamExt, stream};
use serde_json::{Value, json};
use tokio::{
    sync::{Mutex as AsyncMutex, oneshot},
    task::JoinSet,
    time::Instant,
};

use crate::boundary::{
    CancellationToken, Document, ErrorKind, GatewayError, Result,
    agent::AgentSettings,
    message::RequestContext,
    model::{ToolCall, ToolDefinition},
    tools::{Ask, ToolEvent, ToolEvents, ToolFeedback, ToolOutput, ToolRequest},
};

use super::{
    Runtime, cancelled, check_cancel,
    control::{SessionControl, Waiter},
    elapsed_ms,
    history::{Journal, event, identified, media_value, message_record, object, retryable_write},
};

const TOOL_CONCURRENCY: usize = 16;
const INTERRUPTED: &str = "Tool call interrupted by user.";
const ASK_CANCEL: &str = "__wing_ask_cancelled__";

struct Invocation {
    journal: Arc<Journal>,
    control: Arc<SessionControl>,
    context: RequestContext,
    tool_call_id: String,
    jobs: AsyncMutex<Option<JoinSet<()>>>,
    lifetime: CancellationToken,
    failure: Mutex<Option<GatewayError>>,
    hint: Mutex<Option<String>>,
    bash: bool,
}

impl Invocation {
    fn remember(&self, error: &GatewayError) {
        let mut failure = self.failure.lock().unwrap();
        if failure.is_none() || error.kind == ErrorKind::WriteUncertain {
            *failure = Some(GatewayError::new(error.kind, &error.detail));
        }
    }

    async fn start<T: Send + 'static>(
        self: &Arc<Self>,
        job: impl Future<Output = Result<T>> + Send + 'static,
    ) -> Result<T> {
        let (tx, rx) = oneshot::channel();
        {
            let mut jobs = self.jobs.lock().await;
            let jobs = jobs.as_mut().ok_or_else(|| {
                GatewayError::new(ErrorKind::Conflict, "tool invocation has ended")
            })?;
            while let Some(result) = jobs.try_join_next() {
                self.check_job(result);
            }
            if jobs.len() >= 16 {
                let error = GatewayError::new(ErrorKind::Overloaded, "tool event queue is full");
                self.remember(&error);
                return Err(error);
            }
            jobs.spawn(async move {
                let _ = tx.send(job.await);
            });
        }
        rx.await.map_err(|_| {
            GatewayError::new(ErrorKind::Internal, "tool event job exited unexpectedly")
        })?
    }

    fn check_job(&self, result: std::result::Result<(), tokio::task::JoinError>) {
        if let Err(error) = result {
            self.remember(&GatewayError::new(
                ErrorKind::Internal,
                format!("tool event job failed: {error}"),
            ));
        }
    }

    async fn close(&self) -> Option<GatewayError> {
        self.lifetime.cancel();
        let jobs = self.jobs.lock().await.take();
        if let Some(mut jobs) = jobs {
            while let Some(result) = jobs.join_next().await {
                self.check_job(result);
            }
        }
        self.control
            .waiters
            .lock()
            .unwrap()
            .remove(&self.tool_call_id);
        self.failure.lock().unwrap().take()
    }

    async fn emit(&self, update: ToolEvent) -> Result<()> {
        let (kind, mut fields, durable) = match update {
            ToolEvent::Fact { kind, fields } => (kind, fields, true),
            ToolEvent::Notice { kind, fields } => (kind, fields, false),
        };
        if kind == "tool_execution_timing" && !durable {
            return self.timing_notice(fields);
        }
        if !matches!(
            (kind.as_str(), durable),
            ("diff_content", true) | ("notice", false)
        ) {
            let error = GatewayError::new(ErrorKind::InvalidInput, "unsupported tool event kind");
            self.remember(&error);
            return Err(error);
        }
        for key in [
            "type",
            "role",
            "parent_uuid",
            "unzip_last_uuid",
            "ts",
            "target",
            "uuid",
            "created_at",
            "request_id",
            "session_id",
        ] {
            fields.shift_remove(key);
        }
        fields.insert("tool_call_id".into(), json!(self.tool_call_id));
        let update = event(&self.context, &kind, fields);
        let delivered = if durable {
            match self
                .journal
                .publish_fact(identified(update), &CancellationToken::new(), || ())
                .await
            {
                Ok(((), delivered)) => delivered,
                Err(error) => {
                    let error = GatewayError::new(
                        error.kind,
                        format!(
                            "tool {} reported an applied change but its fact could not be saved: {}",
                            self.tool_call_id, error.detail,
                        ),
                    );
                    self.remember(&error);
                    return Err(error);
                }
            }
        } else {
            self.journal.publish(update)
        };
        delivered.map_err(|error| {
            let error = GatewayError::new(
                ErrorKind::Lagged,
                format!(
                    "tool {} event publication failed after {}: {}",
                    self.tool_call_id,
                    if durable {
                        "fact commit"
                    } else {
                        "notice production"
                    },
                    error.detail,
                ),
            );
            self.remember(&error);
            error
        })
    }

    fn timing_notice(&self, fields: Document) -> Result<()> {
        let invalid =
            || GatewayError::new(ErrorKind::InvalidInput, "invalid Bash execution timing");
        if !self.bash {
            return Err(invalid());
        }
        if fields.get("tool_call_id").and_then(Value::as_str) != Some(&self.tool_call_id) {
            return Err(invalid());
        }
        let timing = fields.get("timing").ok_or_else(invalid)?;
        let running = timing["running"].as_bool().ok_or_else(invalid)?;
        let elapsed = timing["elapsed_ms"].as_u64().ok_or_else(invalid)?;
        let timeout = timing["timeout_secs"]
            .as_f64()
            .filter(|value| *value > 0.0)
            .ok_or_else(invalid)?;
        self.publish_timing(running, elapsed, Some(timeout))
    }

    fn publish_timing(&self, running: bool, elapsed: u64, timeout: Option<f64>) -> Result<()> {
        self.journal.publish(event(
            &self.context,
            "tool_execution_timing",
            object(json!({
                "tool_call_id": self.tool_call_id,
                "timing": {"running": running, "elapsed_ms": elapsed, "timeout_secs": timeout},
            })),
        ))
    }

    async fn ask(&self, request: Ask, cancel: CancellationToken) -> Result<String> {
        check_cancel(&cancel)?;
        check_cancel(&self.lifetime)?;
        if request.tool_call_id != self.tool_call_id {
            return Err(GatewayError::new(
                ErrorKind::InvalidInput,
                "Ask tool call ID does not match invocation",
            ));
        }
        if request.timeout > std::time::Duration::from_secs(86_400) {
            return Err(GatewayError::new(
                ErrorKind::InvalidInput,
                "Ask timeout out of range",
            ));
        }
        let (tx, mut rx) = oneshot::channel();
        {
            let mut waiters = self.control.waiters.lock().unwrap();
            let std::collections::hash_map::Entry::Vacant(waiter) =
                waiters.entry(self.tool_call_id.clone())
            else {
                return Err(GatewayError::new(
                    ErrorKind::Conflict,
                    "Ask already pending for tool call",
                ));
            };
            waiter.insert(Waiter {
                answer: Some(tx),
                deadline: None,
                token: cancel.clone(),
                lifetime: self.lifetime.clone(),
                claim: None,
                publishing: None,
            });
        }
        let ask = identified(event(
            &self.context,
            "ask",
            object(json!({
                "tool_call_id": self.tool_call_id, "questions": request.questions,
            })),
        ));
        let committed = self
            .journal
            .publish_fact(ask, &cancel, || {
                let deadline = Instant::now() + request.timeout;
                if let Some(waiter) = self
                    .control
                    .waiters
                    .lock()
                    .unwrap()
                    .get_mut(&self.tool_call_id)
                {
                    waiter.deadline = Some(deadline);
                }
                deadline
            })
            .await;
        let (deadline, published) = match committed {
            Ok(value) => value,
            Err(error) => {
                self.control
                    .waiters
                    .lock()
                    .unwrap()
                    .remove(&self.tool_call_id);
                if error.kind != ErrorKind::Cancelled {
                    self.remember(&error);
                }
                return Err(error);
            }
        };
        let answer = match published {
            Ok(()) => tokio::select! {
                biased;
                answer = &mut rx => answer.map_err(|_| cancelled()),
                _ = cancel.cancelled() => Err(cancelled()),
                _ = self.lifetime.cancelled() => Err(cancelled()),
                _ = tokio::time::sleep_until(deadline) => Err(GatewayError::new(ErrorKind::TimedOut, "Ask expired")),
            },
            Err(error) => Err(GatewayError::new(
                ErrorKind::Lagged,
                format!("Ask publication failed: {}", error.detail),
            )),
        };
        // A synchronous delivered admission that already started owns this settlement.
        let publishing = {
            let mut waiters = self.control.waiters.lock().unwrap();
            waiters.get_mut(&self.tool_call_id).and_then(|waiter| {
                waiter.deadline = None;
                waiter.publishing.take()
            })
        };
        if let Some(publishing) = publishing {
            let _ = publishing.await;
        }
        let answer = {
            let mut waiters = self.control.waiters.lock().unwrap();
            waiters.remove(&self.tool_call_id);
            rx.close();
            match answer {
                Ok(_) => answer,
                Err(error) => rx.try_recv().map_err(|_| error),
            }
        };
        if let Err(error) = &answer
            && error.kind == ErrorKind::Lagged
        {
            self.remember(error);
        }
        let (state, text) = match &answer {
            Ok(answer) if answer.content.trim() == ASK_CANCEL => ("cancelled", None),
            Ok(answer) => ("answered", Some(answer.content.as_str())),
            Err(error) if error.kind == ErrorKind::TimedOut => ("expired", None),
            Err(_) => ("interrupted", None),
        };
        let settled = identified(event(
            &self.context,
            "ask_settled",
            object(json!({
                "tool_call_id": self.tool_call_id, "questions": request.questions,
                "state": state, "answer": text,
            })),
        ));
        let token = CancellationToken::new();
        let mut written = self
            .journal
            .publish_fact(settled.clone(), &token, || ())
            .await;
        if written.as_ref().is_err_and(retryable_write) {
            written = self
                .journal
                .publish_fact(settled.clone(), &token, || ())
                .await;
        }
        match written {
            Ok(((), Ok(()))) => {}
            Ok(((), Err(error))) => self.remember(&GatewayError::new(
                ErrorKind::Lagged,
                format!(
                    "Ask settlement was saved but publication failed: {}",
                    error.detail
                ),
            )),
            Err(error) => {
                tracing::error!(kind = ?error.kind, "Ask settlement could not be persisted");
                if error.kind == ErrorKind::WriteUncertain {
                    self.remember(&error);
                }
                let mut report = settled;
                report.uuid = None;
                if let Err(publish) = self.journal.publish(report) {
                    self.remember(&GatewayError::new(
                        ErrorKind::Lagged,
                        format!(
                            "Ask settlement report could not be published: {}",
                            publish.detail
                        ),
                    ));
                }
                let _ = self.journal.publish(event(&self.context, "notice", object(json!({
                    "level": "error", "message": "Ask completed but its settlement could not be saved.",
                }))));
            }
        }
        answer.map(|answer| answer.content)
    }
}

struct ToolChannel(Arc<Invocation>);

#[async_trait]
impl ToolEvents for ToolChannel {
    async fn emit(&self, update: ToolEvent) -> Result<()> {
        let invocation = self.0.clone();
        self.0
            .start(async move { invocation.emit(update).await })
            .await
    }
}

#[async_trait]
impl ToolFeedback for ToolChannel {
    async fn ask(&self, request: Ask, cancel: &CancellationToken) -> Result<String> {
        let invocation = self.0.clone();
        let cancel = cancel.clone();
        self.0
            .start(async move { invocation.ask(request, cancel).await })
            .await
    }

    fn interruption_hint(&self, tool_call_id: &str, hint: String) {
        if tool_call_id == self.0.tool_call_id {
            *self.0.hint.lock().unwrap() = Some(hint);
        }
    }
}

pub(super) struct Execution {
    pub(super) output: ToolOutput,
    record_content: Option<String>,
    pub(super) failure: Option<GatewayError>,
    pub(super) interrupted: bool,
    pub(super) elapsed: Option<u64>,
    pub(super) executed: bool,
    pub(super) notified: bool,
}

impl Execution {
    fn rejected(content: String) -> Self {
        Self {
            output: ToolOutput {
                content,
                media: Vec::new(),
                success: false,
            },
            record_content: None,
            failure: None,
            interrupted: false,
            elapsed: None,
            executed: false,
            notified: false,
        }
    }

    pub(super) fn interrupted(hint: Option<String>) -> Self {
        let content = hint.map_or_else(
            || INTERRUPTED.to_owned(),
            |hint| format!("{hint}\n{INTERRUPTED}"),
        );
        Self {
            interrupted: true,
            ..Self::rejected(content)
        }
    }

    pub(super) fn record(&self, call: &ToolCall) -> Document {
        message_record(
            "tool",
            object(json!({
                "tool_call_id": call.id, "tool_success": self.output.success,
                "content": self.record_content.as_ref().unwrap_or(&self.output.content),
                "media": (!self.output.media.is_empty()).then(|| media_value(&self.output.media, true)),
            })),
        )
    }

    pub(super) fn result_event(
        &self,
        context: &RequestContext,
        model: &str,
        call: &ToolCall,
    ) -> crate::boundary::event::Event {
        event(
            context,
            "tool_call_result",
            object(json!({
                "tool_call_id": call.id, "tool_name": call.name, "tool_args": call.arguments,
                "tool_result": self.output.content, "tool_success": self.output.success,
                "tool_media": media_value(&self.output.media, false), "model": model, "duration_ms": self.elapsed,
            })),
        )
    }

    pub(super) fn turn_event(
        &self,
        context: &RequestContext,
        call: &ToolCall,
    ) -> crate::boundary::event::Event {
        identified(event(
            context,
            "tool_result_turn",
            object(json!({
                "tool_use_id": call.id, "tool_name": call.name, "content": self.output.content,
                "is_error": !self.output.success, "interrupted": self.interrupted.then_some(true),
            })),
        ))
    }
}

impl Runtime {
    pub(super) async fn execute_batch(
        &self,
        context: &RequestContext,
        calls: &[ToolCall],
        generation: &AgentSettings,
        cancel: &CancellationToken,
    ) -> Vec<Execution> {
        let mut executions: Vec<_> = stream::iter((0..calls.len()).map(|index| async move {
            (
                index,
                self.execute_tool(context, &calls[index], generation, cancel)
                    .await,
            )
        }))
        .buffer_unordered(TOOL_CONCURRENCY)
        .collect()
        .await;
        executions.sort_unstable_by_key(|(index, _)| *index);
        executions
            .into_iter()
            .map(|(_, execution)| execution)
            .collect()
    }

    async fn execute_tool(
        &self,
        context: &RequestContext,
        call: &ToolCall,
        generation: &AgentSettings,
        cancel: &CancellationToken,
    ) -> Execution {
        if let Err(error) = self.journal.admit_tool(cancel).await {
            return if error.kind == ErrorKind::Cancelled {
                Execution::interrupted(None)
            } else {
                Execution {
                    failure: Some(error),
                    ..Execution::rejected(
                        "Tool not started because history recovery is required.".into(),
                    )
                }
            };
        }
        let _ = self.journal.publish(event(
            context,
            "tool_call",
            object(json!({
                "tool_call_id": call.id, "tool_name": call.name, "tool_args": call.arguments,
            })),
        ));
        let model = &generation.model.model_name;
        let mut execution = match self.prepare_tool(call) {
            Ok((definition, prepared)) => {
                self.invoke(context, definition, prepared, generation, cancel)
                    .await
            }
            Err(reason) => Execution::rejected(reason),
        };
        let media = &execution.output.media;
        if media.len() > 16
            || media.iter().any(|m| {
                m.id.len() > 256
                    || m.mime.len() > 256
                    || m.name.as_ref().is_some_and(|name| name.len() > 1024)
            })
        {
            execution.output.media.clear();
            execution.failure.get_or_insert_with(|| {
                GatewayError::new(
                    ErrorKind::Overloaded,
                    "tool returned too many or oversized media references",
                )
            });
        }
        let content = std::mem::take(&mut execution.output.content);
        let bounded = self.limit_tool_result(context, content).await;
        execution.output.content = bounded.live;
        execution.record_content = bounded.record;
        for event in [
            execution.result_event(context, model, call),
            execution.turn_event(context, call),
        ] {
            if let Err(error) = self.journal.publish(event) {
                execution.failure.get_or_insert_with(|| {
                    GatewayError::new(
                        ErrorKind::Lagged,
                        format!(
                            "tool {} result publication failed: {}",
                            call.id, error.detail
                        ),
                    )
                });
            }
        }
        execution.notified = true;
        execution
    }

    fn prepare_tool(
        &self,
        call: &ToolCall,
    ) -> std::result::Result<(ToolDefinition, ToolCall), String> {
        if let Some(error) = call
            .arguments_error
            .as_ref()
            .filter(|error| !error.is_empty())
        {
            return Err(format!(
                "Error: tool call '{}' was NOT executed — the arguments you generated are invalid.\n{error}\nPlease re-issue the tool call with corrected arguments.",
                call.name
            ));
        }
        let definition = self
            .tools
            .iter()
            .find(|tool| tool.effective_llm_name() == call.name)
            .ok_or_else(|| {
                format!(
                    "Error: unknown tool: {}, or you don't have permission to use it.",
                    call.name
                )
            })?;
        let allowed: Vec<_> = definition
            .params
            .iter()
            .filter_map(|param| param.get("name")?.as_str())
            .collect();
        if definition.strict_args
            && let Some(unknown) = call
                .arguments
                .keys()
                .filter(|key| !allowed.contains(&key.as_str()))
                .min()
        {
            return Err(format!(
                "Unknown argument '{unknown}' for {}. Use only {}.",
                call.name,
                allowed.join(", ")
            ));
        }
        Ok((definition.clone(), call.clone()))
    }

    async fn invoke(
        &self,
        context: &RequestContext,
        definition: ToolDefinition,
        call: ToolCall,
        generation: &AgentSettings,
        cancel: &CancellationToken,
    ) -> Execution {
        let builtin = definition.namespace == "default";
        let bash = builtin && definition.name == "Bash";
        let file_mutation = builtin && matches!(definition.name.as_str(), "Write" | "Edit");
        let invocation = Arc::new(Invocation {
            journal: self.journal.clone(),
            control: self.control.clone(),
            context: context.clone(),
            tool_call_id: call.id.clone(),
            jobs: AsyncMutex::new(Some(JoinSet::new())),
            lifetime: cancel.child_token(),
            failure: Mutex::new(None),
            hint: Mutex::new(None),
            bash,
        });
        let started = Instant::now();
        if !bash {
            let _ = invocation.publish_timing(true, 0, None);
        }
        let channel = Arc::new(ToolChannel(invocation.clone()));
        let result = AssertUnwindSafe(self.factory.deps.tools.execute(
            ToolRequest {
                context: context.clone(),
                definition,
                call,
                workspace: generation.workspace.clone(),
                model: generation.model.clone(),
                yolo: self.settings.yolo,
                files: Some(self.files.clone()),
                memory: self.memory.clone(),
                feedback: channel.clone(),
                events: channel,
            },
            cancel.clone(),
        ))
        .catch_unwind()
        .await
        .unwrap_or_else(|_| {
            Err(GatewayError::new(
                ErrorKind::Internal,
                "tool executor panicked",
            ))
        });
        let failure = invocation.close().await;
        let elapsed = elapsed_ms(started);
        if !bash {
            let _ = invocation.publish_timing(false, elapsed, None);
        }
        let elapsed = Some(elapsed);
        let hint = invocation.hint.lock().unwrap().take();
        match result {
            Ok(output) => Execution {
                output,
                record_content: None,
                failure,
                interrupted: false,
                elapsed,
                executed: true,
                notified: false,
            },
            Err(error) if error.kind == ErrorKind::Cancelled && cancel.is_cancelled() => {
                Execution {
                    executed: true,
                    failure,
                    ..Execution::interrupted(hint)
                }
            }
            Err(mut error) => {
                if file_mutation
                    && hint.is_some()
                    && error.kind == ErrorKind::WriteUncertain
                    && let Some(cause) = error
                        .source
                        .as_ref()
                        .and_then(|source| source.downcast_ref::<GatewayError>())
                    && failure
                        .as_ref()
                        .is_none_or(|failure| failure.kind != ErrorKind::WriteUncertain)
                {
                    return Execution {
                        executed: true,
                        elapsed,
                        failure: Some(GatewayError::new(cause.kind, &error.detail)),
                        ..Execution::rejected(std::mem::take(&mut error.detail))
                    };
                }
                let error = if error.kind == ErrorKind::WriteUncertain {
                    error
                } else {
                    failure.unwrap_or(error)
                };
                let content = if let Some(hint) = hint {
                    if error.detail.starts_with(&hint) {
                        error.detail.clone()
                    } else {
                        format!("{hint}\n{}", error.detail)
                    }
                } else {
                    format!(
                        "Execution of tool '{}' failed before a result was confirmed.",
                        invocation.tool_call_id
                    )
                };
                Execution {
                    executed: true,
                    elapsed,
                    failure: Some(error),
                    ..Execution::rejected(content)
                }
            }
        }
    }
}
