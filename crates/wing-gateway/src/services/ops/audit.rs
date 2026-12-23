use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use chrono::NaiveDateTime;
use rusqlite::{TransactionBehavior, params};
use tokio::{
    sync::{Notify, oneshot, watch},
    time::{Instant, sleep_until, timeout},
};

use crate::boundary::{
    BackgroundService, CancellationToken, ErrorKind, GatewayError, Result, Shutdown,
    message::MessageSender, storage::Database,
};

use super::{
    cancelled,
    metrics::{ErrorSignal, Metrics},
    rollup, sender_name, sql, stamp,
};

const CAPACITY: usize = 4096;
const BATCH: usize = 128;
const MAX_FACT_BYTES: usize = 16 * 1024;
const BATCH_DELAY: Duration = Duration::from_millis(50);
const FLUSH_TIMEOUT: Duration = Duration::from_secs(5);

/// Producers supply facts at their source boundary. Content and tool arguments stay out of audit.
#[derive(Debug)]
pub enum AuditFact {
    Llm {
        at: NaiveDateTime,
        session_id: Option<String>,
        request_id: Option<String>,
        model: String,
        provider: Option<String>,
        prompt_tokens: u64,
        completion_tokens: u64,
        cached_tokens: u64,
        first_chunk_rt_ms: f64,
        tokens_per_sec: f64,
        duration_ms: u64,
        stop_reason: Option<String>,
    },
    Tool {
        at: NaiveDateTime,
        session_id: Option<String>,
        request_id: Option<String>,
        name: String,
        call_id: Option<String>,
        success: bool,
        duration_ms: u64,
    },
    UserMessage {
        at: NaiveDateTime,
        session_id: String,
        origin_session_id: Option<String>,
        sender: Option<MessageSender>,
        tool_call_id: Option<String>,
    },
    Compaction {
        at: NaiveDateTime,
        session_id: String,
        model: Option<String>,
        original_tokens: u64,
        compressed_tokens: u64,
    },
}

impl AuditFact {
    fn size(&self) -> usize {
        fn len(value: &Option<String>) -> usize {
            value.as_ref().map_or(0, String::capacity)
        }
        match self {
            Self::Llm {
                session_id,
                request_id,
                model,
                provider,
                stop_reason,
                ..
            } => {
                len(session_id)
                    + len(request_id)
                    + model.capacity()
                    + len(provider)
                    + len(stop_reason)
            }
            Self::Tool {
                session_id,
                request_id,
                name,
                call_id,
                ..
            } => len(session_id) + len(request_id) + name.capacity() + len(call_id),
            Self::UserMessage {
                session_id,
                origin_session_id,
                tool_call_id,
                ..
            } => session_id.capacity() + len(origin_session_id) + len(tool_call_id),
            Self::Compaction {
                session_id, model, ..
            } => session_id.capacity() + len(model),
        }
    }

    fn validate(&self) -> Result<()> {
        let valid = match self {
            Self::Llm {
                prompt_tokens,
                completion_tokens,
                cached_tokens,
                duration_ms,
                first_chunk_rt_ms,
                tokens_per_sec,
                ..
            } => {
                [prompt_tokens, completion_tokens, cached_tokens, duration_ms]
                    .into_iter()
                    .all(|&value| i64::try_from(value).is_ok())
                    && first_chunk_rt_ms.is_finite()
                    && tokens_per_sec.is_finite()
            }
            Self::Tool { duration_ms, .. } => i64::try_from(*duration_ms).is_ok(),
            Self::UserMessage { session_id, .. } => !session_id.is_empty(),
            Self::Compaction {
                session_id,
                original_tokens,
                compressed_tokens,
                ..
            } => {
                !session_id.is_empty()
                    && i64::try_from(*original_tokens).is_ok()
                    && i64::try_from(*compressed_tokens).is_ok()
            }
        };
        if !valid || self.size() > MAX_FACT_BYTES {
            return Err(GatewayError::new(
                ErrorKind::InvalidInput,
                "invalid or oversized audit fact",
            ));
        }
        Ok(())
    }

