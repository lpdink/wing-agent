use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};

use async_trait::async_trait;
use chrono::NaiveDateTime;
use rusqlite::{OptionalExtension, TransactionBehavior, params};
use tokio::{
    sync::{Notify, oneshot, watch},
    time::{Instant, sleep_until, timeout},
};

use crate::boundary::{
    BackgroundService, CancellationToken, ErrorKind, GatewayError, Result, Shutdown,
    message::MessageSender, storage::Database,
};
use crate::provider::token_count::TokenCount;

use super::{
    cancelled,
    metrics::{ErrorSignal, Metrics},
    rollup, sender_name, sql, sqlite_count, stamp,
};

const CAPACITY: usize = 4096;
const BATCH: usize = 128;
const MAX_FACT_BYTES: usize = 16 * 1024;
const BATCH_DELAY: Duration = Duration::from_millis(50);
const FLUSH_TIMEOUT: Duration = Duration::from_secs(5);
const WRITE_RETRY_LIMIT: Duration = Duration::from_secs(5);
const WRITE_SLICE: Duration = Duration::from_millis(250);
const WRITE_RETRY_DELAY: Duration = Duration::from_millis(25);
const VERIFY_TIMEOUT: Duration = Duration::from_millis(250);
const VERIFY_RETRY_MIN: Duration = Duration::from_millis(100);
const VERIFY_RETRY_MAX: Duration = Duration::from_secs(1);
const WRITE_DEADLINE_ELAPSED: &str =
    "audit batch write deadline elapsed before starting a transaction";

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
        original_tokens: TokenCount,
        compressed_tokens: TokenCount,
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
                    && original_tokens.as_i64().is_some()
                    && compressed_tokens.as_i64().is_some()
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

    fn table(&self) -> &'static str {
        match self {
            Self::Llm { .. } => "audit_llm_call",
            Self::Tool { .. } => "audit_tool_call",
            Self::UserMessage { .. } => "audit_user_message",
            Self::Compaction { .. } => "audit_compaction",
        }
    }

    fn write(&self, conn: &rusqlite::Connection) -> rusqlite::Result<i64> {
        let inserted = match self {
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
                    params![epoch, time, session_id, request_id, model, provider, sqlite_count(*prompt_tokens)?,
                        sqlite_count(*completion_tokens)?, sqlite_count(*cached_tokens)?, first_chunk_rt_ms, tokens_per_sec, sqlite_count(*duration_ms)?,
                        stop_reason])?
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
                        sqlite_count(*duration_ms)?
                    ],
                )?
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
                )?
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
                        original_tokens
                            .as_i64()
                            .expect("validated compaction audit count"),
                        compressed_tokens
                            .as_i64()
                            .expect("validated compaction audit count")
                    ],
                )?
            }
        };
        if inserted != 1 {
            return Err(rusqlite::Error::StatementChangedRows(inserted));
        }
        Ok(conn.last_insert_rowid())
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
                prompt_tokens: *prompt_tokens,
                completion_tokens: *completion_tokens,
                cached_tokens: *cached_tokens,
                llm_time_ms: *duration_ms,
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
                tool_time_ms: *duration_ms,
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
    first_failed: Option<u64>,
    first_uncertain: Option<u64>,
    verifying: Option<u64>,
}

impl Progress {
    fn confirmed(self, target: u64) -> bool {
        self.finished >= target && self.first_failed.is_none_or(|first| first > target)
    }

    fn usage_is_uncertain(self, target: u64) -> bool {
        self.first_uncertain
            .or(self.verifying)
            .is_some_and(|first| first <= target)
    }
}

#[derive(Default)]
struct Queue {
    progress: Progress,
    pending: VecDeque<Pending>,
    flush_to: u64,
    warned_dropped: bool,
}

pub struct Audit {
    database: Arc<dyn Database>,
    reads: Arc<dyn Database>,
    metrics: Arc<Metrics>,
    queue: Mutex<Queue>,
    progress: watch::Sender<Progress>,
    ready: Notify,
}

impl Audit {
    pub(super) fn new(
        database: Arc<dyn Database>,
        reads: Arc<dyn Database>,
        metrics: Arc<Metrics>,
    ) -> Self {
        Self {
            database,
            reads,
            metrics,
            queue: Mutex::default(),
            progress: watch::channel(Progress::default()).0,
            ready: Notify::new(),
        }
    }

