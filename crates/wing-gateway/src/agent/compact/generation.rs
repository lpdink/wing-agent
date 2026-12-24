use std::sync::Arc;

use futures_util::StreamExt;
use serde_json::json;

use crate::provider::token_count::USAGE_KEYS;

use crate::boundary::{
    CancellationToken, Document, ErrorKind, GatewayError, Result,
    agent::AgentRequestSnapshot,
    message::RequestContext,
    model::{ContentBlock, ModelContent, ModelMessage},
    provider::{CacheObservation, ModelFrame, ModelLease, ModelRequest, ProviderFrame, Usage},
};

use super::super::{
    Factory, check_cancel, document_bytes,
    history::{self, Journal, object},
    stream::transport_retry_fields,
};
use super::{
    AUX_KEY, AUX_WRITE_GUARD, Candidate, CompactionSignal, HistoryOwner, MAX_COMPACT_BYTES,
    discard_guarded, project, template,
};

const MAX_SUMMARY_BYTES: usize = 4 * 1024 * 1024;

pub(super) struct Plan {
    pub(super) snapshot: AgentRequestSnapshot,
    pub(super) lease: Option<Arc<dyn ModelLease>>,
    pub(super) records: Vec<Arc<Document>>,
    pub(super) start: String,
    pub(super) end: String,
    pub(super) instruction: Option<String>,
}

pub(super) struct Compactor {
    pub(super) factory: Factory,
    pub(super) journal: Arc<Journal>,
    pub(super) owner: Option<Arc<dyn HistoryOwner>>,
    pub(super) context: RequestContext,
    pub(super) mode: &'static str,
}

impl Compactor {
    pub(super) fn observe(&self, signal: CompactionSignal<'_>) {
        tracing::debug!(session_id = %self.context.session_id, mode = self.mode, ?signal, "agent compaction");
        if let Some(owner) = &self.owner {
            owner.compaction_observed(&self.context.session_id, self.mode, signal);
        }
    }

    pub(super) async fn generate(
        &self,
        plan: Plan,
        cancel: &CancellationToken,
    ) -> Result<Candidate> {
        self.observe(CompactionSignal::Started);
        let started = std::time::Instant::now();
        let mut usage = None;
        let (result, outcome) = match self.request(plan, &mut usage, cancel).await {
            Ok(candidate) => (Ok(candidate), "generated"),
            Err(error) => {
                let outcome = if error.kind == ErrorKind::Cancelled {
                    "cancelled"
                } else if error.detail == "can't extract summary" {
                    "missing_tags"
                } else if error.detail == "compact provider returned no response" {
                    "no_response"
                } else {
                    "provider_error"
                };
                (Err(error), outcome)
            }
        };
        self.observe(CompactionSignal::Generation {
            outcome,
            elapsed: started.elapsed(),
            usage: usage.as_ref(),
        });
        result
    }