    fn write(&self, conn: &rusqlite::Connection) -> rusqlite::Result<()> {
        match self {
            Self::Llm {
                at,
                session_id,
                request_id,
                model,
                provider,
                prompt_tokens,
                completion_tokens,
                cached_tokens,
                first_chunk_rt_ms,
                tokens_per_sec,
                duration_ms,
                stop_reason,
            } => {
                let (epoch, time) = stamp(*at);
                conn.execute("INSERT INTO audit_llm_call (ts_ms, ts, session_id, request_id, model, provider,
                    prompt_tokens, completion_tokens, cached_tokens, first_chunk_rt_ms, tokens_per_sec,
                    duration_ms, stop_reason) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                    params![epoch, time, session_id, request_id, model, provider, *prompt_tokens as i64,
                        *completion_tokens as i64, *cached_tokens as i64, first_chunk_rt_ms, tokens_per_sec, *duration_ms as i64,
                        stop_reason])?;
            }
            Self::Tool {
                at,
                session_id,
                request_id,
                name,
                call_id,
                success,
                duration_ms,
            } => {
                let (epoch, time) = stamp(*at);
                conn.execute(
                    "INSERT INTO audit_tool_call (ts_ms, ts, session_id, request_id, tool_name,
                    tool_call_id, success, duration_ms) VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                    params![
                        epoch,
                        time,
                        session_id,
                        request_id,
                        name,
                        call_id,
                        success,
                        *duration_ms as i64
                    ],
                )?;
            }
            Self::UserMessage {
                at,
                session_id,
                origin_session_id,
                sender,
                tool_call_id,
            } => {
                let (epoch, time) = stamp(*at);
                conn.execute(
                    "INSERT INTO audit_user_message (ts_ms, ts, session_id, origin_session_id,
                    sender_kind, tool_call_id) VALUES (?, ?, ?, ?, ?, ?)",
                    params![
                        epoch,
                        time,
                        session_id,
                        origin_session_id,
                        sender.map(sender_name),
                        tool_call_id
                    ],
                )?;
            }
            Self::Compaction {
                at,
                session_id,
                model,
                original_tokens,
                compressed_tokens,
            } => {
                let (epoch, time) = stamp(*at);
                conn.execute(
                    "INSERT INTO audit_compaction (ts_ms, ts, session_id, model, original_tokens,
                    compressed_tokens) VALUES (?, ?, ?, ?, ?, ?)",
                    params![
                        epoch,
                        time,
                        session_id,
                        model,
                        *original_tokens as i64,
                        *compressed_tokens as i64
                    ],
                )?;
            }
        }
        Ok(())
    }

    fn contribution(&self) -> Option<rollup::Cell<'_>> {
        match self {
            Self::Llm {
                at,
                session_id,
                provider,
                model,
                prompt_tokens,
                completion_tokens,
                cached_tokens,
                duration_ms,
                ..
            } => Some(rollup::Cell {
                day: at.date(),
                session_id: session_id.as_deref().unwrap_or_default(),
                provider: provider.as_deref().unwrap_or_default(),
                model,
                llm_calls: 1,
                prompt_tokens: *prompt_tokens as i64,
                completion_tokens: *completion_tokens as i64,
                cached_tokens: *cached_tokens as i64,
                llm_time_ms: *duration_ms as i64,
                ..Default::default()
            }),
            Self::Tool {
                at,
                session_id,
                name,
                success,
                duration_ms,
                ..
            } => Some(rollup::Cell {
                day: at.date(),
                session_id: session_id.as_deref().unwrap_or_default(),
                tool_name: name,
                tool_calls: 1,
                tool_errors: i64::from(!success),
                tool_time_ms: *duration_ms as i64,
                ..Default::default()
            }),
            Self::UserMessage {
                at,
                session_id,
                sender,
                tool_call_id: None,
                ..
            } => Some(rollup::Cell {
                day: at.date(),
                session_id,
                user_messages: 1,
                human_messages: i64::from(*sender == Some(MessageSender::User)),
                ..Default::default()
            }),
            Self::UserMessage { .. } | Self::Compaction { .. } => None,
        }
    }
}

pub struct AuditReceipt(oneshot::Receiver<Result<()>>);

impl AuditReceipt {
    /// Dropping a receipt leaves the admitted write under the audit owner's supervision.
    pub async fn committed(self) -> Result<()> {
        self.0.await.map_err(|_| {
            GatewayError::new(
                ErrorKind::WriteUncertain,
                "audit writer lost a commit receipt",
            )
        })?
    }
}

