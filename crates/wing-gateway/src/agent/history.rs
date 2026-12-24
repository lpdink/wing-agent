use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use chrono::{Local, NaiveDateTime};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{Mutex, Semaphore, SemaphorePermit};
use uuid::Uuid;

use crate::boundary::{
    CancellationToken, Document, ErrorKind, GatewayError, Result,
    event::{Audience, Event, EventSink},
    message::RequestContext,
    model::{ContentBlock, ModelContent, ModelMessage, ToolCall},
    provider::Usage,
    storage::{HistoryLog, MediaRef},
};

use super::{
    cancelled, check_cancel,
    compact::{AUX_APPLY_GUARD, AuxOwner, HistoryOwner, TailUpdate},
};

#[path = "history_budget.rs"]
mod budget;

pub(super) use budget::Lease;

use budget::{CONFIRMATIONS, HYDRATIONS, LIVE, REPLAY, RESIDENT, capacity_error};

pub(super) const MAX_HISTORY_BYTES: usize = 128 * 1024 * 1024;
pub(super) const MAX_HISTORY_RECORDS: usize = 131_072;
const MAX_INDEX_RECORDS: usize = 2_000_000;
const MAX_ACTIVE_REPLAY_BYTES: usize = 256 * 1024 * 1024;
const SCAN_BATCH: usize = 64;
const INGEST_SLICE_BYTES: usize = 2 * 1024 * 1024;
const MAX_OWNER_TAIL: usize = 16;
const MAX_OWNER_TAIL_BYTES: usize = 256 * 1024;
const MAX_FALLBACK_ROWS: usize = 8192;
const MAX_FALLBACK_BYTES: usize = 16 * 1024 * 1024;

pub(super) fn now() -> NaiveDateTime {
    let now = Local::now();
    chrono::DateTime::from_timestamp_micros(now.timestamp_micros()).map_or_else(
        || now.naive_local(),
        |utc| utc.with_timezone(&Local).naive_local(),
    )
}

pub(super) fn object(value: Value) -> Document {
    match value {
        Value::Object(fields) => fields,
        _ => unreachable!("expected object literal"),
    }
}

pub(super) fn optional_fields(mut fields: Document) -> Document {
    fields.retain(|_, value| !value.is_null());
    fields
}

pub(super) fn event(context: &RequestContext, kind: &str, fields: Document) -> Event {
    Event {
        kind: kind.into(),
        session_id: Some(context.session_id.clone()),
        request_id: context.request_id.clone(),
        created_at: now(),
        uuid: None,
        fields: optional_fields(fields),
    }
}

pub(super) fn identified(mut event: Event) -> Event {
    event.uuid = Some(Uuid::new_v4().simple().to_string());
    event
}

pub(super) fn event_payload(event: &Event) -> Document {
    let mut payload = event.fields.clone();
    payload.extend(optional_fields(object(json!({
        "type": event.kind, "uuid": event.uuid, "request_id": event.request_id,
        "session_id": event.session_id, "created_at": event.created_at,
    }))));
    payload
}

pub(super) fn event_record(event: &Event) -> Document {
    let mut record = event_payload(event);
    record.insert("role".into(), json!("event"));
    if event.kind == "turn_result" {
        record.shift_remove("result");
    }
    record
}

pub(super) fn message_record(role: &str, mut fields: Document) -> Document {
    fields.insert("role".into(), json!(role));
    fields.insert("uuid".into(), json!(Uuid::new_v4().to_string()));
    fields.insert("ts".into(), json!(now()));
    optional_fields(fields)
}

pub(super) fn media_value(media: &[MediaRef], disk: bool) -> Value {
    let mut media = json!(media);
    if disk && let Value::Array(items) = &mut media {
        for item in items {
            if let Value::Object(fields) = item {
                fields.retain(|_, value| !value.is_null());
            }
        }
    }
    media
}

pub(super) fn blocks_value(blocks: &[ContentBlock]) -> Value {
    Value::Array(
        blocks.iter().map(|block| Value::Object(optional_fields(match block {
            ContentBlock::Text(text) => object(json!({"type": "text", "text": text})),
            ContentBlock::Thinking { text, signature, redacted } => object(json!({
                "type": "thinking", "thinking": text, "signature": signature, "redacted": redacted,
            })),
            ContentBlock::ToolUse(call) => object(json!({
                "type": "tool_use", "id": call.id, "name": call.name,
                "input": call.arguments, "input_error": call.arguments_error,
            })),
        }))).collect(),
    )
}

pub(super) fn usage_document(usage: &Usage) -> Document {
    optional_fields(object(json!({
        "model": usage.model, "request_id": usage.request_id, "stop_reason": usage.stop_reason,
        "prompt_tokens": usage.prompt_tokens, "completion_tokens": usage.completion_tokens,
        "cached_tokens": usage.cached_tokens, "first_chunk_rt_ms": usage.first_chunk_rt_ms,
        "tokens_per_sec": usage.tokens_per_sec,
    })))
}

pub(super) async fn compute<T: Send + 'static>(
    workers: &Arc<Semaphore>,
    cancel: &CancellationToken,
    job: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let slot = tokio::select! {
        biased;
        _ = cancel.cancelled() => return Err(cancelled()),
        slot = workers.clone().acquire_owned() => slot.map_err(|_| {
            GatewayError::new(ErrorKind::Unavailable, "agent history workers closed")
        })?,
    };
    tokio::task::spawn_blocking(move || {
        let _slot = slot;
        job()
    })
    .await
    .map_err(|error| {
        GatewayError::new(
            ErrorKind::Internal,
            format!("agent history job failed: {error}"),
        )
    })?
}