    async fn request(
        &self,
        plan: Plan,
        final_usage: &mut Option<Usage>,
        cancel: &CancellationToken,
    ) -> Result<Candidate> {
        let Plan {
            mut snapshot,
            lease,
            records,
            start,
            end,
            instruction,
        } = plan;
        let lease = match lease {
            Some(lease) => lease,
            None => {
                self.factory
                    .deps
                    .provider
                    .clone()
                    .prepare_model(&snapshot.model, cancel)
                    .await?
            }
        };
        let count = records.len();
        let original = snapshot.prefix.messages.clone();
        snapshot.prefix.messages = history::compute_bulk(cancel, move || {
            Ok(original[..count + 1]
                .iter()
                .cloned()
                .map(template::without_media)
                .collect())
        })
        .await?;
        let provider_name = lease.model().provider_name.clone();
        let model_name = lease.model().model_name.clone();
        let token = cancel.child_token();
        let _stop = token.clone().drop_guard();
        let mut call = lease
            .generate_observed(
                ModelRequest {
                    snapshot: snapshot.prefix,
                    tail: Some(ModelMessage {
                        uuid: None,
                        content: ModelContent::User {
                            text: template::instruction(instruction.as_deref()),
                            media: Vec::new(),
                            origin_session_id: None,
                        },
                    }),
                    model: lease.model().clone(),
                    session_id: Some(self.context.session_id.clone()),
                    media: None,
                    thinking: snapshot.thinking,
                    reasoning_effort: snapshot.reasoning_effort,
                    stream: false,
                    cache_probe: true,
                },
                (self.mode != "manual").then(|| self.context.request_id.clone()),
                token,
            )
            .await?;
        let mut response = None;
        while let Some(frame) = call.frames.next().await {
            let frame = match frame? {
                ProviderFrame::Retry(delivery) => {
                    check_cancel(cancel)?;
                    self.journal.publish(history::event(
                        &self.context,
                        "notice",
                        transport_retry_fields(&delivery.notice),
                    ))?;
                    delivery.acknowledge();
                    continue;
                }
                ProviderFrame::Model(frame) => frame,
            };
            match frame {
                ModelFrame::AttemptStarted(_) => response = None,
                ModelFrame::Completed {
                    blocks,
                    usage,
                    tool_attempted,
                    cache_parts,
                } => {
                    response = Some((blocks, usage, tool_attempted, cache_parts));
                }
                _ => {}
            }
        }
        check_cancel(cancel)?;
        let (blocks, usage, tools, parts) = response.ok_or_else(|| {
            GatewayError::new(
                ErrorKind::Unavailable,
                "compact provider returned no response",
            )
        })?;
        *final_usage = Some(usage.clone());
        let (compact_content, format) = history::compute_bulk(cancel, move || {
            let mut text = String::new();
            let mut attempted = tools;
            for block in blocks {
                match block {
                    ContentBlock::Text(part) => {
                        if text.len().saturating_add(part.len()) > MAX_SUMMARY_BYTES {
                            return Err(GatewayError::new(
                                ErrorKind::Overloaded,
                                "compact summary exceeds its byte budget",
                            ));
                        }
                        text.push_str(&part);
                    }
                    ContentBlock::ToolUse(_) => attempted = true,
                    ContentBlock::Thinking { .. } => {}
                }
            }
            let Some((summary, format)) = template::extract(&text, attempted) else {
                return Ok((None, "missing_tags"));
            };
            let (interval, _) = project(&records, None)?;
            let content = template::render(&summary, &interval, &records);
            if content.len() > MAX_COMPACT_BYTES {
                return Err(GatewayError::new(
                    ErrorKind::Overloaded,
                    "compact node exceeds its byte budget",
                ));
            }
            Ok((Some(content), format))
        })
        .await?;
        self.observe(CompactionSignal::Output(format));
        let compact_content = compact_content
            .ok_or_else(|| GatewayError::new(ErrorKind::InvalidInput, "can't extract summary"))?;
        let cache_counts = [usage.token_count(0), usage.token_count(2)];
        let cache_counts =
            cache_counts.map(|count| count.as_u64().filter(|&n| i64::try_from(n).is_ok()));
        if !parts.is_empty() && cache_counts.iter().any(Option::is_none) {
            tracing::warn!("compaction token counts exceed the cache ledger range");
        }
        if !parts.is_empty()
            && let [Some(prompt_tokens), Some(cached_tokens)] = cache_counts
            && let Err(error) = self
                .factory
                .deps
                .cache
                .record(
                    CacheObservation {
                        session_id: self.context.session_id.clone(),
                        parts,
                        purpose: "compact".into(),
                        model: model_name,
                        provider: provider_name,
                        prompt_tokens,
                        cached_tokens,
                        advance_head: true,
                    },
                    cancel,
                )
                .await
            && error.kind != ErrorKind::Cancelled
        {
            tracing::warn!(kind = ?error.kind, "compact cache observation could not be recorded");
            let _ = self.journal.publish(history::event(&self.context, "notice", object(json!({
                "level": "warning", "message": "Compaction cache observation could not be recorded.",
            }))));
        }
        check_cancel(cancel)?;
        let mut usage_fields = history::usage_document(&usage);
        for (index, field) in USAGE_KEYS.into_iter().enumerate() {
            usage_fields.insert(field.into(), usage.token_count(index).into_value());
        }
        let mut candidate = Candidate {
            compact_content,
            start_uuid: start,
            end_uuid: end,
            usage: Some(usage_fields),
            timestamp: history::now().format("%Y-%m-%dT%H:%M:%S%.6f").to_string(),
            cut: Some(count),
            memory: None,
        };
        if self.mode == "auto" {
            candidate.reserve_memory()?;
        }
        Ok(candidate)
    }

    pub(super) async fn prepare_pending(
        &self,
        plan: Plan,
        cancel: &CancellationToken,
    ) -> Result<Candidate> {
        let candidate = self.generate(plan, cancel).await?;
        check_cancel(cancel)?;
        let (candidate, data) = history::compute_bulk(cancel, move || {
            let data = serde_json::to_value(&candidate).map_err(|error| {
                GatewayError::new(
                    ErrorKind::Internal,
                    format!("compact candidate encoding failed: {error}"),
                )
            })?;
            let data = object(data);
            if document_bytes(&data)? > 2 * MAX_COMPACT_BYTES {
                return Err(GatewayError::new(
                    ErrorKind::Overloaded,
                    "pending compaction aux exceeds its byte budget",
                ));
            }
            Ok((candidate, data))
        })
        .await?;
        store_pending(&self.journal, candidate.id(), data, cancel).await?;
        Ok(candidate)
    }
}

pub(super) async fn store_pending(
    journal: &Journal,
    candidate: uuid::Uuid,
    data: Document,
    cancel: &CancellationToken,
) -> Result<()> {
    let _writes = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(super::super::cancelled()),
        writes = journal.aux_owner.writes.lock() => writes,
    };
    check_cancel(cancel)?;
    let log = journal.log();
    let candidate_id = candidate.to_string();
    log.write_aux(
        AUX_WRITE_GUARD,
        object(json!({"discarded": candidate_id})),
        cancel,
    )
    .await?;
    let result = async {
        log.write_aux(AUX_KEY, data, cancel).await?;
        check_cancel(cancel)?;
        log.delete_aux(AUX_WRITE_GUARD, &CancellationToken::new())
            .await
    }
    .await;
    if let Err(error) = result {
        discard_guarded(log, &candidate_id)
            .await
            .map_err(|cleanup| {
                GatewayError::new(
                    ErrorKind::WriteUncertain,
                    format!("pending compact write {candidate_id} could not be retired: {cleanup}"),
                )
            })?;
        return Err(error);
    }
    Ok(())
}