struct Pending {
    enqueued: Instant,
    fact: AuditFact,
    receipt: oneshot::Sender<Result<()>>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum Phase {
    #[default]
    New,
    Running,
    Draining,
    Closed,
}

#[derive(Clone, Copy, Default)]
struct Progress {
    phase: Phase,
    accepted: u64,
    finished: u64,
    failures: u64,
    last_failed: u64,
    aborted: bool,
}

#[derive(Default)]
struct Queue {
    progress: Progress,
    pending: VecDeque<Pending>,
    flush_to: u64,
}

pub struct Audit {
    database: Arc<dyn Database>,
    metrics: Arc<Metrics>,
    queue: Mutex<Queue>,
    progress: watch::Sender<Progress>,
    ready: Notify,
}

impl Audit {
    pub(super) fn new(database: Arc<dyn Database>, metrics: Arc<Metrics>) -> Self {
        Self {
            database,
            metrics,
            queue: Mutex::default(),
            progress: watch::channel(Progress::default()).0,
            ready: Notify::new(),
        }
    }

    pub fn submit(&self, fact: AuditFact, cancel: &CancellationToken) -> Result<AuditReceipt> {
        cancelled(cancel)?;
        if let Err(error) = fact.validate() {
            self.metrics.error(ErrorSignal::AuditDropped);
            tracing::warn!(kind = ?error.kind, "audit fact rejected");
            return Err(error);
        }
        let mut queue = self.queue.lock().unwrap();
        cancelled(cancel)?;
        let progress = queue.progress;
        let error = if progress.phase != Phase::Running {
            Some(GatewayError::new(
                ErrorKind::Unavailable,
                "audit writer is not accepting facts",
            ))
        } else if progress.accepted - progress.finished >= CAPACITY as u64 {
            Some(GatewayError::new(
                ErrorKind::Overloaded,
                "audit queue is full",
            ))
        } else {
            None
        };
        if let Some(error) = error {
            drop(queue);
            self.metrics.error(ErrorSignal::AuditDropped);
            return Err(error);
        }
        let (send, receive) = oneshot::channel();
        queue.pending.push_back(Pending {
            enqueued: Instant::now(),
            fact,
            receipt: send,
        });
        queue.progress.accepted += 1;
        if matches!(queue.pending.len(), 1 | BATCH) {
            self.ready.notify_one();
        }
        Ok(AuditReceipt(receive))
    }

    pub async fn wait_ready(&self, cancel: &CancellationToken) -> Result<()> {
        let mut receiver = self.progress.subscribe();
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => return cancelled(cancel),
            result = receiver.wait_for(|progress| progress.phase != Phase::New) => result,
        };
        if matches!(result, Ok(progress) if progress.phase == Phase::Running) {
            return Ok(());
        }
        Err(GatewayError::new(
            ErrorKind::Unavailable,
            "audit writer stopped before readiness",
        ))
    }