    pub(super) fn uses_database(&self, database: &Arc<dyn Database>) -> bool {
        Arc::ptr_eq(&self.database, database)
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
            let first = !std::mem::replace(&mut queue.warned_dropped, true);
            drop(queue);
            self.metrics.error(ErrorSignal::AuditDropped);
            if first {
                tracing::warn!(
                    ?error,
                    "audit queue unavailable, dropping rows (usage may be incomplete)"
                );
            }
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

    pub(crate) fn verify_start(&self) -> Result<()> {
        if self.progress.borrow().phase != Phase::New {
            return Err(GatewayError::new(
                ErrorKind::Conflict,
                "audit writer already started or closed",
            ));
        }
        Ok(())
    }

    pub async fn wait_ready(&self, cancel: &CancellationToken) -> Result<()> {
        let mut receiver = self.progress.subscribe();
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return cancelled(cancel),
            _ = receiver.wait_for(|progress| progress.phase != Phase::New) => {},
        }
        self.check_ready()
    }

    pub(in crate::services) fn check_ready(&self) -> Result<()> {
        if self.progress.borrow().phase == Phase::Running {
            return Ok(());
        }
        Err(GatewayError::new(
            ErrorKind::Unavailable,
            "audit writer stopped before readiness",
        ))
    }

    /// Confirms durable submission through the accepted prefix.
    pub async fn flush(&self, cancel: &CancellationToken) -> Result<()> {
        self.wait_prefix(cancel, false).await
    }

    /// Usage reads the committed facts after the prefix settles, including confirmed rollbacks.
    pub(super) async fn wait_for_usage(&self, cancel: &CancellationToken) -> Result<()> {
        self.wait_prefix(cancel, true).await
    }