pub(super) async fn compute_bulk<T: Send + 'static>(
    cancel: &CancellationToken,
    job: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    compute(&budget::BULK, cancel, job).await
}

pub(super) async fn compute_projection<T: Send + 'static>(
    workers: &Arc<Semaphore>,
    kind: Append,
    cancel: &CancellationToken,
    job: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    let lane = if matches!(kind, Append::Pair) {
        &*budget::PAIRS
    } else {
        workers
    };
    compute(lane, cancel, job).await
}

pub(super) fn hold_pending(bytes: usize) -> Result<Lease> {
    budget::PENDING.reserve(bytes)
}

pub(super) fn admit_rewrite() -> Result<SemaphorePermit<'static>> {
    budget::REWRITES
        .try_acquire()
        .map_err(|_| capacity_error("rewrite"))
}

#[derive(Clone, Copy, Default)]
pub(super) struct Space {
    pub(super) bytes: usize,
    pub(super) rows: usize,
}

impl Space {
    const LIMIT: Self = Self {
        bytes: MAX_HISTORY_BYTES,
        rows: MAX_HISTORY_RECORDS,
    };
    const CLOSURE: Self = Self {
        bytes: 64 * 1024,
        rows: 3,
    };
    const OWNER_CLOSURE: Self = Self {
        bytes: 32 * 1024,
        rows: 2,
    };

    fn plus(self, other: Self) -> Self {
        Self {
            bytes: self.bytes.saturating_add(other.bytes),
            rows: self.rows.saturating_add(other.rows),
        }
    }

    fn charged(self) -> usize {
        self.bytes.saturating_add(self.rows.saturating_mul(256))
    }

    fn fits(self) -> Result<()> {
        if self.bytes > Self::LIMIT.bytes || self.rows > Self::LIMIT.rows {
            Err(GatewayError::new(
                ErrorKind::HistoryTooLarge,
                "agent history exceeds its recoverable space budget",
            ))
        } else {
            Ok(())
        }
    }
}

struct Tip {
    uuid: Option<String>,
    uncertain: Option<String>,
    used: Space,
    tool_batch: Space,
    resident: Lease,
    live: Option<SemaphorePermit<'static>>,
    rows: usize,
    last_row: Option<String>,
    physical_bytes: usize,
}

impl Tip {
    fn check(&self) -> Result<()> {
        match &self.uncertain {
            Some(detail) => Err(GatewayError::new(ErrorKind::WriteUncertain, detail)),
            None => Ok(()),
        }
    }
}

pub(super) struct Journal {
    pub(super) aux_owner: Arc<AuxOwner>,
    log: Arc<dyn HistoryLog>,
    sink: Arc<dyn EventSink>,
    workers: Arc<Semaphore>,
    tip: Mutex<Tip>,
    draft_published: AtomicBool,
}

#[derive(Clone, Copy)]
pub(super) enum Append {
    Regular,
    ToolFact,
    Pair,
    Result,
    Compact,
}

impl Journal {
    pub(super) fn new(
        log: Arc<dyn HistoryLog>,
        sink: Arc<dyn EventSink>,
        workers: Arc<Semaphore>,
        history: &Hydrated,
    ) -> Self {
        Self {
            aux_owner: AuxOwner::for_log(&log),
            log,
            sink,
            workers,
            tip: Mutex::new(Tip {
                uuid: history.tip.clone(),
                uncertain: None,
                used: history.space,
                tool_batch: Space::default(),
                resident: RESIDENT.reserve(0).expect("empty lease"),
                live: None,
                rows: history.rows,
                last_row: history.last_row.clone(),
                physical_bytes: history.physical_bytes,
            }),
            draft_published: AtomicBool::new(false),
        }
    }

    pub(super) async fn sync_tail(
        &self,
        session_id: &str,
        owner: Option<&dyn HistoryOwner>,
        cancel: &CancellationToken,
    ) -> Result<Option<String>> {
        let mut tip = self.tip.lock().await;
        tip.check()?;
        check_cancel(cancel)?;
        let tail = match owner {
            Some(owner) => match owner
                .confirmed_tail(session_id, tip.rows, tip.uuid.as_deref(), cancel)
                .await?
            {
                TailUpdate::Events(tail) => tail,
                TailUpdate::Reopen => return Err(tail_changed()),
            },
            None if tip.rows <= MAX_FALLBACK_ROWS && tip.physical_bytes <= MAX_FALLBACK_BYTES => {
                self.read_tail(tip.rows, tip.last_row.as_deref(), cancel)
                    .await?
            }
            None => {
                return Err(GatewayError::new(
                    ErrorKind::Unavailable,
                    "long history requires an owner-confirmed tail; reopen from the current history",
                ));
            }
        };
        if tail.is_empty() {
            return Ok(tip.uuid.clone());
        }
        if tail.len() > MAX_OWNER_TAIL {
            return Err(tail_changed());
        }
        let previous = tip.uuid.clone();
        let session_id = session_id.to_owned();
        let (next, bytes, rows) = compute(&CONFIRMATIONS, cancel, move || {
            let mut next = previous;
            let mut bytes = 0;
            for row in &tail {
                if string(row, "parent_uuid") != next.as_deref()
                    || string(row, "role") != Some("event")
                    || !matches!(
                        string(row, "type"),
                        Some("done" | "error" | "interrupted" | "compact_done" | "turn_result")
                    )
                    || string(row, "session_id").is_some_and(|id| id != session_id)
                    || !valid_event(row)
                {
                    return Err(tail_changed());
                }
                next = Some(
                    string(row, "uuid")
                        .filter(|id| !id.is_empty())
                        .ok_or_else(tail_changed)?
                        .to_owned(),
                );
                bytes += document_bytes(row)?;
                if bytes > MAX_OWNER_TAIL_BYTES {
                    return Err(GatewayError::new(
                        ErrorKind::Overloaded,
                        "confirmed owner tail exceeds its byte limit",
                    ));
                }
            }
            Ok((next, bytes, tail.len()))
        })
        .await?;
        tip.rows += rows;
        tip.physical_bytes = tip.physical_bytes.saturating_add(bytes);
        tip.used = tip.used.plus(Space { bytes, rows });
        tip.last_row.clone_from(&next);
        tip.uuid = next.clone();
        Ok(next)
    }

