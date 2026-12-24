use std::{collections::HashSet, sync::Arc};

use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::boundary::{
    CancellationToken, Document, ErrorKind, GatewayError, Result,
    agent::AgentControl,
    config::ModelBinding,
    message::RequestContext,
    model::{CachePart, ContentBlock, ToolCall},
    provider::{
        CacheObservation, ModelFrame, ModelLease, ModelProgress, ModelRequest, ProviderCall,
        ProviderFrame, RetryNotice, StreamSnapshot, Usage, wait_retry,
    },
};

use crate::provider::{is_context_overflow, is_incomplete_generation};

use super::{
    Runtime, Turn, check_cancel,
    control::FrozenProgress,
    elapsed_ms,
    history::{compute, document_bytes, event, object, usage_document},
};

const MAX_TOOL_CALLS: usize = 64;
const MAX_STREAM_BYTES: usize = 16 * 1024 * 1024;
const MAX_STREAM_FRAMES: usize = 262_144;

#[derive(Default)]
pub(super) struct Generated {
    pub(super) blocks: Vec<ContentBlock>,
    pub(super) model: Option<ModelBinding>,
    pub(super) usage: Option<Usage>,
    pub(super) stop_reason: Option<String>,
    attempted_tools: bool,
    unfinished_tools: usize,
    valid: bool,
    has_text: bool,
    attempt: Option<u32>,
}

impl Generated {
    pub(super) fn text(&self) -> String {
        self.blocks
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text(text) => Some(text.as_str()),
                _ => None,
            })
            .collect()
    }

    pub(super) fn calls(&self) -> Vec<ToolCall> {
        self.blocks
            .iter()
            .filter_map(|block| match block {
                ContentBlock::ToolUse(call) => Some(call.clone()),
                _ => None,
            })
            .collect()
    }

    pub(super) fn usage_wire(&self) -> Option<Document> {
        self.usage.as_ref().map(|usage| {
            object(json!({
                "input_tokens": usage.prompt_tokens, "output_tokens": usage.completion_tokens,
                "cached_tokens": usage.cached_tokens,
            }))
        })
    }

    pub(super) fn wire_stop_reason(&self) -> &str {
        let mapped = match self.stop_reason.as_deref() {
            Some("length" | "max_tokens") => "max_tokens",
            Some("tool_calls" | "function_call" | "tool_use") => "tool_use",
            Some("content_filter" | "refusal") => "refusal",
            Some("stop_sequence") => "stop_sequence",
            Some("pause_turn") => "pause_turn",
            _ => "end_turn",
        };
        if mapped != "max_tokens"
            && self
                .blocks
                .iter()
                .any(|block| matches!(block, ContentBlock::ToolUse(_)))
        {
            "tool_use"
        } else {
            mapped
        }
    }

    pub(super) fn wire_blocks(&self) -> Vec<Value> {
        let thinking: String = self
            .blocks
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Thinking {
                    text,
                    redacted: false,
                    ..
                } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        let text = self.text();
        let mut blocks = Vec::new();
        if !thinking.is_empty() {
            blocks.push(json!({"type": "thinking", "thinking": thinking}));
        }
        if !text.is_empty() {
            blocks.push(json!({"type": "text", "text": text}));
        }
        for block in &self.blocks {
            if let ContentBlock::ToolUse(call) = block {
                blocks.push(json!({"type": "tool_use", "id": call.id, "name": call.name, "input": call.arguments}));
            }
        }
        blocks
    }

    pub(super) fn dream_call_confirmed(&self, calls: &[ToolCall]) -> bool {
        match self.stop_reason.as_deref() {
            Some("stop" | "end_turn" | "stop_sequence") => {
                !self.attempted_tools && calls.is_empty()
            }
            Some("tool_calls" | "tool_use") => {
                self.unfinished_tools == 0 && !calls.is_empty() && self.valid_calls()
            }
            _ => false,
        }
    }

    fn valid_calls(&self) -> bool {
        let mut ids = HashSet::new();
        self.blocks.iter().all(|block| match block {
            ContentBlock::ToolUse(call) => {
                !call.id.is_empty() && ids.len() < MAX_TOOL_CALLS && ids.insert(&call.id)
            }
            _ => true,
        })
    }
}

