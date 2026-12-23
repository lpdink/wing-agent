use std::{collections::HashSet, sync::Arc, time::Duration};

use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::boundary::{
    CancellationToken, Document, ErrorKind, GatewayError, Result,
    agent::AgentControl,
    message::RequestContext,
    model::{ContentBlock, ToolCall},
    provider::{
        CacheObservation, ModelCall, ModelFrame, ModelProgress, ModelRequest, StreamSnapshot, Usage,
    },
};

use crate::provider::{interrupt_snapshot, is_incomplete_generation};

use super::{
    Runtime, Turn, check_cancel,
    control::FrozenProgress,
    elapsed_ms,
    history::{compute, document_bytes, event, object, usage_document},
};

const MAX_GENERATION_RETRIES: u64 = 32;
const MAX_GENERATION_DELAY: f64 = 180.0;
const MAX_TOOL_CALLS: usize = 64;
const MAX_STREAM_BYTES: usize = 16 * 1024 * 1024;
const MAX_STREAM_FRAMES: usize = 262_144;

#[derive(Default)]
pub(super) struct Generated {
    pub(super) blocks: Vec<ContentBlock>,
    pub(super) usage: Option<Usage>,
    pub(super) stop_reason: Option<String>,
    attempted_tools: bool,
    unfinished_tools: usize,
    attempt: Option<u32>,
    pub(super) encoded_bytes: usize,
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
        self.refresh_request_configuration(None, cancel).await?;
        let provider = self
            .factory
            .deps
            .config
            .runtime_provider(&self.settings.model.provider_name)?;
        let retries = (provider
            .options
            .get("max_retries")
            .and_then(Value::as_i64)
            .unwrap_or(10)
            .max(0) as u64)
            .min(MAX_GENERATION_RETRIES);
        let delay_cap = provider
            .options
            .get("max_retry_delay")
            .and_then(Value::as_f64)
            .filter(|delay| delay.is_finite() && *delay >= 0.0)
            .unwrap_or(MAX_GENERATION_DELAY)
            .min(MAX_GENERATION_DELAY);
        for attempt in 0..=retries {
            if attempt > 0 {
                check_cancel(cancel)?;
                self.take_configuration(false).await?;
                if !self.can_call(turn.rounds) {
                    return Ok(Generation::MaxTurns);
                }
                self.refresh_request_configuration(None, cancel).await?;
            }
            self.prepare_window(context, std::mem::take(&mut just_compacted), cancel)
                .await?;
            self.journal.reset_draft();
            let (problem, provider_attempt) = match self.generate(context, cancel).await? {
                Generation::Complete(mut generated) => {
                    let has_calls = generated
                        .blocks
                        .iter()
                        .any(|block| matches!(block, ContentBlock::ToolUse(_)));
                    let has_text = !generated.text().trim().is_empty();
                    if (has_calls && generated.valid_calls())
                        || (has_text && !generated.attempted_tools && !has_calls)
                    {
                        return Ok(Generation::Complete(generated));
                    }
                    turn.record_usage(generated.usage.as_ref());
                    let provider_attempt = generated.attempt;
                    if has_text {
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
                interrupted @ Generation::Interrupted { .. } => return Ok(interrupted),
                Generation::Incomplete { attempt } => (
                    "Provider stream ended without authoritative content blocks.",
                    attempt,
                ),
                Generation::MaxTurns => unreachable!("only the retry loop checks the turn limit"),
            };
            if attempt == retries {
                self.control.set_progress(None);
                return Err(GatewayError::new(ErrorKind::Unavailable, problem));
            }
            self.reset_provider_draft(context, provider_attempt).await?;
            check_cancel(cancel)?;
            let retry_in_s = (3.0 * 2.0_f64.powi(attempt.min(30) as i32)).min(delay_cap);
            let _ = self.journal.publish(event(context, "notice", object(json!({
                "level": "warning", "message": format!("{problem} Retrying in {retry_in_s} seconds."),
                "attempt": attempt + 1, "max_attempts": retries, "retry_in_s": retry_in_s,
            }))));
            tokio::select! {
                _ = cancel.cancelled() => return Ok(Generation::Interrupted { partial: Generated::default(), terminal_error: None }),
                _ = tokio::time::sleep(Duration::from_secs_f64(retry_in_s)) => {},
            }
        }
        unreachable!("retry budget has at least one attempt")
    }

    async fn generate(
        &mut self,
        context: &RequestContext,
        cancel: &CancellationToken,
    ) -> Result<Generation> {
        self.refresh_request_configuration(None, cancel).await?;
        self.control.set_progress(None);
        self.provider_attempt = None;
        let snapshot = self.control.request_snapshot()?;
        let child = cancel.child_token();
        let _cancel_on_return = child.clone().drop_guard();
        let started = Instant::now();
        let call = self
            .factory
            .deps
            .provider
            .generate_for_request(
                ModelRequest {
                    snapshot: snapshot.prefix,
                    tail: None,
                    model: snapshot.model,
                    session_id: Some(context.session_id.clone()),
                    media: Some(self.files.clone()),
                    thinking: snapshot.thinking,
                    reasoning_effort: snapshot.reasoning_effort,
                    stream: true,
                    cache_probe: true,
                },
                Some(&context.request_id),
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
        let mut latest_usage = None;
        let mut stop = None;
        let mut bytes = 0_usize;
        let mut frames = 0_usize;
        loop {
            let next = tokio::select! {
                biased;
                _ = cancel.cancelled() => return self.interrupted_stream(context, call, child, seen_attempt, latest_usage, None).await,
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
                            seen_attempt,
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
                frame => frame?,
            };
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
                    if seen_attempt.is_some() || self.journal.draft_published() {
                        self.reset_provider_draft(context, seen_attempt).await?;
                        let _ = self.journal.publish(event(context, "notice", object(json!({
                            "level": "warning", "message": "Provider retried the request. Prior partial output was reset.",
                        }))));
                    }
                    seen_attempt = Some(attempt);
                    self.provider_attempt = seen_attempt;
                    self.control.set_progress(Some(Arc::new(AttemptProgress {
                        attempt,
                        progress: call.progress.clone(),
                    })));
                    latest_usage = None;
                    stop = None;
                }
                ModelFrame::Text(content) if content.is_empty() => {}
                ModelFrame::Text(content) => {
                    self.publish_delta(event(
                        context,
                        "text",
                        object(json!({"content": content})),
                    ))?;
                }
                ModelFrame::Reasoning(content) if content.is_empty() => {}
                ModelFrame::Reasoning(content) => {
                    self.publish_delta(event(
                        context,
                        "reasoning",
                        object(json!({"content": content})),
                    ))?;
                }
                ModelFrame::ToolDelta(delta) => {
                    self.publish_delta(event(
                        context,
                        "tool_call_stream",
                        object(json!({
                            "tool_call_id": delta.id, "tool_name": delta.name,
                            "args_fragment": delta.args_fragment, "is_final": delta.is_final,
                        })),
                    ))?;
                }
                ModelFrame::Usage(usage) => merge_usage(&mut latest_usage, &mut stop, usage),
                ModelFrame::Completed {
                    blocks,
                    usage,
                    tool_attempted,
                    cache_parts,
                } => {
                    let progress = call.progress.clone();
                    let (blocks, encoded_bytes, frozen, unfinished_tools) = compute(
                        &self.factory.workers,
                        &CancellationToken::new(),
                        move || {
                            let encoded_bytes = measure_blocks(&blocks)?;
                            let progress = progress.snapshot();
                            let frozen = Arc::new(FrozenProgress(StreamSnapshot {
                                attempt: seen_attempt.or(progress.attempt),
                                blocks: blocks.clone(),
                                ..StreamSnapshot::default()
                            }));
                            Ok((
                                blocks,
                                encoded_bytes,
                                frozen,
                                progress.unfinished_tool_calls,
                            ))
                        },
                    )
                    .await?;
                    let duration = elapsed_ms(started);
                    merge_usage(&mut latest_usage, &mut stop, usage);
                    if let Some(usage) = &latest_usage {
                        let model = self.settings.model.model_name.clone();
                        let provider = self.settings.model.provider_name.clone();
                        let mut fields = usage_document(usage);
                        fields.shift_remove("request_id");
                        if let Some(reason) = &stop {
                            fields.insert("stop_reason".into(), json!(reason));
                        }
                        fields.extend(object(json!({"provider": provider, "duration_ms": duration, "cache_verdict": "", "cache_diverged": ""})));
                        if !cache_parts.is_empty() {
                            match self
                                .factory
                                .deps
                                .cache
                                .record(
                                    CacheObservation {
                                        session_id: context.session_id.clone(),
                                        parts: cache_parts,
                                        purpose: "main".into(),
                                        model,
                                        provider,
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
                                Err(error) => {
                                    self.publish_failure(
                                        context,
                                        &GatewayError::new(
                                            error.kind,
                                            "Main model cache observation could not be recorded.",
                                        ),
                                    );
                                }
                            }
                        }
                        let _ = self
                            .journal
                            .publish(event(context, "llm_call_metrics", fields));
                    }
                    self.control.set_progress(Some(frozen));
                    return Ok(Generation::Complete(Generated {
                        blocks,
                        usage: latest_usage,
                        stop_reason: stop,
                        attempted_tools: tool_attempted || unfinished_tools > 0,
                        unfinished_tools,
                        attempt: seen_attempt,
                        encoded_bytes,
                    }));
                }
            }
        }
    }
    fn publish_delta(&self, event: crate::boundary::event::Event) -> Result<()> {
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
        mut call: ModelCall,
        cancel: CancellationToken,
        seen_attempt: Option<u32>,
        usage: Option<Usage>,
        mut terminal_error: Option<GatewayError>,
    ) -> Result<Generation> {
        cancel.cancel();
        while let Some(frame) = call.frames.next().await {
            if let Err(error) = frame
                && error.kind != ErrorKind::Cancelled
            {
                terminal_error.get_or_insert(error);
            }
        }
        // The fused stream is exhausted. S5 only materializes its sealed progress here.
        let (attempt, partial) = compute(
            &self.factory.workers,
            &CancellationToken::new(),
            move || {
                let snapshot = tokio::runtime::Handle::current()
                    .block_on(interrupt_snapshot(&mut call, &cancel))?;
                measure_blocks(&snapshot.blocks)?;
                let usage = (snapshot.attempt == seen_attempt)
                    .then_some(usage)
                    .flatten();
                Ok((snapshot.attempt, partial(snapshot.blocks, usage)))
            },
        )
        .await?;
        if attempt != seen_attempt {
            self.reset_provider_draft(context, seen_attempt).await?;
        }
        Ok(Generation::Interrupted {
            partial,
            terminal_error,
        })
    }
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
    if usage.prompt_tokens > 0 || usage.completion_tokens > 0 || usage.cached_tokens > 0 {
        *latest = Some(usage);
    }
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