    pub(super) async fn reload(&self, cancel: &CancellationToken) -> Result<Hydrated> {
        let tip = self.tip.lock().await;
        tip.check()?;
        hydrate_inner(self.log.as_ref(), cancel).await
    }

    pub(super) async fn install_recovered(&self, history: &mut Hydrated) {
        let mut tip = self.tip.lock().await;
        tip.uuid.clone_from(&history.tip);
        tip.last_row.clone_from(&history.last_row);
        tip.rows = history.rows;
        tip.physical_bytes = history.physical_bytes;
        tip.used = history.space;
        tip.tool_batch = Space::default();
        if let Some(resident) = history.resident.take() {
            tip.resident = resident;
        }
        if let Some(live) = history.live.take() {
            tip.live = Some(live);
        }
    }

    pub(super) fn reset_draft(&self) {
        self.draft_published.store(false, Ordering::Release);
    }

    pub(super) fn draft_published(&self) -> bool {
        self.draft_published.load(Ordering::Acquire)
    }

    async fn read_tail(
        &self,
        rows: usize,
        last_row: Option<&str>,
        cancel: &CancellationToken,
    ) -> Result<Vec<Document>> {
        let mut stream = self.log.records(cancel.clone()).await?;
        let mut sequence = 0;
        let mut tail = Vec::new();
        while let Some(row) = next_record(&mut stream, cancel).await? {
            if sequence + 1 == rows && string(&row, "uuid") != last_row {
                return Err(tail_changed());
            }
            if sequence >= MAX_FALLBACK_ROWS + MAX_OWNER_TAIL {
                return Err(tail_changed());
            }
            if sequence >= rows {
                if tail.len() == MAX_OWNER_TAIL {
                    return Err(tail_changed());
                }
                tail.push(row);
            }
            sequence += 1;
            if sequence.is_multiple_of(SCAN_BATCH) {
                tokio::task::yield_now().await;
            }
        }
        if sequence < rows {
            return Err(tail_changed());
        }
        Ok(tail)
    }

    pub(super) async fn confirmed_tip(&self) -> Option<String> {
        self.tip.lock().await.uuid.clone()
    }

    pub(super) fn log(&self) -> &dyn HistoryLog {
        self.log.as_ref()
    }

    pub(super) async fn reserve_tools(&self, space: Space) -> Result<()> {
        let mut tip = self.tip.lock().await;
        tip.check()?;
        let reserved = tip.used.plus(space).plus(Space::CLOSURE);
        reserved.fits()?;
        if tip
            .rows
            .saturating_add(space.rows)
            .saturating_add(Space::CLOSURE.rows)
            > MAX_INDEX_RECORDS
        {
            return Err(GatewayError::new(
                ErrorKind::HistoryTooLarge,
                "agent history topology exceeds its index limit",
            ));
        }
        tip.resident.resize(reserved.charged())?;
        tip.tool_batch = space;
        Ok(())
    }

    pub(super) async fn release_tools(&self) {
        let mut tip = self.tip.lock().await;
        tip.tool_batch = Space::default();
        let retained = tip
            .used
            .plus(Space::CLOSURE)
            .charged()
            .min(tip.resident.size());
        tip.resident.release_to(retained);
    }

    pub(super) async fn admit_tool(&self, cancel: &CancellationToken) -> Result<()> {
        let tip = self.tip.lock().await;
        tip.check()?;
        check_cancel(cancel)
    }

    pub(super) async fn append(
        &self,
        records: Vec<Document>,
        kind: Append,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.append_checked(records, kind, cancel, || Ok(())).await
    }

    pub(super) async fn append_checked(
        &self,
        records: Vec<Document>,
        kind: Append,
        cancel: &CancellationToken,
        precommit: impl FnOnce() -> Result<()> + Send,
    ) -> Result<()> {
        let mut state = self.tip.lock().await;
        self.append_locked(&mut state, records, kind, cancel, precommit)
            .await
    }