pub(super) enum Generation {
    Complete(Generated),
    Interrupted {
        partial: Generated,
        terminal_error: Option<GatewayError>,
    },
    Incomplete {
        attempt: Option<u32>,
    },
    MaxTurns,
}

impl Runtime {
    pub(super) async fn generate_validated(
        &mut self,
        context: &RequestContext,
        turn: &mut Turn,
        mut just_compacted: bool,
        cancel: &CancellationToken,
    ) -> Result<Generation> {
        let mut logical_policy = None;
        for attempt in 0.. {
            if attempt > 0 {
                check_cancel(cancel)?;
                self.take_configuration(false).await?;
                if !self.can_call(turn.rounds) {
                    return Ok(Generation::MaxTurns);
                }
            }
            self.refresh_request_configuration(None, cancel).await?;
            let port = self.factory.deps.provider.clone();
            let lease = port
                .clone()
                .prepare_model(&self.settings.model, cancel)
                .await?;
            let policy = match logical_policy {
                Some(policy) => policy,
                None => {
                    let policy = match lease.retry_policy() {
                        Some(policy) => policy,
                        None => {
                            let configured = self
                                .factory
                                .deps
                                .config
                                .runtime_provider(&lease.model().provider_name)?;
                            port.generation_retry_policy(&configured, cancel).await?
                        }
                    };
                    logical_policy = Some(policy);
                    policy
                }
            };
            policy.check_initial()?;
            self.prepare_leased_window(
                context,
                std::mem::take(&mut just_compacted),
                cancel,
                lease.clone(),
            )
            .await?;
            self.journal.reset_draft();
            let (problem, provider_attempt) = match self
                .generate(context, lease.as_ref(), cancel)
                .await?
            {
                Generation::Complete(mut generated) => {
                    generated.model = Some(lease.model().clone());
                    if generated.valid {
                        return Ok(Generation::Complete(generated));
                    }
                    turn.record_usage(generated.usage.as_ref());
                    let provider_attempt = generated.attempt;
                    if generated.has_text {
                        generated
                            .blocks
                            .retain(|block| !matches!(block, ContentBlock::ToolUse(_)));
                        self.commit_rejected_text(generated).await?;
                        (
                            "Model generated text with unclosed or invalid tool calls. The text was saved.",
                            provider_attempt,
                        )
                    } else {
                        (
                            "Model generated neither text nor complete, uniquely identified tool calls.",
                            provider_attempt,
                        )
                    }
                }
                Generation::Interrupted {
                    mut partial,
                    terminal_error,
                } => {
                    partial.model = Some(lease.model().clone());
                    return Ok(Generation::Interrupted {
                        partial,
                        terminal_error,
                    });
                }
                Generation::Incomplete { attempt } => (
                    "Provider stream ended without authoritative content blocks.",
                    attempt,
                ),
                Generation::MaxTurns => unreachable!("only the retry loop checks the turn limit"),
            };
            if u64::from(attempt) >= policy.max_retries {
                self.discard_terminal_draft(context, provider_attempt).await;
                if let Some(owner) = &self.compaction.owner {
                    owner.generation_retry(true);
                }
                return Err(GatewayError::new(
                    ErrorKind::Unavailable,
                    format!("invalid generation: {problem}"),
                ));
            }
            self.reset_provider_draft(context, provider_attempt).await?;
            check_cancel(cancel)?;
            let delay = policy.delay_after(attempt + 1)?;
            self.publish_delta(event(
                context,
                "notice",
                retry_fields(problem, attempt + 1, policy.max_retries, delay),
            ))?;
            if let Some(owner) = &self.compaction.owner {
                owner.generation_retry(false);
            }
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Ok(Generation::Interrupted { partial: Generated::default(), terminal_error: None }),
                _ = wait_retry(delay) => {},
            }
        }
        unreachable!("retry policy stops at the budget or the Python float conversion boundary")
    }

    pub(super) async fn discard_terminal_draft(
        &mut self,
        context: &RequestContext,
        attempt: Option<u32>,
    ) {
        if let Err(error) = self.reset_provider_draft(context, attempt).await {
            self.publish_failure(context, &error);
        }
    }

    async fn generate(
        &mut self,
        context: &RequestContext,
        lease: &dyn ModelLease,
        cancel: &CancellationToken,
    ) -> Result<Generation> {
        self.control.set_progress(None);
        self.provider_attempt = None;
        let snapshot = self.control.request_snapshot()?;
        let child = cancel.child_token();
        let _cancel_on_return = child.clone().drop_guard();
        let started = Instant::now();
        let call = lease
            .generate_observed(
                ModelRequest {
                    snapshot: snapshot.prefix,
                    tail: None,
                    model: lease.model().clone(),
                    session_id: Some(context.session_id.clone()),
                    media: Some(self.files.clone()),
                    thinking: snapshot.thinking,
                    reasoning_effort: snapshot.reasoning_effort,
                    stream: true,
                    cache_probe: true,
                },
                Some(context.request_id.clone()),
                child.clone(),
            )
            .await;
        let mut call = match call {
            Err(error) if is_incomplete_generation(&error) => {
                return Ok(Generation::Incomplete { attempt: None });
            }
            other => other?,
        };
        call.frames = Box::pin(call.frames.fuse());
        let mut seen_attempt = None;
        let mut waiting_for_retry = false;
        let mut latest_usage = None;
        let mut attempt_reported_usage = false;
        let mut cache_recorded = false;
        let mut stop = None;
        let mut bytes = 0_usize;
        let mut frames = 0_usize;
        loop {
            let next = tokio::select! {
                biased;
                _ = cancel.cancelled() => return self.interrupted_stream(context, call, child, waiting_for_retry, latest_usage, None).await,
                frame = call.frames.next() => frame,
            };
            let Some(next) = next else {
                return Ok(Generation::Incomplete {
                    attempt: seen_attempt,
                });
            };
            let frame = match next {
                Err(error) if cancel.is_cancelled() => {
                    let terminal_error = (error.kind != ErrorKind::Cancelled).then_some(error);
                    return self
                        .interrupted_stream(
                            context,
                            call,
                            child,
                            waiting_for_retry,
                            latest_usage,
                            terminal_error,
                        )
                        .await;
                }
                Err(error) if is_incomplete_generation(&error) => {
                    return Ok(Generation::Incomplete {
                        attempt: seen_attempt,
                    });
                }
                Ok(ProviderFrame::Retry(delivery)) => {
                    if seen_attempt != Some(delivery.notice.attempt) || waiting_for_retry {
                        return Err(GatewayError::new(
                            ErrorKind::Internal,
                            "model provider sent a retry for an inactive attempt",
                        ));
                    }
                    self.reset_provider_draft(context, seen_attempt).await?;
                    waiting_for_retry = true;
                    latest_usage = None;
                    stop = None;
                    check_cancel(cancel)?;
                    self.publish_delta(event(
                        context,
                        "notice",
                        transport_retry_fields(&delivery.notice),
                    ))?;
                    delivery.acknowledge();
                    continue;
                }
                Ok(ProviderFrame::Model(frame)) => frame,
                Err(error) => return Err(error),
            };
            if matches!(frame, ModelFrame::AttemptStarted(_)) {
                bytes = 0;
                frames = 0;
            }
            frames += 1;
            bytes = bytes.saturating_add(match &frame {
                ModelFrame::Text(text) | ModelFrame::Reasoning(text) => text.len(),
                ModelFrame::ToolDelta(delta) => {
                    delta.args_fragment.len() + delta.id.len() + delta.name.len()
                }
                _ => 0,
            });
            if bytes > MAX_STREAM_BYTES || frames > MAX_STREAM_FRAMES {
                return Err(GatewayError::new(
                    ErrorKind::Overloaded,
                    "model stream exceeded the agent budget",
                ));
            }
            match frame {
                ModelFrame::AttemptStarted(attempt) => {
                    if seen_attempt.is_some_and(|previous| attempt <= previous) {
                        return Err(GatewayError::new(
                            ErrorKind::Internal,
                            "model provider sent a non-increasing attempt number",
                        ));
                    }
                    if !waiting_for_retry
                        && (seen_attempt.is_some() || self.journal.draft_published())
                    {
                        self.reset_provider_draft(context, seen_attempt).await?;
                        let _ = self.journal.publish(event(context, "notice", object(json!({
                            "level": "warning", "message": "Provider retried the request. Prior partial output was reset.",
                        }))));
                    }
                    waiting_for_retry = false;
                    seen_attempt = Some(attempt);
                    self.provider_attempt = seen_attempt;
                    self.control.set_progress(Some(Arc::new(AttemptProgress {
                        attempt,
                        progress: call.progress.clone(),
                    })));
                    latest_usage = None;
                    attempt_reported_usage = false;
                    stop = None;
                }
                ModelFrame::Text(content) if content.is_empty() => {}
                ModelFrame::Text(content) => {
                    self.publish_delta(event(
                        context,
                        "text",
                        Document::from_iter([("content".into(), Value::String(content))]),
                    ))?;
                }
                ModelFrame::Reasoning(content) if content.is_empty() => {}
                ModelFrame::Reasoning(content) => {
                    self.publish_delta(event(
                        context,
                        "reasoning",
                        Document::from_iter([("content".into(), Value::String(content))]),
                    ))?;
                }
                ModelFrame::ToolDelta(delta) => {
                    self.publish_delta(event(
                        context,
                        "tool_call_stream",
                        Document::from_iter([
                            ("tool_call_id".into(), Value::String(delta.id)),
                            ("tool_name".into(), Value::String(delta.name)),
                            ("args_fragment".into(), Value::String(delta.args_fragment)),
                            ("is_final".into(), Value::Bool(delta.is_final)),
                        ]),
                    ))?;
                }
                ModelFrame::Usage(usage) => {
                    if has_usage(&usage)
                        && let Some(parts) = call.progress.cache_parts()
                    {
                        let record = if cache_recorded { &[] } else { &parts[..] };
                        self.publish_usage(
                            context,
                            lease.model(),
                            &usage,
                            record,
                            elapsed_ms(started),
                            cancel,
                        )
                        .await;
                        attempt_reported_usage = true;
                        cache_recorded = true;
                    }
                    merge_usage(&mut latest_usage, &mut stop, usage);
                }
                ModelFrame::Completed {
                    blocks,
                    usage,
                    tool_attempted,
                    cache_parts,
                } => {
                    let progress = call.progress.clone();
                    let (blocks, frozen, attempted_tools, unfinished_tools, valid, has_text) =
                        compute(
                            &self.factory.workers,
                            &CancellationToken::new(),
                            move || {
                                measure_blocks(&blocks)?;
                                let progress = progress.snapshot();
                                let frozen = Arc::new(FrozenProgress(StreamSnapshot {
                                    attempt: seen_attempt.or(progress.attempt),
                                    blocks: blocks.clone(),
                                    ..StreamSnapshot::default()
                                }));
                                let unfinished_tools = progress.unfinished_tool_calls;
                                let attempted_tools = tool_attempted || unfinished_tools > 0;
                                let (valid, has_text) =
                                    validate_blocks(&blocks, unfinished_tools > 0);
                                Ok((
                                    blocks,
                                    frozen,
                                    attempted_tools,
                                    unfinished_tools,
                                    valid,
                                    has_text,
                                ))
                            },
                        )
                        .await?;
                    merge_usage(&mut latest_usage, &mut stop, usage);
                    if let Some(usage) = &mut latest_usage {
                        usage.stop_reason.clone_from(&stop);
                        if !attempt_reported_usage {
                            let record = if cache_recorded {
                                &[]
                            } else {
                                &cache_parts[..]
                            };
                            self.publish_usage(
                                context,
                                lease.model(),
                                usage,
                                record,
                                elapsed_ms(started),
                                cancel,
                            )
                            .await;
                        }
                    }
                    self.control.set_progress(Some(frozen));
                    return Ok(Generation::Complete(Generated {
                        blocks,
                        model: None,
                        usage: latest_usage,
                        stop_reason: stop,
                        attempted_tools,
                        unfinished_tools,
                        valid,
                        has_text,
                        attempt: seen_attempt,
                    }));
                }
            }
        }
    }
    async fn publish_usage(
        &self,
        context: &RequestContext,
        model: &ModelBinding,
        usage: &Usage,
        parts: &[CachePart],
        duration: u64,
        cancel: &CancellationToken,
    ) {
        let mut fields = usage_document(usage);
        fields.shift_remove("request_id");
        if usage.model.is_empty() {
            fields.insert("model".into(), json!(model.model_name));
        }
        fields.extend(object(
            json!({"provider": model.provider_name, "duration_ms": duration,
            "cache_verdict": "", "cache_diverged": ""}),
        ));
        if !parts.is_empty() {
            match self
                .factory
                .deps
                .cache
                .record(
                    CacheObservation {
                        session_id: context.session_id.clone(),
                        parts: parts.to_vec(),
                        purpose: "main".into(),
                        model: model.model_name.clone(),
                        provider: model.provider_name.clone(),
                        prompt_tokens: usage.prompt_tokens,
                        cached_tokens: usage.cached_tokens,
                        advance_head: true,
                    },
                    cancel,
                )
                .await
            {
                Ok(Some(observed)) => {
                    for (key, wire) in [
                        ("expected", "cache_expected_tokens"),
                        ("verdict", "cache_verdict"),
                        ("diverged", "cache_diverged"),
                    ] {
                        if let Some(value) = observed.get(key) {
                            fields.insert(wire.into(), value.clone());
                        }
                    }
                }
                Ok(None) => {}
                Err(error) if error.kind == ErrorKind::Cancelled && cancel.is_cancelled() => return,
                Err(error) => self.publish_failure(
                    context,
                    &GatewayError::new(
                        error.kind,
                        "Main model cache observation could not be recorded.",
                    ),
                ),
            }
        }
        let _ = self
            .journal
            .publish(event(context, "llm_call_metrics", fields));
    }

    pub(super) fn publish_delta(&self, event: crate::boundary::event::Event) -> Result<()> {
        self.journal.publish(event).map_err(|error| {
            GatewayError::new(
                ErrorKind::Lagged,
                format!("live model output could not be published: {}", error.detail),
            )
        })
    }

    async fn interrupted_stream(
        &mut self,
        context: &RequestContext,
        mut call: ProviderCall,
        cancel: CancellationToken,
        mut discarded: bool,
        usage: Option<Usage>,
        mut terminal_error: Option<GatewayError>,
    ) -> Result<Generation> {
        let seen_attempt = self.provider_attempt;
        cancel.cancel();
        while let Some(frame) = call.frames.next().await {
            match frame {
                Ok(ProviderFrame::Retry(delivery))
                    if seen_attempt == Some(delivery.notice.attempt) =>
                {
                    discarded = true;
                }
                Err(error) if error.kind != ErrorKind::Cancelled => {
                    terminal_error.get_or_insert(error);
                }
                _ => {}
            }
        }
        let terminal_error = terminal_error.filter(|error| {
            let incomplete = is_incomplete_generation(error);
            discarded |= incomplete || is_context_overflow(error);
            !incomplete
        });
        discarded |= seen_attempt.is_some() && seen_attempt == call.progress.discarded_attempt();
        let partial = if discarded {
            if let Err(error) = self.reset_provider_draft(context, seen_attempt).await {
                if terminal_error.is_none() {
                    return Err(error);
                }
                self.publish_failure(context, &error);
            }
            Generated::default()
        } else {
            compute(
                &self.factory.workers,
                &CancellationToken::new(),
                move || {
                    let snapshot = call.progress.snapshot();
                    if snapshot.attempt == seen_attempt {
                        measure_blocks(&snapshot.blocks)?;
                        Ok(partial(snapshot.blocks, usage))
                    } else {
                        Ok(Generated::default())
                    }
                },
            )
            .await?
        };
        Ok(Generation::Interrupted {
            partial,
            terminal_error,
        })
    }
}

