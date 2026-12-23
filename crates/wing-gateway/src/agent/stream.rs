use std::{collections::HashSet, sync::Arc, time::Duration};

use futures_util::StreamExt;
use serde_json::{Value, json};
use tokio::time::Instant;

use crate::boundary::{
    CancellationToken, Document, ErrorKind, GatewayError, Result,
    agent::AgentControl,
    event::Audience,
    message::RequestContext,
    model::{ContentBlock, ToolCall},
    provider::{CacheObservation, ModelFrame, ModelRequest, StreamSnapshot, Usage},
};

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
    pub(super) usage: Option<Usage>,
    pub(super) stop_reason: Option<String>,
    attempted_tools: bool,
    visible_draft: bool,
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
    Interrupted(Generated),
    Incomplete { visible_draft: bool },
}

impl Runtime {
    pub(super) async fn generate_validated(
        &mut self,
        context: &RequestContext,
        turn: &mut Turn,
        cancel: &CancellationToken,
    ) -> Result<Generation> {
        let config = self.factory.deps.config.snapshot()?;
        let provider = config.provider(&self.settings.model.provider_name)?;
        let retries = provider
            .options
            .get("max_retries")
            .and_then(Value::as_i64)
            .unwrap_or(10)
            .max(0) as u64;
        let delay_cap = provider
            .options
            .get("max_retry_delay")
            .and_then(Value::as_f64)
            .filter(|delay| delay.is_finite() && *delay >= 0.0)
            .unwrap_or(180.0);
        for attempt in 0..=retries {
            let (problem, visible_draft) = match self.generate(context, cancel).await? {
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
                    let visible_draft = generated.visible_draft;
                    if has_text {
                        generated
                            .blocks
                            .retain(|block| !matches!(block, ContentBlock::ToolUse(_)));
                        self.commit_assistant(context, generated, Vec::new(), Vec::new(), cancel)
                            .await?;
                        (
                            "Model generated text with unclosed or invalid tool calls. The text was saved.",
                            visible_draft,
                        )
                    } else {
                        (
                            "Model generated neither text nor complete, uniquely identified tool calls.",
                            visible_draft,
                        )
                    }
                }
                Generation::Interrupted(partial) => return Ok(Generation::Interrupted(partial)),
                Generation::Incomplete { visible_draft } => (
                    "Provider stream ended without authoritative content blocks.",
                    visible_draft,
                ),
            };
            self.control.set_progress(None);
            if visible_draft {
                return Err(GatewayError::new(
                    ErrorKind::Unavailable,
                    format!(
                        "{problem} Live output was already published; restarting requires a session refresh."
                    ),
                ));
            }
            if attempt == retries {
                return Err(GatewayError::new(ErrorKind::Unavailable, problem));
            }
            let retry_in_s = (3.0 * 2.0_f64.powi(attempt.min(30) as i32)).min(delay_cap);
            let _ = self.journal.publish(event(context, "notice", object(json!({
                "level": "warning", "message": format!("{problem} Retrying in {retry_in_s} seconds."),
                "attempt": attempt + 1, "max_attempts": retries.saturating_add(1), "retry_in_s": retry_in_s,
            }))));
            tokio::select! {
                _ = cancel.cancelled() => return Ok(Generation::Interrupted(Generated::default())),
                _ = tokio::time::sleep(Duration::from_secs_f64(retry_in_s)) => {},
            }
        }
        unreachable!("retry budget has at least one attempt")
    }

    async fn generate(
        &self,
        context: &RequestContext,
        cancel: &CancellationToken,
    ) -> Result<Generation> {
        check_cancel(cancel)?;
        self.control.set_progress(None);
        let snapshot = self.control.request_snapshot()?;
        let child = cancel.child_token();
        let _cancel_on_return = child.clone().drop_guard();
        let started = Instant::now();
        let mut call = self
            .factory
            .deps
            .provider
            .generate(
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
                child,
            )
            .await?;
        self.control.set_progress(Some(call.progress.clone()));
        let mut seen_attempt = None;
        let mut latest_usage = None;
        let mut stop = None;
        let mut bytes = 0_usize;
        let mut frames = 0_usize;
        let mut visible_draft = false;
        loop {
            let next = tokio::select! {
                biased;
                _ = cancel.cancelled() => return self.interrupted_stream(call.progress.clone(), latest_usage).await,
                frame = call.frames.next() => frame,
            };
            let Some(next) = next else {
                return Ok(Generation::Incomplete { visible_draft });
            };
            let frame = match next {
                Err(error) if error.kind == ErrorKind::Cancelled && cancel.is_cancelled() => {
                    return self
                        .interrupted_stream(call.progress.clone(), latest_usage)
                        .await;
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
                    if visible_draft {
                        return Err(GatewayError::new(
                            ErrorKind::Unavailable,
                            "Provider restarted after publishing draft output; restarting requires a session refresh.",
                        ));
                    }
                    if seen_attempt.is_some() {
                        let _ = self.journal.publish(event(context, "notice", object(json!({
                            "level": "warning", "message": "Provider retried the request. Prior partial output was reset.",
                        }))));
                    }
                    seen_attempt = Some(attempt);
                    latest_usage = None;
                    stop = None;
                }
                ModelFrame::Text(content) if content.is_empty() => {}
                ModelFrame::Text(content) => {
                    visible_draft |= self
                        .journal
                        .publish(event(context, "text", object(json!({"content": content}))))
                        .is_ok();
                }
                ModelFrame::Reasoning(content) if content.is_empty() => {}
                ModelFrame::Reasoning(content) => {
                    visible_draft |= self
                        .journal
                        .publish(event(
                            context,
                            "reasoning",
                            object(json!({"content": content})),
                        ))
                        .is_ok();
                }
                ModelFrame::ToolDelta(delta) => {
                    visible_draft |= self
                        .journal
                        .publish(event(
                            context,
                            "tool_call_stream",
                            object(json!({
                                "tool_call_id": delta.id, "tool_name": delta.name,
                                "args_fragment": delta.args_fragment, "is_final": delta.is_final,
                            })),
                        ))
                        .is_ok();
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
                    let final_stop = usage.stop_reason.clone();
                    merge_usage(&mut latest_usage, &mut stop, usage);
                    if let Some(usage) = &latest_usage {
                        let model = self.settings.model.model_name.clone();
                        let provider = self.settings.model.provider_name.clone();
                        let mut fields = usage_document(usage);
                        fields.shift_remove("request_id");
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
                                    tracing::warn!(kind = ?error.kind, "model cache observation could not be recorded")
                                }
                            }
                        }
                        let _ = self
                            .journal
                            .publish(event(context, "llm_call_metrics", fields));
                        if let Some(client) = &context.client_id {
                            let _ = self.journal.publish_to(
                                Audience::Client(client.clone()),
                                event(
                                    context,
                                    "llm_call_finished",
                                    object(json!({"stop_reason": final_stop})),
                                ),
                            );
                        }
                    }
                    self.control.set_progress(Some(frozen));
                    return Ok(Generation::Complete(Generated {
                        blocks,
                        usage: latest_usage,
                        stop_reason: stop,
                        attempted_tools: tool_attempted || unfinished_tools > 0,
                        visible_draft,
                        encoded_bytes,
                    }));
                }
            }
        }
    }
    async fn interrupted_stream(
        &self,
        progress: Arc<dyn crate::boundary::provider::ModelProgress>,
        usage: Option<Usage>,
    ) -> Result<Generation> {
        compute(
            &self.factory.workers,
            &CancellationToken::new(),
            move || {
                let blocks = progress.snapshot().blocks;
                measure_blocks(&blocks)?;
                Ok(Generation::Interrupted(partial(blocks, usage)))
            },
        )
        .await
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