    async fn append_locked(
        &self,
        state: &mut Tip,
        records: Vec<Document>,
        kind: Append,
        cancel: &CancellationToken,
        precommit: impl FnOnce() -> Result<()> + Send,
    ) -> Result<()> {
        state.check()?;
        check_cancel(cancel)?;
        let reserved = match kind {
            Append::Regular | Append::ToolFact => Space::CLOSURE.plus(state.tool_batch),
            Append::Pair | Append::Compact => Space::CLOSURE,
            Append::Result => Space::OWNER_CLOSURE.plus(state.tool_batch),
        };
        let detached = matches!(kind, Append::Compact);
        let used = if detached {
            Space::default()
        } else {
            state.used
        };
        let parent = if detached { None } else { state.uuid.clone() };
        let workers = match kind {
            Append::Result => &*CONFIRMATIONS,
            Append::Compact => &*budget::BULK,
            Append::Pair | Append::ToolFact => &*budget::PAIRS,
            Append::Regular => &self.workers,
        };
        let (records, retry, tip, space) = compute(workers, cancel, move || {
            let mut records = records;
            let mut next = parent;
            let mut space = Space {
                rows: records.len(),
                ..Space::default()
            };
            for record in &mut records {
                if let Some(parent) = next {
                    record.insert("parent_uuid".into(), json!(parent));
                }
                let id = record
                    .entry("uuid")
                    .or_insert_with(|| json!(Uuid::new_v4().to_string()));
                next = id.as_str().map(str::to_owned);
                record.entry("ts").or_insert_with(|| json!(now()));
                space.bytes = space.bytes.saturating_add(document_bytes(record)?);
            }
            let retry = matches!(kind, Append::Pair).then(|| records.clone());
            Ok((records, retry, next, space))
        })
        .await?;
        let next = used.plus(space);
        let charge = next.plus(reserved);
        charge.fits()?;
        if state
            .rows
            .saturating_add(space.rows)
            .saturating_add(reserved.rows)
            > MAX_INDEX_RECORDS
        {
            return Err(GatewayError::new(
                ErrorKind::HistoryTooLarge,
                "agent history topology exceeds its index limit",
            ));
        }
        check_cancel(cancel)?;
        let previous_charge = state.resident.size();
        state
            .resident
            .resize(previous_charge.max(charge.charged()))?;
        if let Err(error) = precommit().and_then(|()| check_cancel(cancel)) {
            state.resident.release_to(previous_charge);
            return Err(error);
        }
        let mut result = self.log.append(records, cancel).await;
        if let Some(retry) = retry
            && result.as_ref().is_err_and(retryable_write)
        {
            tracing::warn!("retrying rolled-back assistant/tool history batch");
            result = self.log.append(retry, cancel).await;
        }
        match result {
            Ok(()) => {
                state.resident.release_to(charge.charged());
                state.last_row.clone_from(&tip);
                state.uuid = tip;
                state.used = next;
                state.rows += space.rows;
                state.physical_bytes = state.physical_bytes.saturating_add(space.bytes);
                if matches!(kind, Append::Pair | Append::Compact) {
                    state.tool_batch = Space::default();
                }
                Ok(())
            }
            Err(error) => {
                state.resident.release_to(previous_charge);
                if error.kind == ErrorKind::WriteUncertain {
                    state.uncertain = Some(error.detail.clone());
                }
                Err(error)
            }
        }
    }

    pub(super) fn publish_to(&self, audience: Audience, event: Event) -> Result<()> {
        let kind = event.kind.clone();
        let error = self.sink.publish(audience, event).err();
        if let Some(error) = error {
            tracing::error!(event = kind, error_kind = ?error.kind, "agent event publication failed");
            return Err(error);
        }
        if matches!(kind.as_str(), "text" | "reasoning" | "tool_call_stream") {
            self.draft_published.store(true, Ordering::Release);
        }
        Ok(())
    }

    pub(super) fn publish(&self, event: Event) -> Result<()> {
        self.publish_to(Audience::Session, event)
    }

    pub(super) async fn publish_fact<T>(
        &self,
        event: Event,
        cancel: &CancellationToken,
        on_commit: impl FnOnce() -> T + Send,
    ) -> Result<(T, Result<()>)> {
        let mut tip = self.tip.lock().await;
        let record = event_record(&event);
        if !valid_event(&record) {
            return Err(GatewayError::new(
                ErrorKind::InvalidInput,
                "invalid persisted event payload",
            ));
        }
        self.append_locked(&mut tip, vec![record], Append::ToolFact, cancel, || Ok(()))
            .await?;
        Ok((on_commit(), self.publish(event)))
    }
}

pub(super) fn retryable_write(error: &GatewayError) -> bool {
    matches!(
        error.kind,
        ErrorKind::Internal | ErrorKind::Unavailable | ErrorKind::TimedOut
    )
}

fn tail_changed() -> GatewayError {
    GatewayError::new(
        ErrorKind::HistoryChanged,
        "session chain changed; reopen the agent from confirmed history",
    )
}

#[derive(Default)]
pub(super) struct Hydrated {
    pub(super) tip: Option<String>,
    pub(super) messages: Vec<Arc<Document>>,
    pub(super) usage_anchor: Option<(usize, u64)>,
    pub(super) space: Space,
    pub(super) rows: usize,
    pub(super) compactions: HashSet<Uuid>,
    pub(super) last_row: Option<String>,
    pub(super) physical_bytes: usize,
    pub(super) incomplete_compactions: Vec<String>,
    pub(super) resident: Option<Lease>,
    pub(super) live: Option<SemaphorePermit<'static>>,
}

struct Record {
    parent: Option<String>,
    boundary: Option<String>,
    is_message: bool,
    prompt_tokens: Option<u64>,
    bytes: usize,
    ordinal: usize,
    compact_candidate: Option<Uuid>,
}

struct History {
    order: Vec<String>,
    parents: HashSet<String>,
    records: HashMap<String, Record>,
    payloads: Option<HashMap<String, Document>>,
    payload_bytes: usize,
    payload_charge: usize,
    replay: Lease,
    rows: usize,
    physical_bytes: usize,
    last_row: Option<String>,
}

impl History {
    fn new() -> Result<Self> {
        Ok(Self {
            order: Vec::new(),
            parents: HashSet::new(),
            records: HashMap::new(),
            payloads: Some(HashMap::new()),
            payload_bytes: 0,
            payload_charge: 0,
            replay: REPLAY.reserve(0)?,
            rows: 0,
            physical_bytes: 0,
            last_row: None,
        })
    }