pub(super) fn transport_retry_fields(notice: &RetryNotice) -> Document {
    retry_fields(
        &notice.detail,
        notice.attempt,
        notice.max_attempts,
        notice.delay,
    )
}

fn retry_fields(problem: &str, attempt: u32, max_attempts: u64, retry_in_s: f64) -> Document {
    object(json!({
        "level": "warning", "message": format!("{problem} Retrying in {retry_in_s} seconds."),
        "attempt": attempt, "max_attempts": max_attempts, "retry_in_s": retry_in_s,
    }))
}

struct AttemptProgress {
    attempt: u32,
    progress: Arc<dyn ModelProgress>,
}

impl ModelProgress for AttemptProgress {
    fn snapshot(&self) -> StreamSnapshot {
        let snapshot = self.progress.snapshot();
        if snapshot.attempt == Some(self.attempt) {
            snapshot
        } else {
            StreamSnapshot {
                attempt: Some(self.attempt),
                ..StreamSnapshot::default()
            }
        }
    }
}

fn validate_blocks(blocks: &[ContentBlock], unfinished_tools: bool) -> (bool, bool) {
    let has_text = blocks
        .iter()
        .any(|block| matches!(block, ContentBlock::Text(text) if !text.trim().is_empty()));
    let mut ids = HashSet::new();
    for block in blocks {
        if let ContentBlock::ToolUse(call) = block
            && (call.id.is_empty() || ids.len() == MAX_TOOL_CALLS || !ids.insert(&call.id))
        {
            return (false, has_text);
        }
    }
    (!ids.is_empty() || (has_text && !unfinished_tools), has_text)
}

