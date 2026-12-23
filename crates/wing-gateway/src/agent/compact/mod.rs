//! Agent-owned compaction and the session owner's ordered refresh boundary.

mod estimate;
mod generation;
mod identity;
mod template;

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{sync::Semaphore, task::JoinHandle};
use uuid::Uuid;

use crate::boundary::{
    CancellationToken, Document, ErrorKind, GatewayError, Result, agent::AgentControl,
    message::RequestContext, model::ModelMessage, provider::Usage, storage::HistoryLog,
};

use generation::{Compactor, Plan};

use super::{
    Runtime, cancelled, check_cancel, decode_message,
    history::{self, Append, Hydrated, Journal, compute, message_record, object},
};

const AUX_KEY: &str = "pending_compact";
const AUX_WRITE_GUARD: &str = "pending_compact_write";
pub(super) const AUX_APPLY_GUARD: &str = "pending_compact_apply";
const MAX_COMPACT_BYTES: usize = 16 * 1024 * 1024;
const MAX_AUX_FIELD_BYTES: usize = 1024;
static BACKGROUND_SLOTS: Semaphore = Semaphore::const_new(8);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RefreshCause {
    Compaction,
    ProviderRetry { attempt: Option<u32>, reset: u64 },
}

#[derive(Debug)]
pub struct ContextStats {
    pub message_count: usize,
    pub total_tokens: u64,
    pub context_window_tokens: usize,
}

impl ContextStats {
    pub(super) fn fields(&self) -> Document {
        object(json!({
            "message_count": self.message_count, "total_tokens": self.total_tokens,
            "context_window_tokens": self.context_window_tokens, "system_prompt_parts": [],
        }))
    }
}

pub struct RefreshCut {
    pub context: RequestContext,
    pub cause: RefreshCause,
    pub confirmed_tip: Option<String>,
    pub committed_input_ids: Vec<String>,
    pub stats: ContextStats,
}