    fn ingest(&mut self, documents: Vec<(Document, usize)>) -> Result<()> {
        for (record, weight) in documents {
            self.rows += 1;
            self.last_row = string(&record, "uuid").map(str::to_owned);
            let bytes = document_bytes(&record)?;
            self.physical_bytes = self.physical_bytes.saturating_add(bytes);
            if self.rows > MAX_INDEX_RECORDS {
                return Err(GatewayError::new(
                    ErrorKind::HistoryTooLarge,
                    "agent history topology exceeds its index limit",
                ));
            }
            let Some(id) = string(&record, "uuid").filter(|uuid| !uuid.is_empty()) else {
                continue;
            };
            if !["parent_uuid", "unzip_last_uuid"].iter().all(|key| {
                record
                    .get(*key)
                    .is_none_or(|value| value.is_null() || value.is_string())
            }) {
                tracing::warn!(uuid = id, "skipped malformed agent history topology");
                continue;
            }
            let role = string(&record, "role");
            let is_message = role != Some("event");
            if !is_message {
                if !string(&record, "type").is_some_and(known_event) {
                    continue;
                }
                if !valid_event(&record) {
                    tracing::warn!(uuid = id, "skipped malformed agent history event");
                    continue;
                }
            } else if decode_message(&record, id).is_err() {
                tracing::warn!(uuid = id, "skipped malformed agent history message");
                continue;
            }
            let parent = string(&record, "parent_uuid").map(str::to_owned);
            let compact_candidate = (parent.is_none()
                && string(&record, "sender") == Some("compaction"))
            .then(|| Uuid::parse_str(id).ok())
            .flatten()
            .filter(|uuid| uuid.get_version_num() == 5);
            let index_charge = 512usize
                .saturating_add(id.len().saturating_mul(3))
                .saturating_add(
                    parent
                        .as_ref()
                        .map_or(0, |value| value.len().saturating_mul(2)),
                )
                .saturating_add(string(&record, "usage_boundary_uuid").map_or(0, str::len));
            self.replay
                .resize(self.replay.size().saturating_add(index_charge))?;
            self.parents.extend(parent.iter().cloned());
            self.order.push(id.to_owned());
            let prompt_tokens = (role == Some("assistant"))
                .then(|| record.get("usage")?.get("prompt_tokens")?.as_u64())
                .flatten()
                .filter(|&tokens| tokens > 0);
            self.records.insert(
                id.to_owned(),
                Record {
                    parent,
                    is_message,
                    prompt_tokens,
                    bytes,
                    ordinal: self.rows,
                    compact_candidate,
                    boundary: string(&record, "usage_boundary_uuid").map(str::to_owned),
                },
            );
            if is_message && let Some(payloads) = &mut self.payloads {
                self.payload_bytes = self.payload_bytes.saturating_add(bytes);
                if self.payload_bytes <= MAX_HISTORY_BYTES
                    && self
                        .replay
                        .resize(self.replay.size().saturating_add(weight))
                        .is_ok()
                {
                    self.payload_charge = self.payload_charge.saturating_add(weight);
                    payloads.insert(id.to_owned(), record);
                } else {
                    self.payloads = None;
                    self.replay
                        .resize(self.replay.size() - self.payload_charge)?;
                    self.payload_charge = 0;
                }
            }
        }
        Ok(())
    }