fn measure_blocks(blocks: &[ContentBlock]) -> Result<usize> {
    if blocks.len() > 4096 {
        return Err(GatewayError::new(
            ErrorKind::Overloaded,
            "model returned too many content blocks",
        ));
    }
    let mut bytes = 0_usize;
    for block in blocks {
        bytes = bytes.saturating_add(match block {
            ContentBlock::Text(text) => text.len(),
            ContentBlock::Thinking {
                text, signature, ..
            } => text.len() + signature.as_ref().map_or(0, String::len),
            ContentBlock::ToolUse(call) => {
                if call.id.len() > 4096 || call.name.len() > 4096 {
                    return Err(GatewayError::new(
                        ErrorKind::Overloaded,
                        "model tool call identifier exceeds its budget",
                    ));
                }
                document_bytes(&call.arguments)?
                    + call.name.len()
                    + call.id.len()
                    + call.arguments_error.as_ref().map_or(0, String::len)
            }
        });
        if bytes > MAX_STREAM_BYTES {
            return Err(GatewayError::new(
                ErrorKind::Overloaded,
                "model content blocks exceeded the agent budget",
            ));
        }
    }
    Ok(bytes.saturating_mul(6).saturating_add(blocks.len() * 128))
}

fn merge_usage(latest: &mut Option<Usage>, stop: &mut Option<String>, usage: Usage) {
    if usage.stop_reason.is_some() {
        stop.clone_from(&usage.stop_reason);
    }
    if has_usage(&usage) {
        *latest = Some(usage);
    }
}