#[derive(Clone, Copy, Debug)]
pub enum CompactionSignal<'a> {
    Started,
    Generation {
        outcome: &'static str,
        elapsed: std::time::Duration,
        usage: Option<&'a Usage>,
    },
    Output(&'static str),
    Finished(&'static str),
    Applied {
        original_tokens: Option<u64>,
        compressed_tokens: Option<u64>,
    },
}

pub enum TailUpdate {
    Events(Vec<Document>),
    Reopen,
}

#[async_trait]
pub trait HistoryOwner: Send + Sync {
    /// Verifies the generation and cut, then returns its consecutive owner-written terminal suffix.
    /// Reopen requests a cold replay after an authoritative change like rewind or write recovery.
    async fn confirmed_tail(
        &self,
        session_id: &str,
        confirmed_rows: usize,
        confirmed_tip: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<TailUpdate>;

    /// Reconciles the owner's cold projection before opening subscriptions or admitting new input.
    async fn recovered_compaction(
        &self,
        session_id: &str,
        tip: Option<&str>,
        rejected_roots: &[String],
    ) -> Result<()>;

    fn context_opened(&self, _session_id: &str, _stats: &ContextStats) {}

    fn compaction_observed(
        &self,
        _session_id: &str,
        _mode: &'static str,
        _signal: CompactionSignal<'_>,
    ) {
    }

    /// Projects confirmed history and still-pending inputs on the owner's event sequence.
    /// Success acknowledges reset enqueue or stream retirement. An error must retire affected streams.
    async fn refresh(&self, cut: RefreshCut) -> Result<()>;
}

#[derive(Default)]
pub(super) struct Window {
    pub(super) records: Vec<Arc<Document>>,
    pub(super) estimate: u64,
    pub(super) anchor: Option<(usize, u64)>,
}

pub(super) fn project(
    records: &[Arc<Document>],
    system: Option<ModelMessage>,
) -> Result<(Vec<ModelMessage>, u64)> {
    let mut messages: Vec<_> = system.into_iter().collect();
    let mut estimate = 0u64;
    for record in records {
        let message = record
            .get("uuid")
            .and_then(Value::as_str)
            .and_then(|id| decode_message(record, id).ok())
            .ok_or_else(|| {
                GatewayError::new(
                    ErrorKind::Internal,
                    "could not project confirmed history message",
                )
            })?;
        estimate = estimate.saturating_add(estimate::tokens(&message));
        messages.push(message);
    }
    Ok((messages, estimate))
}

#[derive(Clone, Deserialize, Serialize)]
struct Candidate {
    compact_content: String,
    start_uuid: String,
    end_uuid: String,
    usage: Option<Document>,
    #[serde(default)]
    timestamp: String,
    #[serde(skip)]
    cut: Option<usize>,
}

impl Candidate {
    fn id(&self) -> Uuid {
        identity::candidate_id(&self.start_uuid, &self.end_uuid, &self.timestamp)
    }

    fn stable_fields(&self) -> bool {
        !self.start_uuid.is_empty()
            && !self.end_uuid.is_empty()
            && [&self.start_uuid, &self.end_uuid, &self.timestamp]
                .iter()
                .all(|value| value.len() <= MAX_AUX_FIELD_BYTES)
            && self.compact_content.len() <= MAX_COMPACT_BYTES
            && self.usage.as_ref().is_none_or(|usage| {
                ["prompt_tokens", "completion_tokens", "cached_tokens"]
                    .iter()
                    .all(|field| {
                        usage
                            .get(*field)
                            .is_none_or(|value| value.as_u64().is_some())
                    })
            })
    }

    fn usage(&self, field: &str) -> Option<u64> {
        self.usage.as_ref()?.get(field)?.as_u64()
    }
}

struct Job {
    cancel: CancellationToken,
    task: Option<JoinHandle<Result<Candidate>>>,
}

impl Job {
    async fn finish(mut self, compactor: &Compactor, reported: &AtomicBool) -> Result<Candidate> {
        self.task.take().unwrap().await.map_err(|error| {
            let error = GatewayError::new(
                ErrorKind::Internal,
                format!("background compaction worker failed: {error}"),
            );
            report_background_failure(compactor, reported, &error);
            error
        })?
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

#[derive(Default)]
pub(super) struct Compaction {
    pub(super) owner: Option<Arc<dyn HistoryOwner>>,
    pending: Option<Candidate>,
    job: Option<Job>,
    reported_failure: Arc<AtomicBool>,
    reported_capacity: AtomicBool,
    aux_uncertain: bool,
}

impl Compaction {
    pub(super) fn with_owner(owner: Option<Arc<dyn HistoryOwner>>) -> Self {
        Self {
            owner,
            ..Self::default()
        }
    }

    pub(super) async fn load(
        &mut self,
        journal: &Journal,
        window: &Window,
        applied: HashSet<Uuid>,
        incomplete: &[String],
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.pending = None;
        let log = journal.log();
        if let Some(guard) = log.read_aux(AUX_WRITE_GUARD, cancel).await? {
            let id = guard
                .get("discarded")
                .and_then(Value::as_str)
                .unwrap_or("unconfirmed");
            self.aux_uncertain = match discard_guarded(log, id).await {
                Ok(()) => false,
                Err(error) => {
                    tracing::warn!(%error, "unconfirmed compaction candidate remains fenced after reopen");
                    true
                }
            };
            return Ok(());
        }
        let Some(data) = log.read_aux(AUX_KEY, cancel).await? else {
            self.aux_uncertain = false;
            return Ok(());
        };
        if data.get("discarded").is_some_and(|value| !value.is_null()) {
            self.aux_uncertain = false;
            cleanup_aux(journal.log(), None).await;
            return Ok(());
        }
        let candidate = Candidate::deserialize(Value::Object(data))
            .ok()
            .filter(Candidate::stable_fields);
        if let Some(mut candidate) = candidate
            && !applied.contains(&candidate.id())
            && let Some(cut) = candidate_cut(&candidate, &window.records)
        {
            let id = candidate.id().to_string();
            if self.aux_uncertain || incomplete.contains(&id) {
                // The deterministic UUID may already exist in a rejected physical branch.
                self.aux_uncertain = true;
                if let Err(error) = log
                    .write_aux(AUX_WRITE_GUARD, object(json!({"discarded": id})), cancel)
                    .await
                {
                    tracing::warn!(%error, "pending compaction remains fenced in the recovered window");
                }
                check_cancel(cancel)?;
            } else {
                candidate.cut = Some(cut);
                self.pending = Some(candidate);
            }
        } else {
            tracing::warn!("discarding invalid or consumed pending compaction");
            self.aux_uncertain = match invalidate_aux(log, "invalid").await {
                Ok(()) => false,
                Err(error) => {
                    tracing::warn!(%error, "invalid or consumed compaction remains fenced after reopen");
                    true
                }
            };
        }
        Ok(())
    }
}

fn report_background_failure(compactor: &Compactor, reported: &AtomicBool, error: &GatewayError) {
    tracing::warn!(session_id = %compactor.context.session_id, %error, "background compact failed");
    if !reported.swap(true, Ordering::AcqRel)
        && compactor
            .journal
            .publish(history::event(
                &compactor.context,
                "notice",
                object(json!({
                    "level": "warning",
                    "message": "后台上下文压缩失败，当前上下文已保留。",
                })),
            ))
            .is_err()
    {
        reported.store(false, Ordering::Release);
    }
}

fn discard_conflict(error: GatewayError) -> GatewayError {
    tracing::warn!(%error, "could not confirm pending compaction discard");
    GatewayError::new(
        ErrorKind::Conflict,
        "could not confirm pending compaction discard; retry",
    )
}

fn candidate_cut(candidate: &Candidate, records: &[Arc<Document>]) -> Option<usize> {
    let id_matches = |row: &Document, id: &str| row.get("uuid").and_then(Value::as_str) == Some(id);
    if !id_matches(records.first()?, &candidate.start_uuid) {
        return None;
    }
    let cut = match candidate.cut {
        Some(cut) if id_matches(records.get(cut.checked_sub(1)?)?, &candidate.end_uuid) => cut,
        Some(_) => return None,
        None => {
            records
                .iter()
                .position(|record| id_matches(record, &candidate.end_uuid))?
                + 1
        }
    };
    (cut == safe_cut(records, cut)).then_some(cut)
}

fn safe_cut(records: &[Arc<Document>], mut cut: usize) -> usize {
    // Tool results stand immediately after the assistant that requested them.
    if records
        .get(cut)
        .and_then(|record| record.get("role"))
        .and_then(Value::as_str)
        == Some("tool")
    {
        while cut > 0 {
            cut -= 1;
            if records[cut].get("role").and_then(Value::as_str) != Some("tool") {
                break;
            }
        }
    }
    cut
}

async fn invalidate_aux(log: &dyn HistoryLog, id: &str) -> Result<()> {
    let cancel = CancellationToken::new();
    if let Err(unlink) = log.delete_aux(AUX_KEY, &cancel).await {
        tracing::warn!(kind = ?unlink.kind, "pending compaction unlink failed; replacing the candidate with a discard marker");
        log.write_aux(AUX_KEY, object(json!({"discarded": id})), &cancel)
            .await
            .map_err(|error| {
                GatewayError::new(
                    ErrorKind::WriteUncertain,
                    format!(
                        "could not confirm pending compaction discard: {unlink}; marker: {error}"
                    ),
                )
            })?;
    }
    Ok(())
}

async fn discard_guarded(log: &dyn HistoryLog, id: &str) -> Result<()> {
    invalidate_aux(log, id).await?;
    log.delete_aux(AUX_WRITE_GUARD, &CancellationToken::new())
        .await
}

async fn cleanup_aux(log: &dyn HistoryLog, id: Option<&str>) {
    let result = if let Some(id) = id {
        invalidate_aux(log, id).await
    } else {
        log.delete_aux(AUX_KEY, &CancellationToken::new()).await
    };
    if let Err(error) = result {
        tracing::warn!(kind = ?error.kind, "pending compaction aux remains after cleanup");
    }
}

struct Rewrite {
    records: Vec<Document>,
    messages: Vec<Arc<Document>>,
    prefix: Arc<[ModelMessage]>,
    estimate: u64,
}

fn rewrite(
    candidate: Candidate,
    retained: &[Arc<Document>],
    input: Vec<Document>,
    system: ModelMessage,
    manual: bool,
) -> Result<Rewrite> {
    let id = if manual {
        Uuid::new_v4().simple().to_string()
    } else {
        candidate.id().to_string()
    };
    let mut root = message_record(
        "user",
        object(json!({
            "sender": "compaction", "content": candidate.compact_content,
            "unzip_last_uuid": (!candidate.end_uuid.is_empty()).then_some(candidate.end_uuid),
        })),
    );
    root.insert("uuid".into(), json!(id));
    let remap = retained
        .iter()
        .filter_map(|row| Some((row.get("uuid")?.as_str()?, Uuid::new_v4().to_string())))
        .collect::<HashMap<_, _>>();
    let mut records: Vec<_> = std::iter::once(root)
        .chain(retained.iter().map(|row| {
            let id = row["uuid"].as_str().unwrap();
            let mut copy = row.as_ref().clone();
            copy.insert("uuid".into(), json!(remap[id]));
            copy.shift_remove("parent_uuid");
            if let Some(boundary) = copy
                .shift_remove("usage_boundary_uuid")
                .and_then(|value| value.as_str().and_then(|id| remap.get(id)).cloned())
            {
                copy.insert("usage_boundary_uuid".into(), json!(boundary));
            }
            copy
        }))
        .chain(input)
        .collect();
    let boundary = records
        .iter()
        .rev()
        .find(|row| row["role"] != "event")
        .unwrap()["uuid"]
        .clone();
    records[0].insert("usage_boundary_uuid".into(), boundary);
    let messages = records
        .iter()
        .filter(|row| row["role"] != "event")
        .cloned()
        .map(Arc::new)
        .collect::<Vec<_>>();
    let (prefix, estimate) = project(&messages, Some(system))?;
    Ok(Rewrite {
        records,
        messages,
        prefix: prefix.into(),
        estimate,
    })
}

pub(super) fn is_context_overflow(error: &GatewayError) -> bool {
    error.kind == ErrorKind::Unavailable
        && error.detail.ends_with(": context length exceeded")
        && (error.detail.starts_with("LLM API error 400 for model ")
            || error.detail.starts_with("LLM API error 413 for model ")
            || error.detail == "upstream model error event: context length exceeded")
}

impl Runtime {
    pub(super) fn context_stats(&self) -> ContextStats {
        ContextStats {
            message_count: self.window.records.len(),
            total_tokens: self
                .window
                .anchor
                .map_or(self.window.estimate, |(_, tokens)| tokens),
            context_window_tokens: self.settings.model.context_window_tokens,
        }
    }

    pub(super) async fn install_compaction_state(
        &mut self,
        history: Hydrated,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let mut history = history;
        let records = std::mem::take(&mut history.messages);
        let system = self.prompt.message();
        let (records, prefix, estimate) = compute(&self.factory.workers, cancel, move || {
            let (prefix, estimate) = project(&records, Some(system))?;
            Ok((records, prefix, estimate))
        })
        .await?;
        let window = Window {
            records,
            estimate,
            anchor: history.usage_anchor,
        };
        self.compaction
            .load(
                &self.journal,
                &window,
                std::mem::take(&mut history.compactions),
                &history.incomplete_compactions,
                cancel,
            )
            .await?;
        if !history.incomplete_compactions.is_empty()
            && let Some(owner) = &self.compaction.owner
        {
            owner
                .recovered_compaction(
                    &self.control.session_id,
                    history.tip.as_deref(),
                    &history.incomplete_compactions,
                )
                .await?;
        }
        self.journal.install_recovered(&history).await;
        self.window = window;
        self.declared_tools = self.tools.clone();
        self.install_prefix(prefix.into());
        Ok(())
    }

    pub(super) fn report_context_opened(&self) {
        if let Some(owner) = &self.compaction.owner {
            owner.context_opened(&self.control.session_id, &self.context_stats());
        }
    }

    pub(super) async fn sync_confirmed_tail(
        &mut self,
        cancel: &CancellationToken,
    ) -> Result<Option<String>> {
        let tip = self
            .journal
            .sync_tail(
                &self.control.session_id,
                self.compaction.owner.as_deref(),
                cancel,
            )
            .await?;
        self.reload = false;
        Ok(tip)
    }

    pub(super) async fn reconcile_history(
        &mut self,
        context: &RequestContext,
        cancel: &CancellationToken,
    ) -> Result<()> {
        match self.sync_confirmed_tail(cancel).await {
            Ok(_) => Ok(()),
            Err(error)
                if error.kind == ErrorKind::HistoryChanged && self.compaction.owner.is_some() =>
            {
                if let Err(error) = self.stop_compaction(context, false).await {
                    self.background_failed(context, &error);
                }
                let history = self.journal.reload(cancel).await?;
                self.install_history(history, cancel).await?;
                self.report_context_opened();
                self.reload = false;
                Ok(())
            }
            Err(error) => Err(error),
        }
    }

    pub(super) async fn refresh_history(
        &self,
        context: &RequestContext,
        cause: RefreshCause,
        committed_input_ids: Vec<String>,
    ) -> Result<()> {
        if let Some(owner) = &self.compaction.owner {
            let cut = RefreshCut {
                context: context.clone(),
                cause,
                confirmed_tip: self.journal.confirmed_tip().await,
                committed_input_ids,
                stats: self.context_stats(),
            };
            return owner.refresh(cut).await.map_err(|error| {
                GatewayError::new(
                    ErrorKind::Lagged,
                    format!("session history refresh was not acknowledged: {error}"),
                )
            });
        }
        let message = match cause {
            RefreshCause::Compaction => {
                "Context was compacted. Reconnect or resubscribe to refresh session history."
            }
            RefreshCause::ProviderRetry { .. } => {
                "Provider retry requires an ordered session refresh. Reconnect or resubscribe."
            }
        };
        self.journal
            .publish(history::event(
                context,
                "notice",
                object(json!({"level": "warning", "message": message})),
            ))
            .map_err(|error| {
                GatewayError::new(
                    ErrorKind::Lagged,
                    format!("could not signal the session history refresh: {error}"),
                )
            })?;
        if matches!(cause, RefreshCause::ProviderRetry { .. }) {
            return Err(GatewayError::new(ErrorKind::Unavailable, message));
        }
        Ok(())
    }

    fn compactor(&self, context: &RequestContext, mode: &'static str) -> Compactor {
        Compactor {
            factory: self.factory.clone(),
            journal: self.journal.clone(),
            owner: self.compaction.owner.clone(),
            context: context.clone(),
            mode,
        }
    }

    fn plan_compaction(&self, cut: usize, instruction: Option<String>) -> Result<Plan> {
        let snapshot = self.control.request_snapshot()?;
        let records = self.window.records[..cut].to_vec();
        let uuid = |index: usize| {
            snapshot.prefix.messages[index]
                .uuid
                .clone()
                .unwrap_or_default()
        };
        let start = if cut > 0 { uuid(1) } else { String::new() };
        let end = if cut > 0 { uuid(cut) } else { String::new() };
        Ok(Plan {
            snapshot,
            records,
            start,
            end,
            instruction,
        })
    }

    fn measured_cut(&self) -> usize {
        let records = &self.window.records;
        let fallback = || {
            records.len().saturating_sub(usize::from(
                records.last().is_some_and(|row| row["role"] == "user"),
            ))
        };
        let end = self.window.anchor.map_or_else(fallback, |(index, _)| index);
        safe_cut(records, end)
    }

    fn background_failed(&self, context: &RequestContext, error: &GatewayError) {
        report_background_failure(
            &self.compactor(context, "auto"),
            &self.compaction.reported_failure,
            error,
        );
    }

    async fn collect_candidate(
        &mut self,
        context: &RequestContext,
        wait: bool,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let Some(job) = &self.compaction.job else {
            return Ok(());
        };
        if !wait && !job.task.as_ref().unwrap().is_finished() {
            return Ok(());
        }
        let job = self.compaction.job.take().unwrap();
        let stop = job.cancel.clone();
        let compactor = self.compactor(context, "auto");
        let reported = self.compaction.reported_failure.clone();
        let finished = job.finish(&compactor, &reported);
        tokio::pin!(finished);
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => {
                stop.cancel();
                let result = finished.await;
                if let Ok(candidate) = result {
                    self.compaction.pending = Some(candidate);
                    if let Err(error) = self.discard_compaction(context).await {
                        self.background_failed(context, &error);
                    }
                } else if result.is_err_and(|error| error.kind == ErrorKind::WriteUncertain) {
                    self.compaction.aux_uncertain = true;
                }
                return Err(cancelled());
            }
            result = &mut finished => result,
        };
        match result {
            Ok(candidate) => self.compaction.pending = Some(candidate),
            Err(error) => {
                self.compaction.aux_uncertain |= error.kind == ErrorKind::WriteUncertain;
            }
        }
        Ok(())
    }

    pub(super) async fn stop_compaction(
        &mut self,
        context: &RequestContext,
        discard: bool,
    ) -> Result<()> {
        if let Some(job) = self.compaction.job.take() {
            job.cancel.cancel();
            let compactor = self.compactor(context, "auto");
            match job
                .finish(&compactor, &self.compaction.reported_failure)
                .await
            {
                Ok(candidate) => {
                    self.compaction.pending = Some(candidate);
                    if discard {
                        self.discard_compaction(context).await?;
                    }
                }
                Err(error) if error.kind == ErrorKind::Cancelled => {}
                Err(error) => {
                    self.compaction.aux_uncertain |= error.kind == ErrorKind::WriteUncertain;
                }
            }
        }
        if self.compaction.aux_uncertain {
            self.discard_compaction(context).await?;
        }
        Ok(())
    }

    async fn discard_compaction(&mut self, context: &RequestContext) -> Result<()> {
        let id = self
            .compaction
            .pending
            .as_ref()
            .map(|candidate| candidate.id().to_string());
        if id.is_none() && !self.compaction.aux_uncertain {
            return Ok(());
        }
        self.compaction.aux_uncertain = true;
        let log = self.journal.log();
        let cancel = CancellationToken::new();
        let guard = log.read_aux(AUX_WRITE_GUARD, &cancel).await?;
        let id = match &guard {
            Some(data) => data.get("discarded").and_then(Value::as_str),
            None => id.as_deref(),
        }
        .unwrap_or("unconfirmed");
        // A restart must reject this candidate even if both unlink and replacement fail.
        if guard.is_none() {
            log.write_aux(AUX_WRITE_GUARD, object(json!({"discarded": id})), &cancel)
                .await?;
        }
        discard_guarded(log, id).await?;
        self.compaction.aux_uncertain = false;
        self.compaction.pending = None;
        self.compactor(context, "auto")
            .observe(CompactionSignal::Finished("discarded"));
        Ok(())
    }

    pub(super) async fn pending_cut(
        &mut self,
        context: &RequestContext,
        input_tokens: u64,
        forced: bool,
        cancel: &CancellationToken,
    ) -> Result<Option<usize>> {
        self.collect_candidate(context, forced, cancel).await?;
        if self.compaction.aux_uncertain {
            return Ok(None);
        }
        let Some(candidate) = &self.compaction.pending else {
            return Ok(None);
        };
        let Some(cut) = candidate_cut(candidate, &self.window.records) else {
            if let Err(error) = self.discard_compaction(context).await {
                self.background_failed(context, &error);
            }
            return Ok(None);
        };
        let tokens = self.window.anchor.map_or(
            self.window.estimate.saturating_add(input_tokens),
            |(_, tokens)| tokens,
        );
        let limit = self.settings.model.context_window_tokens;
        Ok((forced || (limit > 0 && tokens >= limit as u64)).then_some(cut))
    }

    pub(super) async fn apply_pending(
        &mut self,
        context: &RequestContext,
        cut: usize,
        input: Vec<Document>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let candidate = self.compaction.pending.as_ref().unwrap().clone();
        self.apply_compaction(context, candidate, cut, input, "auto", cancel)
            .await
    }

    async fn apply_compaction(
        &mut self,
        context: &RequestContext,
        candidate: Candidate,
        cut: usize,
        input: Vec<Document>,
        mode: &'static str,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let manual = mode == "manual";
        let compactor = self.compactor(context, mode);
        let applied = CompactionSignal::Applied {
            original_tokens: candidate.usage("prompt_tokens"),
            compressed_tokens: candidate.usage("completion_tokens"),
        };
        let id = candidate.id().to_string();
        let system = self.prompt.message();
        let retained = self.window.records[cut..].to_vec();
        let rewrite = compute(&self.factory.workers, cancel, move || {
            rewrite(candidate, &retained, input, system, manual)
        })
        .await?;
        let log = self.journal.log();
        if !manual {
            let last = &rewrite.records.last().unwrap()["uuid"];
            log.write_aux(
                AUX_APPLY_GUARD,
                object(json!({"candidate_uuid": id, "final_uuid": last})),
                cancel,
            )
            .await?;
        }
        self.journal
            .append(rewrite.records, Append::Compact, cancel)
            .await?;
        self.window = Window {
            records: rewrite.messages,
            estimate: rewrite.estimate,
            anchor: None,
        };
        self.declared_tools = self.tools.clone();
        self.install_prefix(rewrite.prefix);
        if !manual {
            self.compaction.pending = None;
            cleanup_aux(self.journal.log(), Some(&id)).await;
            if let Err(error) = self
                .journal
                .log()
                .delete_aux(AUX_APPLY_GUARD, &CancellationToken::new())
                .await
            {
                tracing::warn!(kind = ?error.kind, "confirmed compact apply guard remains after cleanup");
            }
        }
        compactor.observe(CompactionSignal::Finished("applied"));
        compactor.observe(applied);
        Ok(())
    }

    pub(super) async fn prepare_window(
        &mut self,
        context: &RequestContext,
        just_compacted: bool,
        cancel: &CancellationToken,
    ) -> Result<()> {
        check_cancel(cancel)?;
        if just_compacted {
            return Ok(());
        }
        if let Some(cut) = self.pending_cut(context, 0, false, cancel).await? {
            self.apply_pending(context, cut, Vec::new(), cancel).await?;
            self.refresh_history(context, RefreshCause::Compaction, Vec::new())
                .await?;
            return Ok(());
        }
        let window = self.settings.model.context_window_tokens;
        let early = window.saturating_sub(self.settings.model.keep_recent_tokens);
        if early == 0 && window > 0 {
            return Err(GatewayError::new(
                ErrorKind::InvalidInput,
                "context window must exceed keep_recent_tokens",
            ));
        }
        if self.compaction.aux_uncertain
            && let Err(error) = self.discard_compaction(context).await
        {
            self.background_failed(context, &error);
            return Ok(());
        }
        if self.compaction.pending.is_some()
            || self.compaction.job.is_some()
            || window == 0
            || self.context_stats().total_tokens < early as u64
        {
            return Ok(());
        }
        let cut = self.measured_cut();
        if cut == 0 {
            return Ok(());
        }
        let Ok(slot) = BACKGROUND_SLOTS.try_acquire() else {
            self.compactor(context, "auto").background_failed(
                &self.compaction.reported_capacity,
                &GatewayError::new(
                    ErrorKind::Overloaded,
                    "background compaction capacity exhausted",
                ),
            );
            return Ok(());
        };
        self.compaction
            .reported_capacity
            .store(false, Ordering::Release);
        let plan = self.plan_compaction(cut, None)?;
        let compactor = self.compactor(context, "auto");
        let stop = CancellationToken::new();
        let child = stop.clone();
        let reported_failure = self.compaction.reported_failure.clone();
        use tracing::Instrument;
        let task = tokio::spawn(
            async move {
                let _slot = slot;
                let result = compactor.prepare_pending(plan, &child).await;
                match &result {
                    Ok(_) => reported_failure.store(false, Ordering::Release),
                    Err(error) if error.kind == ErrorKind::Cancelled => {
                        compactor.observe(CompactionSignal::Finished("cancelled"));
                    }
                    Err(error) => {
                        report_background_failure(&compactor, &reported_failure, error);
                        compactor.observe(CompactionSignal::Finished("failed"));
                    }
                }
                result
            }
            .in_current_span(),
        );
        self.compaction.job = Some(Job {
            cancel: stop,
            task: Some(task),
        });
        Ok(())
    }

    pub(super) async fn reset_provider_draft(
        &mut self,
        context: &RequestContext,
        attempt: Option<u32>,
    ) -> Result<()> {
        self.control.set_progress(None);
        if self.journal.draft_published() {
            self.draft_reset += 1;
            self.refresh_history(
                context,
                RefreshCause::ProviderRetry {
                    attempt,
                    reset: self.draft_reset,
                },
                Vec::new(),
            )
            .await?;
            self.journal.reset_draft();
        }
        Ok(())
    }

    pub(super) async fn recover_overflow(
        &mut self,
        context: &RequestContext,
        cancel: &CancellationToken,
    ) -> Result<bool> {
        let attempt = self.provider_attempt;
        self.reset_provider_draft(context, attempt).await?;
        check_cancel(cancel)?;
        if let Some(cut) = self.pending_cut(context, 0, true, cancel).await? {
            self.apply_pending(context, cut, Vec::new(), cancel).await?;
        } else {
            let mut cut = self.measured_cut();
            if cut == 0 {
                cut = self.window.records.len().saturating_sub(1);
                cut = safe_cut(&self.window.records, cut);
            }
            if cut == 0 {
                return Ok(false);
            }
            self.discard_compaction(context)
                .await
                .map_err(discard_conflict)?;
            let compactor = self.compactor(context, "auto");
            let first = compactor
                .generate(self.plan_compaction(cut, None)?, cancel)
                .await;
            let candidate = match first {
                Err(error) if is_context_overflow(&error) && cut > 1 => {
                    cut = safe_cut(&self.window.records, cut / 2);
                    if cut == 0 {
                        return Ok(false);
                    }
                    compactor
                        .generate(self.plan_compaction(cut, None)?, cancel)
                        .await?
                }
                other => other?,
            };
            self.apply_compaction(context, candidate, cut, Vec::new(), "auto", cancel)
                .await?;
        }
        self.refresh_history(context, RefreshCause::Compaction, Vec::new())
            .await?;
        Ok(true)
    }

    pub(super) async fn manual_compact(
        &mut self,
        context: &RequestContext,
        instruction: Option<String>,
        cancel: &CancellationToken,
    ) -> Result<Document> {
        self.check_not_fenced()?;
        if context.session_id != self.control.session_id {
            return Err(GatewayError::new(
                ErrorKind::InvalidInput,
                "compact session does not match agent",
            ));
        }
        check_cancel(cancel)?;
        async {
            self.stop_compaction(context, false).await?;
            self.discard_compaction(context).await
        }
        .await
        .map_err(discard_conflict)?;
        if self.reload || self.compaction.owner.is_some() {
            self.reconcile_history(context, cancel).await?;
        }
        let compactor = self.compactor(context, "manual");
        let result = self.run_manual_compact(context, instruction, cancel).await;
        if let Err(error) = &result {
            let outcome = match error.kind {
                ErrorKind::Cancelled => "cancelled",
                ErrorKind::Conflict => "discarded",
                ErrorKind::Lagged => return result,
                _ => "failed",
            };
            compactor.observe(CompactionSignal::Finished(outcome));
        }
        result
    }

    async fn run_manual_compact(
        &mut self,
        context: &RequestContext,
        instruction: Option<String>,
        cancel: &CancellationToken,
    ) -> Result<Document> {
        let cut = self.window.records.len();
        let before = self.journal.confirmed_tip().await;
        let candidate = self
            .compactor(context, "manual")
            .generate(self.plan_compaction(cut, instruction)?, cancel)
            .await
            .map_err(|error| match error.kind {
                ErrorKind::InvalidInput | ErrorKind::Cancelled | ErrorKind::TimedOut => error,
                _ => GatewayError::new(ErrorKind::Internal, format!("compact failed: {error}")),
            })?;
        self.reload = true;
        let after = self.sync_confirmed_tail(cancel).await.map_err(|error| {
            if error.kind == ErrorKind::HistoryChanged {
                GatewayError::new(
                    ErrorKind::Conflict,
                    "session chain changed during compaction; retry",
                )
            } else {
                error
            }
        })?;
        if before != after {
            return Err(GatewayError::new(
                ErrorKind::Conflict,
                "session chain changed during compaction; retry",
            ));
        }
        let fields = object(json!({
            "original_tokens": candidate.usage("prompt_tokens").unwrap_or_default(),
            "compressed_tokens": candidate.usage("completion_tokens").unwrap_or_default(),
        }));
        self.apply_compaction(context, candidate, cut, Vec::new(), "manual", cancel)
            .await?;
        self.reload = true;
        if let Err(error) = self
            .refresh_history(context, RefreshCause::Compaction, Vec::new())
            .await
        {
            self.publish_failure(context, &error);
        }
        if self.compaction.owner.is_none() {
            self.publish_stats(context);
        }
        Ok(fields)
    }
}

#[cfg(test)]
mod shape_tests;