    fn descends_from<'a>(
        &'a self,
        mut tail: &'a str,
        root: &str,
        cancel: &CancellationToken,
    ) -> Result<bool> {
        let Some(first) = self.records.get(tail) else {
            return Ok(false);
        };
        let mut ordinal = first.ordinal;
        while let Some(parent) = self
            .records
            .get(tail)
            .and_then(|record| record.parent.as_deref())
        {
            check_cancel(cancel)?;
            let Some(parent_row) = self.records.get(parent) else {
                return Ok(false);
            };
            if parent_row.ordinal >= ordinal {
                return Ok(false);
            }
            tail = parent;
            ordinal = parent_row.ordinal;
        }
        Ok(tail == root)
    }

    fn active(
        mut self,
        apply_guard: Option<Document>,
        cancel: &CancellationToken,
    ) -> Result<(Hydrated, Vec<(usize, String)>)> {
        let mut compactions = HashSet::new();
        let mut incomplete = HashSet::new();
        for (id, record) in &self.records {
            check_cancel(cancel)?;
            if let Some(uuid) = record.compact_candidate {
                let boundary = match apply_guard
                    .as_ref()
                    .filter(|guard| string(guard, "candidate_uuid") == Some(id))
                {
                    Some(guard) => string(guard, "final_uuid"),
                    None => record.boundary.as_deref(),
                };
                if let Some(tail) = boundary
                    && self.descends_from(tail, id, cancel)?
                {
                    compactions.insert(uuid);
                } else {
                    tracing::warn!(uuid = id, "ignoring truncated automatic compaction branch");
                    incomplete.insert(id.clone());
                }
            }
        }
        let leaves = self
            .order
            .iter()
            .rev()
            .filter(|id| !self.parents.contains(*id));
        let mut rejected = HashSet::new();
        let mut tip = None;
        let mut chain = Vec::new();
        for id in leaves.chain(self.order.last()) {
            let mut next = Some(id.as_str());
            let mut seen = HashSet::new();
            let mut candidate = Vec::new();
            let mut valid = true;
            while let Some(uuid) = next {
                check_cancel(cancel)?;
                if incomplete.contains(uuid) || rejected.contains(uuid) {
                    valid = false;
                    break;
                }
                if !seen.insert(uuid) {
                    return Err(GatewayError::new(
                        ErrorKind::HistoryChanged,
                        "cycle in agent history parent chain",
                    ));
                }
                let Some(record) = self.records.get(uuid) else {
                    tracing::warn!(uuid, "agent history parent is missing");
                    break;
                };
                candidate.push(uuid);
                next = record.parent.as_deref();
            }
            if valid {
                tip = Some(id.clone());
                chain = candidate.into_iter().map(str::to_owned).collect();
                break;
            }
            rejected.extend(candidate);
        }
        let mut chain = chain
            .into_iter()
            .map(|id| {
                let record = self.records.remove(&id).unwrap();
                (id, record)
            })
            .collect::<Vec<_>>();
        chain.reverse();
        let indexes: HashMap<_, _> = chain
            .iter()
            .enumerate()
            .map(|(i, (id, _))| (id.as_str(), i))
            .collect();
        let mut start = Some(0);
        let mut latest = 0;
        for (_, record) in &chain {
            if let Some(boundary) = record.boundary.as_deref() {
                start = indexes.get(boundary).map(|&index| {
                    latest = latest.max(index + 1);
                    latest
                });
                if start.is_none() {
                    tracing::warn!(
                        uuid = boundary,
                        "agent usage boundary is not on the active chain"
                    );
                }
            }
        }
        let mut hydrated = Hydrated {
            tip,
            rows: self.rows,
            compactions,
            incomplete_compactions: incomplete.into_iter().collect(),
            physical_bytes: self.physical_bytes,
            last_row: self.last_row,
            ..Hydrated::default()
        };
        let mut missing = Vec::new();
        let mut message_index = 0;
        let mut active_bytes: usize = 0;
        for (i, (id, record)) in chain.into_iter().enumerate() {
            check_cancel(cancel)?;
            hydrated.space = hydrated.space.plus(Space {
                bytes: record.bytes,
                rows: 1,
            });
            if start.is_some_and(|start| i >= start)
                && let Some(tokens) = record.prompt_tokens
            {
                hydrated.usage_anchor = Some((message_index, tokens));
            }
            if record.is_message {
                active_bytes = active_bytes.saturating_add(record.bytes);
                if active_bytes > MAX_ACTIVE_REPLAY_BYTES {
                    return Err(GatewayError::new(
                        ErrorKind::HistoryTooLarge,
                        "active agent context exceeds its replay byte budget",
                    ));
                }
                if let Some(payloads) = &mut self.payloads {
                    hydrated
                        .messages
                        .push(Arc::new(payloads.remove(&id).ok_or_else(tail_changed)?));
                } else {
                    missing.push((record.ordinal, id));
                }
                message_index += 1;
            }
        }
        let resident = Space {
            bytes: active_bytes,
            rows: message_index,
        };
        hydrated.resident = Some(RESIDENT.reserve(resident.plus(Space::CLOSURE).charged())?);
        Ok((hydrated, missing))
    }
}

async fn next_record(
    stream: &mut crate::boundary::ResultStream<Document>,
    cancel: &CancellationToken,
) -> Result<Option<Document>> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(cancelled()),
        next = stream.next() => next.transpose(),
    }
}

pub(super) async fn hydrate(
    log: &dyn HistoryLog,
    _workers: &Arc<Semaphore>,
    cancel: &CancellationToken,
) -> Result<Hydrated> {
    let live = LIVE
        .try_acquire()
        .map_err(|_| capacity_error("live window"))?;
    let mut loaded = hydrate_inner(log, cancel).await?;
    loaded.live = Some(live);
    Ok(loaded)
}

async fn hydrate_inner(log: &dyn HistoryLog, cancel: &CancellationToken) -> Result<Hydrated> {
    check_cancel(cancel)?;
    let _admission = HYDRATIONS
        .try_acquire()
        .map_err(|_| capacity_error("hydration"))?;
    let apply_guard = log.read_aux(AUX_APPLY_GUARD, cancel).await?;
    let mut stream = log.records(cancel.clone()).await?;
    let mut history = History::new()?;
    let mut slices = IngestSlices::default();
    loop {
        let batch = slices.next(&mut stream, cancel).await?;
        if batch.is_empty() {
            break;
        }
        history = compute_bulk(cancel, move || {
            history.ingest(batch)?;
            Ok(history)
        })
        .await?;
    }
    let stop = cancel.clone();
    let (mut hydrated, missing) =
        compute_bulk(cancel, move || history.active(apply_guard, &stop)).await?;
    if !missing.is_empty() {
        let (mut index, mut ordered) = compute_bulk(cancel, move || {
            let index: HashMap<_, _> = missing
                .into_iter()
                .enumerate()
                .map(|(i, (ordinal, id))| (ordinal, (i, id)))
                .collect();
            let ordered = vec![None; index.len()];
            Ok((index, ordered))
        })
        .await?;
        let mut stream = log.records(cancel.clone()).await?;
        let mut rows = 0;
        while let Some(row) = next_record(&mut stream, cancel).await? {
            rows += 1;
            if let Some((i, id)) = index.remove(&rows) {
                if string(&row, "uuid") != Some(&id) {
                    return Err(tail_changed());
                }
                ordered[i] = Some(Arc::new(row));
            }
            if rows.is_multiple_of(SCAN_BATCH) {
                tokio::task::yield_now().await;
            }
        }
        if rows != hydrated.rows || !index.is_empty() {
            return Err(tail_changed());
        }
        hydrated.messages = ordered.into_iter().flatten().collect();
    }
    Ok(hydrated)
}

#[derive(Default)]
struct IngestSlices {
    carry: Option<(Document, usize)>,
}