    async fn wait_prefix(&self, cancel: &CancellationToken, for_usage: bool) -> Result<()> {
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
            result = timeout(FLUSH_TIMEOUT, receiver.wait_for(|p| {
                p.finished >= start.accepted || p.phase == Phase::Closed
                    || (for_usage && p.usage_is_uncertain(start.accepted))
            })) => result,
        };
        if let Ok(Ok(progress)) = result {
            let settled = if for_usage {
                progress.finished >= start.accepted && !progress.usage_is_uncertain(start.accepted)
            } else {
                progress.confirmed(start.accepted)
            };
            if settled {
                return Ok(());
            }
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

    async fn write_batch(&self, rows: Vec<Pending>, stop: &CancellationToken) {
        let (facts, receipts): (Vec<_>, Vec<_>) =
            rows.into_iter().map(|row| (row.fact, row.receipt)).unzip();
        let facts: Arc<[AuditFact]> = facts.into();
        let deadline = Instant::now() + WRITE_RETRY_LIMIT;
        let result = self
            .persist(facts.clone(), 0..facts.len(), deadline, stop)
            .await;
        match result {
            Ok(Outcome::Split(error)) if facts.len() > 1 => {
                self.count_write_failure(&error);
                for (index, receipt) in receipts.into_iter().enumerate() {
                    let outcome = self
                        .persist(facts.clone(), index..index + 1, deadline, stop)
                        .await;
                    self.settle([receipt], outcome);
                }
            }
            result => self.settle(receipts, result),
        }
    }

    async fn persist(
        &self,
        facts: Arc<[AuditFact]>,
        range: std::ops::Range<usize>,
        deadline: Instant,
        stop: &CancellationToken,
    ) -> Result<Outcome> {
        let outcome = self
            .attempt_with_retry(facts.clone(), range.clone(), false, deadline, stop)
            .await?;
        match outcome {
            Outcome::ProjectionFailed(error) => {
                self.metrics.error(ErrorSignal::UsageRollupFailed);
                self.count_write_failure(&error);
            }
            Outcome::Split(error) if range.len() == 1 => self.count_write_failure(&error),
            outcome => return Ok(outcome),
        }
        // A confirmed rollback permits a fact-only retry. Commit the fact and invalidate the rollup together.
        self.attempt_with_retry(facts, range, true, deadline, stop)
            .await
    }

    async fn attempt_with_retry(
        &self,
        facts: Arc<[AuditFact]>,
        range: std::ops::Range<usize>,
        invalidate: bool,
        deadline: Instant,
        stop: &CancellationToken,
    ) -> Result<Outcome> {
        loop {
            let outcome = self
                .attempt(facts.clone(), range.clone(), invalidate, deadline, stop)
                .await;
            let retry_at = Instant::now() + WRITE_RETRY_DELAY;
            if !matches!(&outcome, Err(error) if error.kind != ErrorKind::WriteUncertain && super::sqlite_busy(error))
                || retry_at + WRITE_SLICE > deadline
            {
                return outcome;
            }
            // Return the shared SQLite owner to Wake and cache work between busy attempts.
            sleep_until(retry_at).await;
        }
    }

    async fn attempt(
        &self,
        facts: Arc<[AuditFact]>,
        range: std::ops::Range<usize>,
        invalidate: bool,
        deadline: Instant,
        stop: &CancellationToken,
    ) -> Result<Outcome> {
        before_write_deadline(deadline)?;
        let (witness, mut prepared) = oneshot::channel();
        let outcome = super::query(
            self.database.as_ref(),
            &CancellationToken::new(),
            move |conn| {
                let previous: u64 = conn
                    .query_row("PRAGMA busy_timeout", [], |row| row.get::<_, u32>(0))
                    .map_err(sql)?
                    .into();
                conn.busy_timeout(before_write_deadline(deadline)?.min(WRITE_SLICE))
                    .map_err(sql)?;
                let outcome = write_transaction(conn, &facts[range], invalidate, witness);
                if let Err(error) = conn.busy_timeout(Duration::from_millis(previous)) {
                    tracing::error!(%error, "audit could not restore SQLite busy timeout");
                }
                outcome
            },
        )
        .await;
        if let Err(error) = &outcome
            && error.kind == ErrorKind::WriteUncertain
            && let Ok(rows) = prepared.try_recv()
        {
            match self.verify_unknown(rows.into(), stop).await {
                Some(true) => {
                    tracing::warn!("audit commit acknowledgement recovered from SQLite");
                    return Ok(Outcome::Committed);
                }
                Some(false) => {
                    return Err(GatewayError::new(
                        ErrorKind::Unavailable,
                        "audit batch rolled back",
                    ));
                }
                None => {}
            }
        }
        outcome
    }

    async fn verify_unknown(
        &self,
        rows: Arc<[InsertedRow]>,
        stop: &CancellationToken,
    ) -> Option<bool> {
        let mut progress = self.progress.subscribe();
        let mut backoff = VERIFY_RETRY_MIN;
        if let Some(committed) = self.read_witness(rows.clone()).await {
            return Some(committed);
        }
        {
            let mut queue = self.queue.lock().unwrap();
            queue.progress.verifying = Some(queue.progress.finished + 1);
            self.progress.send_replace(queue.progress);
        }
        tracing::warn!("audit commit could not be verified; waiting for the SQLite witness");
        loop {
            tokio::select! {
                biased;
                _ = stop.cancelled() => return None,
                _ = progress.wait_for(|p| p.phase != Phase::Running) => return None,
                _ = tokio::time::sleep(backoff) => {},
            }
            if let Some(committed) = self.read_witness(rows.clone()).await {
                return Some(committed);
            }
            backoff = (backoff * 2).min(VERIFY_RETRY_MAX);
        }
    }

    async fn read_witness(&self, rows: Arc<[InsertedRow]>) -> Option<bool> {
        let cancel = CancellationToken::new();
        let _guard = cancel.clone().drop_guard();
        timeout(
            VERIFY_TIMEOUT,
            confirm_batch(self.reads.as_ref(), rows, &cancel),
        )
        .await
        .ok()?
        .ok()
        .flatten()
    }

    fn count_write_failure(&self, error: &GatewayError) {
        self.metrics.error(if super::sqlite_busy(error) {
            ErrorSignal::DatabaseBusy
        } else if error.detail == WRITE_DEADLINE_ELAPSED {
            ErrorSignal::AuditUnavailable
        } else {
            ErrorSignal::AuditWriteFailed
        });
    }

    fn settle(
        &self,
        receipts: impl IntoIterator<IntoIter: ExactSizeIterator, Item = oneshot::Sender<Result<()>>>,
        result: Result<Outcome>,
    ) {
        let receipts = receipts.into_iter();
        let count = receipts.len() as u64;
        let error = match result {
            Ok(Outcome::Committed) => None,
            Ok(Outcome::Split(error) | Outcome::ProjectionFailed(error)) | Err(error) => {
                Some(error)
            }
        };
        if let Some(error) = &error {
            self.count_write_failure(error);
            if error.detail != WRITE_DEADLINE_ELAPSED {
                tracing::error!(?error, count, "audit write failed");
            }
        }
        {
            let mut queue = self.queue.lock().unwrap();
            let first = queue.progress.finished + 1;
            queue.progress.verifying = None;
            if let Some(error) = &error {
                queue.progress.first_failed.get_or_insert(first);
                if error.kind == ErrorKind::WriteUncertain {
                    queue.progress.first_uncertain.get_or_insert(first);
                }
            }
            queue.progress.finished += count;
            self.progress.send_replace(queue.progress);
        }
        for receipt in receipts {
            let _ = receipt.send(match &error {
                None => Ok(()),
                Some(error) => Err(GatewayError::new(error.kind, error.detail.clone())),
            });
        }
    }
}

fn before_write_deadline(deadline: Instant) -> Result<Duration> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(GatewayError::new(
            ErrorKind::TimedOut,
            WRITE_DEADLINE_ELAPSED,
        ));
    }
    Ok(remaining)
}