fn has_usage(usage: &Usage) -> bool {
    usage.prompt_tokens > 0 || usage.completion_tokens > 0 || usage.cached_tokens > 0
}

fn partial(mut blocks: Vec<ContentBlock>, usage: Option<Usage>) -> Generated {
    let mut ids = HashSet::new();
    blocks.retain(|block| match block {
        ContentBlock::ToolUse(call) => {
            !call.id.is_empty() && ids.len() < MAX_TOOL_CALLS && ids.insert(call.id.clone())
        }
        _ => true,
    });
    Generated {
        blocks,
        usage,
        stop_reason: Some("interrupted".into()),
        ..Generated::default()
    }
}

#[cfg(test)]
mod dream_tests {
    use super::*;

    #[test]
    fn only_authoritative_complete_main_batches_count_for_dream() {
        let mut generated = Generated {
            stop_reason: Some("tool_use".into()),
            blocks: vec![ContentBlock::ToolUse(ToolCall {
                id: "finished".into(),
                name: "Bash".into(),
                arguments: Document::new(),
                arguments_error: None,
            })],
            attempted_tools: true,
            unfinished_tools: 1,
            ..Generated::default()
        };
        assert!(!generated.dream_call_confirmed(&generated.calls()));
        generated.unfinished_tools = 0;
        assert!(generated.dream_call_confirmed(&generated.calls()));
        generated.stop_reason = Some("end_turn".into());
        assert!(!generated.dream_call_confirmed(&[]));
        generated.attempted_tools = false;
        assert!(generated.dream_call_confirmed(&[]));
    }
}