impl IngestSlices {
    async fn next(
        &mut self,
        stream: &mut crate::boundary::ResultStream<Document>,
        cancel: &CancellationToken,
    ) -> Result<Vec<(Document, usize)>> {
        let mut batch = Vec::new();
        let mut bytes: usize = 0;
        for _ in 0..SCAN_BATCH {
            let (row, weight) = match self.carry.take() {
                Some(record) => record,
                None => match next_record(stream, cancel).await? {
                    Some(row) => {
                        let weight = ingest_weight(&row, cancel).await?;
                        (row, weight)
                    }
                    None => break,
                },
            };
            let estimated = bytes.saturating_add(weight);
            if !batch.is_empty() && estimated > INGEST_SLICE_BYTES {
                self.carry = Some((row, weight));
                break;
            }
            batch.push((row, weight));
            bytes = estimated;
            if bytes >= INGEST_SLICE_BYTES {
                break;
            }
        }
        Ok(batch)
    }
}

async fn ingest_weight(document: &Document, cancel: &CancellationToken) -> Result<usize> {
    use std::mem::size_of;

    enum Children<'a> {
        Object(serde_json::map::Iter<'a>),
        Array(std::slice::Iter<'a, Value>),
    }
    let mut stack = vec![Children::Object(document.iter())];
    let mut bytes = size_of::<Document>();
    let mut steps = 0;
    while let Some(children) = stack.last_mut() {
        let next = match children {
            Children::Object(entries) => entries
                .next()
                .map(|(key, value)| (key.capacity() + 64, value)),
            Children::Array(entries) => entries.next().map(|value| (0, value)),
        };
        if let Some((key, value)) = next {
            bytes = bytes.saturating_add(size_of::<Value>() + key);
            match value {
                Value::String(value) => bytes = bytes.saturating_add(value.capacity()),
                Value::Array(values) => {
                    bytes = bytes
                        .saturating_add((values.capacity() - values.len()) * size_of::<Value>());
                    stack.push(Children::Array(values.iter()));
                }
                Value::Object(values) => stack.push(Children::Object(values.iter())),
                _ => {}
            }
        } else {
            stack.pop();
        }
        steps += 1;
        if steps == 1024 {
            check_cancel(cancel)?;
            tokio::task::yield_now().await;
            steps = 0;
        }
    }
    Ok(bytes)
}

pub(super) fn document_bytes(record: &Document) -> Result<usize> {
    #[derive(Default)]
    struct Count(usize);
    impl std::io::Write for Count {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count::default();
    serde_json::to_writer(&mut count, record).map_err(|error| {
        GatewayError::new(
            ErrorKind::Internal,
            format!("history record encoding: {error}"),
        )
    })?;
    Ok(count.0)
}

fn string<'a>(record: &'a Document, key: &str) -> Option<&'a str> {
    record.get(key).and_then(Value::as_str)
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum StoredBlock {
    Text {
        text: String,
    },
    Thinking {
        #[serde(default)]
        thinking: String,
        signature: Option<String>,
        #[serde(default)]
        redacted: bool,
    },
    ToolUse {
        id: String,
        name: String,
        #[serde(default)]
        input: Document,
        input_error: Option<String>,
    },
}

impl From<StoredBlock> for ContentBlock {
    fn from(block: StoredBlock) -> Self {
        match block {
            StoredBlock::Text { text } => Self::Text(text),
            StoredBlock::Thinking {
                thinking,
                signature,
                redacted,
            } => Self::Thinking {
                text: thinking,
                signature,
                redacted,
            },
            StoredBlock::ToolUse {
                id,
                name,
                input,
                input_error,
            } => Self::ToolUse(ToolCall {
                id,
                name,
                arguments: input,
                arguments_error: input_error,
            }),
        }
    }
}

pub(super) fn decode_message(record: &Document, id: &str) -> std::result::Result<ModelMessage, ()> {
    let role = string(record, "role").ok_or(())?;
    let text = || string(record, "content").unwrap_or_default().to_owned();
    let media = || {
        record
            .get("media")
            .filter(|value| !value.is_null())
            .map_or(Ok(Vec::new()), |value| {
                Vec::<MediaRef>::deserialize(value).map_err(|_| ())
            })
    };
    let blocks = record
        .get("content_blocks")
        .filter(|value| !value.is_null());
    if role != "assistant" && blocks.is_some() {
        return Err(());
    }
    let content = match role {
        "system" => ModelContent::System(text()),
        "user" => ModelContent::User {
            text: text(),
            media: media()?,
            origin_session_id: string(record, "origin_session_id").map(str::to_owned),
        },
        "assistant" => {
            if ["content", "reasoning_content", "tool_calls"]
                .iter()
                .any(|&key| record.contains_key(key))
            {
                return Err(());
            }
            let blocks = blocks
                .map(Vec::<StoredBlock>::deserialize)
                .transpose()
                .map_err(|_| ())?;
            ModelContent::Assistant(
                blocks
                    .unwrap_or_default()
                    .into_iter()
                    .map(ContentBlock::from)
                    .collect(),
            )
        }
        "tool" => ModelContent::Tool {
            tool_call_id: string(record, "tool_call_id")
                .unwrap_or_default()
                .to_owned(),
            text: text(),
            media: media()?,
        },
        _ => return Err(()),
    };
    Ok(ModelMessage {
        uuid: Some(id.to_owned()),
        content,
    })
}

pub(super) fn valid_event(record: &Document) -> bool {
    fn valid_time(value: &Value) -> bool {
        value.as_f64().is_some()
            || value.as_str().is_some_and(|text| {
                chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f").is_ok()
                    || chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f").is_ok()
                    || chrono::DateTime::parse_from_rfc3339(text).is_ok()
            })
    }
    let has = |key: &str, predicate: fn(&Value) -> bool| record.get(key).is_some_and(predicate);
    let strings = |keys: &[&str]| keys.iter().all(|&key| has(key, Value::is_string));
    let ints = |keys: &[&str]| {
        keys.iter()
            .all(|&key| has(key, |value| value.as_i64().is_some()))
    };
    let objects = |key| has(key, Value::is_object);
    let array = |key| has(key, Value::is_array);
    let optional = |key, predicate: fn(&Value) -> bool| {
        record
            .get(key)
            .is_none_or(|value| value.is_null() || predicate(value))
    };
    if !record.get("created_at").is_none_or(valid_time)
        || !optional("session_id", Value::is_string)
        || !record.get("request_id").is_none_or(Value::is_string)
    {
        return false;
    }
    match string(record, "type") {
        Some("diff_content") => {
            strings(&["path", "new_text", "tool_call_id"])
                && ints(&["old_start_line", "new_start_line"])
                && optional("old_text", Value::is_string)
        }
        Some("ask" | "ask_settled") => {
            has("questions", |value| {
                value
                    .as_array()
                    .is_some_and(|items| items.iter().all(Value::is_object))
            }) && record.get("tool_call_id").is_none_or(Value::is_string)
                && (record["type"] == "ask"
                    || matches!(
                        string(record, "state"),
                        Some("answered" | "cancelled" | "expired" | "interrupted")
                    ))
                && optional("answer", Value::is_string)
        }
        Some("interrupted") => has("dropped_request_ids", |value| {
            value
                .as_array()
                .is_some_and(|items| items.iter().all(Value::is_string))
        }),
        Some("compact_done") => crate::provider::token_count::valid_receipt(record),
        Some("text" | "reasoning" | "user_message_accepted") => strings(&["content"]),
        Some("user_message_queued") => strings(&["origin_request_id", "content"]) && array("media"),
        Some("user_message_committed") => {
            strings(&["message_uuid", "content"]) && array("origin_request_ids") && array("media")
        }
        Some("user_messages_dropped") => array("origin_request_ids"),
        Some("tool_call_stream") => strings(&["tool_call_id", "tool_name"]),
        Some("tool_call") => strings(&["tool_call_id", "tool_name"]) && objects("tool_args"),
        Some("tool_call_result") => {
            strings(&["tool_call_id", "tool_name", "tool_result"])
                && objects("tool_args")
                && array("tool_media")
                && has("tool_success", Value::is_boolean)
        }
        Some("tool_execution_timing") => {
            strings(&["tool_call_id"])
                && objects("timing")
                && record["timing"]
                    .get("elapsed_ms")
                    .and_then(Value::as_i64)
                    .is_some()
                && record["timing"]
                    .get("running")
                    .is_some_and(Value::is_boolean)
        }
        Some("tool_result_turn") => strings(&["tool_use_id", "tool_name", "content"]),
        Some("assistant_turn") => array("content_blocks"),
        Some("llm_call_metrics") => {
            ints(&["prompt_tokens", "completion_tokens", "cached_tokens"])
                && has("first_chunk_rt_ms", Value::is_number)
                && has("tokens_per_sec", Value::is_number)
        }
        Some("context_stats") => ints(&["message_count", "total_tokens"]),
        Some("branch_targets") => array("targets"),
        Some("sync_session" | "session_history_refreshed") => {
            strings(&["session_id"])
                && array("pending_user_messages")
                && matches!(
                    string(record, "status"),
                    Some("idle" | "inactive" | "working" | "waiting")
                )
        }
        Some("aside_delta") => matches!(string(record, "kind"), Some("text" | "reasoning")),
        Some("turn_result") => {
            record.get("subtype").is_none_or(Value::is_string)
                && record.get("is_error").is_none_or(Value::is_boolean)
                && record
                    .get("duration_ms")
                    .is_none_or(|value| value.as_i64().is_some())
                && record
                    .get("num_turns")
                    .is_none_or(|value| value.as_i64().is_some())
                && record.get("errors").is_none_or(|value| {
                    value
                        .as_array()
                        .is_some_and(|items| items.iter().all(Value::is_string))
                })
                && optional("usage", Value::is_object)
        }
        Some("error") => {
            record.get("message").is_none_or(Value::is_string)
                && record
                    .get("status_code")
                    .is_none_or(|value| value.as_i64().is_some())
        }
        Some(kind) => known_event(kind),
        None => false,
    }
}

fn known_event(kind: &str) -> bool {
    matches!(
        kind,
        "turn_started"
            | "turn_result"
            | "done"
            | "error"
            | "diff_content"
            | "ask"
            | "ask_settled"
            | "interrupted"
            | "compact_done"
            | "user_message_accepted"
            | "tool_call_result"
            | "llm_call_metrics"
            | "text"
            | "reasoning"
            | "tool_call"
            | "tool_execution_timing"
            | "tool_call_stream"
            | "assistant_turn"
            | "tool_result_turn"
            | "llm_call_finished"
            | "context_stats"
            | "notice"
            | "delivered"
            | "user_message_queued"
            | "user_message_committed"
            | "user_messages_dropped"
            | "branch_targets"
            | "sync_session"
            | "session_history_refreshed"
            | "session_init"
            | "session_state_changed"
            | "settings_changed"
            | "aside_started"
            | "aside_delta"
            | "aside_done"
            | "aside_failed"
    )
}

#[cfg(test)]
#[path = "history_repair_tests.rs"]
mod repair_tests;