enum Outcome {
    Committed,
    Split(GatewayError),
    ProjectionFailed(GatewayError),
}

struct InsertedRow {
    table: &'static str,
    id: i64,
}

async fn confirm_batch(
    database: &dyn Database,
    rows: Arc<[InsertedRow]>,
    cancel: &CancellationToken,
) -> Result<Option<bool>> {
    super::query(database, cancel, move |conn| {
        // The audit writer cannot reuse a candidate row ID while verifying this transaction.
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Deferred)
            .map_err(sql)?;
        let mut present = 0;
        for row in rows.iter() {
            let mut statement = tx
                .prepare_cached(&format!("SELECT 1 FROM {} WHERE id = ?", row.table))
                .map_err(sql)?;
            present += usize::from(
                statement
                    .query_row([row.id], |_| Ok(()))
                    .optional()
                    .map_err(sql)?
                    .is_some(),
            );
        }
        tx.commit().map_err(sql)?;
        Ok(if present == rows.len() {
            Some(true)
        } else if present == 0 {
            Some(false)
        } else {
            None
        })
    })
    .await
}

fn write_transaction(
    conn: &mut rusqlite::Connection,
    facts: &[AuditFact],
    invalidate: bool,
    witness: oneshot::Sender<Vec<InsertedRow>>,
) -> Result<Outcome> {
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql)?;
    let mut inserted = Vec::with_capacity(facts.len());
    for fact in facts {
        let id = match fact.write(&tx) {
            Ok(id) => id,
            Err(error) => {
                let can_split = isolatable(&error);
                let rolled_back = super::abort_write(tx, error)?;
                return if can_split {
                    Ok(Outcome::Split(rolled_back))
                } else {
                    Err(rolled_back)
                };
            }
        };
        inserted.push(InsertedRow {
            table: fact.table(),
            id,
        });
    }
    let projection = if invalidate {
        tx.execute("DELETE FROM usage_rollup_meta WHERE id = 1", [])
            .and_then(|_| {
                if rollup::built(&tx)? {
                    return Err(rusqlite::Error::StatementChangedRows(0));
                }
                Ok(())
            })
    } else {
        update_projection(&tx, facts)
    };
    if let Err(error) = projection {
        let rolled_back = super::abort_write(tx, error)?;
        return if invalidate {
            Err(rolled_back)
        } else {
            Ok(Outcome::ProjectionFailed(rolled_back))
        };
    }
    let _ = witness.send(inserted);
    match super::commit_write(tx) {
        Ok(()) => Ok(Outcome::Committed),
        Err(error)
            if error.kind != ErrorKind::WriteUncertain
                && error.source.as_ref().is_some_and(|source| {
                    source
                        .downcast_ref::<rusqlite::Error>()
                        .is_some_and(isolatable)
                }) =>
        {
            Ok(Outcome::Split(error))
        }
        Err(error) => Err(error),
    }
}