    /// Waits for the accepted prefix, with later submissions unable to extend the barrier.
    pub async fn flush(&self, cancel: &CancellationToken) -> Result<()> {
        cancelled(cancel)?;
        let mut receiver = self.progress.subscribe();
        let start = {
            let mut queue = self.queue.lock().unwrap();
            queue.flush_to = queue.progress.accepted;
            queue.progress
        };
        if start.phase == Phase::New {
            return Err(GatewayError::new(
                ErrorKind::Unavailable,
                "audit writer has not started",
            ));
        }
        self.ready.notify_one();
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => return cancelled(cancel),
            result = timeout(FLUSH_TIMEOUT, receiver.wait_for(|p| p.finished >= start.accepted || p.phase == Phase::Closed)) => result,
        };
        if matches!(result, Ok(Ok(progress)) if !progress.aborted
            && progress.finished >= start.accepted
            && (progress.failures == start.failures && (start.last_failed == 0 || start.last_failed < start.accepted)))
        {
            return Ok(());
        }
        self.metrics.error(ErrorSignal::AuditUnavailable);
        Err(GatewayError::new(
            ErrorKind::Unavailable,
            "audit flush did not confirm its accepted prefix",
        ))
    }

    fn close_admission(&self) {
        let mut queue = self.queue.lock().unwrap();
        queue.progress.phase = match queue.progress.phase {
            Phase::New => Phase::Closed,
            Phase::Running => Phase::Draining,
            phase => phase,
        };
        self.progress.send_replace(queue.progress);
        self.ready.notify_one();
    }

    async fn take_batch(&self, stop: &CancellationToken) -> Vec<Pending> {
        loop {
            let ready = self.ready.notified();
            if stop.is_cancelled() {
                self.close_admission();
            }
            let deadline = {
                let mut queue = self.queue.lock().unwrap();
                let draining = queue.progress.phase == Phase::Draining;
                if draining && queue.pending.is_empty() {
                    return Vec::new();
                }
                let deadline = queue.pending.front().map(|row| row.enqueued + BATCH_DELAY);
                if draining
                    || queue.pending.len() >= BATCH
                    || queue.flush_to > queue.progress.finished
                    || deadline.is_some_and(|at| at <= Instant::now())
                {
                    let count = queue.pending.len().min(BATCH);
                    return queue.pending.drain(..count).collect();
                }
                deadline
            };
            tokio::select! {
                _ = stop.cancelled() => self.close_admission(),
                _ = ready => {},
                _ = async {
                    match deadline {
                        Some(at) => sleep_until(at).await,
                        None => std::future::pending().await,
                    }
                } => {},
            }
        }
    }

    async fn write_batch(&self, rows: Vec<Pending>) {
        let count = rows.len() as u64;
        let (facts, receipts): (Vec<_>, Vec<_>) =
            rows.into_iter().map(|row| (row.fact, row.receipt)).unzip();
        let result = super::query(self.database.as_ref(), &CancellationToken::new(), move |conn| {
            let mut tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql)?;
            for fact in &facts {
                fact.write(&tx).map_err(sql)?;
            }
            let mut invalidated = false;
            if rollup::built(&tx).map_err(sql)? {
                let savepoint = tx.savepoint().map_err(sql)?;
                let result = savepoint.prepare_cached(&rollup::upsert_values()).and_then(|mut upsert| {
                    facts.iter().filter_map(AuditFact::contribution)
                        .try_for_each(|cell| cell.write(&mut upsert))
                });
                match result {
                    Ok(()) => savepoint.commit().map_err(sql)?,
                    Err(error) => {
                        tracing::warn!(%error, "usage projection failed, invalidating it for rebuild");
                        savepoint.finish().map_err(sql)?;
                        tx.execute("DELETE FROM usage_rollup_meta WHERE id = 1", []).map_err(sql)?;
                        invalidated = true;
                    }
                }
            }
            tx.commit().map_err(sql)?;
            Ok(invalidated)
        }).await;
        match &result {
            Ok(true) => self.metrics.error(ErrorSignal::UsageRollupFailed),
            Err(error) => {
                self.metrics.error(ErrorSignal::AuditWriteFailed);
                tracing::error!(error = ?error, count, "audit batch failed");
            }
            Ok(false) => {}
        }
        {
            let mut queue = self.queue.lock().unwrap();
            queue.progress.finished += count;
            if result.is_err() {
                queue.progress.failures += 1;
                queue.progress.last_failed = queue.progress.finished;
            }
            self.progress.send_replace(queue.progress);
        }
        for receipt in receipts {
            let _ = receipt.send(match &result {
                Ok(_) => Ok(()),
                Err(error) => Err(GatewayError::new(error.kind, error.detail.clone())),
            });
        }
    }
}

struct Worker<'a>(&'a Audit);

impl Drop for Worker<'_> {
    fn drop(&mut self) {
        let mut queue = self.0.queue.lock().unwrap();
        queue.progress.aborted = queue.progress.accepted != queue.progress.finished;
        queue.progress.phase = Phase::Closed;
        let pending = std::mem::take(&mut queue.pending);
        self.0.progress.send_replace(queue.progress);
        drop(queue);
        if !pending.is_empty() {
            self.0.metrics.error(ErrorSignal::AuditUnavailable);
        }
        for row in pending {
            let _ = row.receipt.send(Err(GatewayError::new(
                ErrorKind::Unavailable,
                "audit writer stopped",
            )));
        }
    }
}

#[async_trait]
impl BackgroundService for Audit {
    async fn run(&self, stop: CancellationToken) -> Result<()> {
        {
            let mut queue = self.queue.lock().unwrap();
            if queue.progress.phase != Phase::New {
                return Err(GatewayError::new(
                    ErrorKind::Conflict,
                    "audit writer already started or closed",
                ));
            }
            queue.progress.phase = Phase::Running;
            self.progress.send_replace(queue.progress);
        }
        let _worker = Worker(self);
        loop {
            let batch = self.take_batch(&stop).await;
            if batch.is_empty() {
                break;
            }
            self.write_batch(batch).await;
        }
        Ok(())
    }
}

#[async_trait]
impl Shutdown for Audit {
    async fn shutdown(&self) -> Result<()> {
        let mut receiver = self.progress.subscribe();
        self.close_admission();
        if matches!(receiver.wait_for(|p| p.phase == Phase::Closed).await,
            Ok(progress) if progress.failures == 0 && !progress.aborted)
        {
            return Ok(());
        }
        Err(GatewayError::new(
            ErrorKind::Unavailable,
            "audit shutdown included failed writes",
        ))
    }
}