fn isolatable(error: &rusqlite::Error) -> bool {
    matches!(error, rusqlite::Error::StatementChangedRows(_))
        || matches!(
            error.sqlite_error_code(),
            Some(
                rusqlite::ErrorCode::ConstraintViolation
                    | rusqlite::ErrorCode::TypeMismatch
                    | rusqlite::ErrorCode::TooBig
                    | rusqlite::ErrorCode::Unknown
            )
        )
}

fn update_projection(conn: &rusqlite::Connection, facts: &[AuditFact]) -> rusqlite::Result<()> {
    if rollup::built(conn)? {
        let mut upsert = conn.prepare_cached(&rollup::upsert_values())?;
        facts
            .iter()
            .filter_map(AuditFact::contribution)
            .try_for_each(|cell| cell.write(&mut upsert))?;
    }
    Ok(())
}

struct Worker<'a>(&'a Audit);

impl Drop for Worker<'_> {
    fn drop(&mut self) {
        let mut queue = self.0.queue.lock().unwrap();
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

impl Audit {
    async fn write_pending(&self, stop: CancellationToken) -> Result<()> {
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
            self.write_batch(batch, &stop).await;
        }
        Ok(())
    }
}

#[async_trait]
impl BackgroundService for Audit {
    async fn run(&self, stop: CancellationToken) -> Result<()> {
        self.write_pending(stop).await
    }
}

impl Audit {
    async fn drain(&self) -> Result<()> {
        let mut receiver = self.progress.subscribe();
        self.close_admission();
        if matches!(receiver.wait_for(|p| p.phase == Phase::Closed).await,
            Ok(progress) if progress.confirmed(progress.accepted))
        {
            return Ok(());
        }
        Err(GatewayError::new(
            ErrorKind::Unavailable,
            "audit shutdown included failed writes",
        ))
    }
}

#[async_trait]
impl Shutdown for Audit {
    async fn shutdown(&self) -> Result<()> {
        self.drain().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::ops::tests::{FileDb, config, message};

    struct DelayedDatabase {
        start_at: Instant,
        real: Arc<FileDb>,
    }

    #[async_trait]
    impl Database for DelayedDatabase {
        async fn execute(
            &self,
            job: crate::boundary::storage::SqliteJob,
            cancel: &CancellationToken,
        ) -> Result<()> {
            sleep_until(self.start_at).await;
            self.real.execute(job, cancel).await
        }
    }

    #[tokio::test]
    async fn shared_deadline_checks_queued_transactions_and_subsequent_attempts() {
        let db = FileDb::fixture();
        let deadline = Instant::now() + Duration::from_millis(30);
        let audit = Audit::new(
            Arc::new(DelayedDatabase {
                start_at: deadline,
                real: db.clone(),
            }),
            db.clone(),
            Arc::new(Metrics::new(config(true))),
        );
        let facts: Arc<[AuditFact]> = vec![message("deadline", None)].into();
        for _ in 0..2 {
            let result = audit
                .persist(facts.clone(), 0..1, deadline, &CancellationToken::new())
                .await;
            assert!(matches!(result, Err(error) if error.kind == ErrorKind::TimedOut));
        }
        let rows = super::super::query(db.as_ref(), &CancellationToken::new(), |conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM audit_user_message WHERE session_id = 'deadline'",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map_err(sql)
        })
        .await
        .unwrap();
        assert_eq!(rows, 0);
    }

    #[tokio::test]
    async fn batch_witness_distinguishes_absent_partial_and_unreadable_rows() {
        let db = FileDb::fixture();
        let row = |id| InsertedRow {
            table: "audit_user_message",
            id,
        };
        assert_eq!(
            confirm_batch(db.as_ref(), vec![row(5)].into(), &CancellationToken::new())
                .await
                .unwrap(),
            Some(false)
        );
        assert_eq!(
            confirm_batch(
                db.as_ref(),
                vec![row(1), row(5)].into(),
                &CancellationToken::new()
            )
            .await
            .unwrap(),
            None
        );
        let vanished = InsertedRow {
            table: "audit_missing",
            id: 1,
        };
        assert!(
            confirm_batch(
                db.as_ref(),
                vec![vanished].into(),
                &CancellationToken::new()
            )
            .await
            .is_err()
        );
    }
}
