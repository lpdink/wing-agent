use crate::boundary::storage::HistoryRecord;
use std::{
    collections::{HashMap, HashSet},
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use chrono::{Local, NaiveDateTime};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{Mutex, oneshot};
use uuid::Uuid;

use crate::boundary::{
    CancellationToken, Document, ErrorKind, GatewayError, Result,
    event::{Audience, Event, EventSink},
    message::RequestContext,
    model::{ContentBlock, ModelContent, ModelMessage, ToolCall},
    provider::Usage,
    storage::{CompactionApplyGuard, HistoryLog, MediaRef},
};

use super::{
    cancelled, check_cancel,
    compact::{AUX_APPLY_GUARD, AuxOwner, HistoryOwner, TailUpdate},
};

const SCAN_BATCH: usize = 64;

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

pub(super) fn tool_block(call: &ToolCall) -> Document {
    let mut fields = object(json!({"type":"tool_use", "id":call.id, "name":call.name}));
    fields.insert(
        "input".into(),
        Value::Object(crate::boundary::json::copy_document(&call.arguments)),
    );
    fields
}

pub(super) fn blocks_value(blocks: &[ContentBlock]) -> Value {
    Value::Array(blocks.iter().map(|block| Value::Object(optional_fields(match block {
        ContentBlock::Text(text) => object(json!({"type": "text", "text": text})),
        ContentBlock::Thinking { text, signature, redacted } => object(json!({
            "type": "thinking", "thinking": text, "signature": signature, "redacted": redacted,
        })),
        ContentBlock::ToolUse(call) => {
            let mut fields = tool_block(call);
            if let Some(error) = &call.arguments_error {
                fields.insert("input_error".into(), error.as_str().into());
            }
            fields
        }
    }))).collect())
}

pub(super) fn arguments_encodable(call: &ToolCall, depth: usize) -> bool {
    call.arguments
        .values()
        .all(|value| crate::boundary::json::nonempty_containers_within(value, depth))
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
    cancel: &CancellationToken,
    job: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    check_cancel(cancel)?;
    let cancel = cancel.clone();
    let (reply, result) = oneshot::channel();
    let span = tracing::Span::current();
    // History and tool preparation must keep progressing while unrelated blocking I/O is parked.
    std::thread::Builder::new()
        .name("wing-agent-history".into())
        .spawn(move || {
            let outcome = catch_unwind(AssertUnwindSafe(|| {
                span.in_scope(|| {
                    check_cancel(&cancel)?;
                    job()
                })
            }))
            .unwrap_or_else(|panic| {
                let detail = panic
                    .downcast_ref::<String>()
                    .map(String::as_str)
                    .or_else(|| panic.downcast_ref::<&str>().copied())
                    .unwrap_or("unknown panic");
                Err(GatewayError::new(
                    ErrorKind::Internal,
                    format!("agent history job failed: {detail}"),
                ))
            });
            let _ = reply.send(outcome);
        })
        .map_err(|source| GatewayError {
            kind: ErrorKind::Unavailable,
            detail: format!("could not start agent history worker: {source}"),
            source: Some(source.into()),
        })?;
    result.await.map_err(|source| GatewayError {
        kind: ErrorKind::Internal,
        detail: "agent history worker lost its result".into(),
        source: Some(source.into()),
    })?
}

struct Tip {
    uuid: Option<String>,
    uncertain: Option<String>,
    rows: usize,
    last_row: Option<String>,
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
    tip: Mutex<Tip>,
    draft_published: AtomicBool,
}

#[derive(Clone, Copy)]
pub(super) enum Append {
    Regular,
    Pair,
    Compact,
}

impl Journal {
    pub(super) fn new(
        log: Arc<dyn HistoryLog>,
        sink: Arc<dyn EventSink>,
        history: &Hydrated,
    ) -> Self {
        Self {
            aux_owner: AuxOwner::for_log(&log),
            log,
            sink,
            tip: Mutex::new(Tip {
                uuid: history.tip.clone(),
                uncertain: None,
                rows: history.rows,
                last_row: history.last_row.clone(),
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
            None => {
                self.read_tail(tip.rows, tip.last_row.as_deref(), cancel)
                    .await?
            }
        };
        if tail.is_empty() {
            return Ok(tip.uuid.clone());
        }
        let previous = tip.uuid.clone();
        let session_id = session_id.to_owned();
        let stop = cancel.clone();
        let (next, rows) = compute(cancel, move || {
            let mut next = previous;
            for row in &tail {
                check_cancel(&stop)?;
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
            }
            Ok((next, tail.len()))
        })
        .await?;
        tip.rows += rows;
        tip.last_row.clone_from(&next);
        tip.uuid = next.clone();
        Ok(next)
    }

    pub(super) async fn reload(&self, cancel: &CancellationToken) -> Result<Hydrated> {
        let tip = self.tip.lock().await;
        tip.check()?;
        hydrate(self.log.as_ref(), cancel).await
    }

    pub(super) async fn install_recovered(&self, history: &Hydrated) {
        let mut tip = self.tip.lock().await;
        tip.uuid.clone_from(&history.tip);
        tip.last_row.clone_from(&history.last_row);
        tip.rows = history.rows;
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
    ) -> Result<Vec<HistoryRecord>> {
        let mut stream = self.log.records(cancel.clone()).await?;
        let mut sequence = 0;
        let mut tail = Vec::new();
        while let Some(row) = next_record(&mut stream, cancel).await? {
            if sequence + 1 == rows && string(&row, "uuid") != last_row {
                return Err(tail_changed());
            }
            if sequence >= rows {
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
        self.append_checked(
            records.into_iter().map(Into::into).collect(),
            kind,
            cancel,
            || Ok(()),
        )
        .await
    }

    pub(super) async fn append_records(
        &self,
        records: Vec<HistoryRecord>,
        kind: Append,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.append_locked(
            &mut *self.tip.lock().await,
            records,
            kind,
            cancel,
            || Ok(()),
        )
        .await
    }

    pub(super) async fn append_checked(
        &self,
        records: Vec<HistoryRecord>,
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
        records: Vec<HistoryRecord>,
        kind: Append,
        cancel: &CancellationToken,
        precommit: impl FnOnce() -> Result<()> + Send,
    ) -> Result<()> {
        state.check()?;
        check_cancel(cancel)?;
        let parent = if matches!(kind, Append::Compact) {
            None
        } else {
            state.uuid.clone()
        };
        let rows = records.len();
        let (records, retry, tip) = compute(cancel, move || {
            let mut records = records;
            let mut next = parent;
            for record in &mut records {
                if let Some(parent) = next {
                    record.insert("parent_uuid".into(), json!(parent));
                }
                let id = record
                    .entry("uuid")
                    .or_insert_with(|| json!(Uuid::new_v4().to_string()));
                next = id.as_str().map(str::to_owned);
                record.entry("ts").or_insert_with(|| json!(now()));
            }
            let retry = matches!(kind, Append::Pair).then(|| records.clone());
            Ok((records, retry, next))
        })
        .await?;
        check_cancel(cancel)?;
        precommit()?;
        check_cancel(cancel)?;
        let mut result = self.log.append_records(records, cancel).await;
        if let Some(retry) = retry
            && result.as_ref().is_err_and(retryable_write)
        {
            tracing::warn!("retrying rolled-back assistant/tool history batch");
            result = self.log.append_records(retry, cancel).await;
        }
        match result {
            Ok(()) => {
                state.last_row.clone_from(&tip);
                state.uuid = tip;
                state.rows += rows;
                Ok(())
            }
            Err(error) => {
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
        self.append_locked(
            &mut tip,
            vec![record.into()],
            Append::Regular,
            cancel,
            || Ok(()),
        )
        .await?;
        let value = on_commit();
        if event.kind != "diff_content" {
            return Ok((value, self.publish(event)));
        }
        let admission = self.sink.prepare_tool_fact(event);
        drop(tip);
        let delivery = match admission {
            Ok(Some(admission)) => admission.await,
            Ok(None) => Ok(()),
            Err(error) => Err(error),
        };
        Ok((value, delivery))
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
    pub(super) messages: Vec<Arc<HistoryRecord>>,
    pub(super) usage_anchor: Option<(usize, u64)>,
    pub(super) rows: usize,
    pub(super) compactions: HashSet<Uuid>,
    pub(super) last_row: Option<String>,
    pub(super) incomplete_compactions: Vec<String>,
}

struct Record {
    parent: Option<String>,
    boundary: Option<String>,
    payload: Option<HistoryRecord>,
    prompt_tokens: Option<u64>,
    ordinal: usize,
    compact_candidate: Option<Uuid>,
}

#[derive(Default)]
struct History {
    order: Vec<String>,
    parents: HashSet<String>,
    records: HashMap<String, Record>,
    rows: usize,
    last_row: Option<String>,
}

impl History {
    fn ingest(&mut self, documents: Vec<HistoryRecord>, cancel: &CancellationToken) -> Result<()> {
        for record in documents {
            check_cancel(cancel)?;
            self.rows += 1;
            self.last_row = string(&record, "uuid").map(str::to_owned);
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
                    prompt_tokens,
                    ordinal: self.rows,
                    compact_candidate,
                    boundary: string(&record, "usage_boundary_uuid").map(str::to_owned),
                    payload: is_message.then_some(record),
                },
            );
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
        apply_guard: Option<crate::boundary::json::OwnedDocument>,
        cancel: &CancellationToken,
    ) -> Result<Hydrated> {
        let apply_guard = apply_guard
            .as_deref()
            .map(CompactionApplyGuard::read)
            .transpose()?;
        let mut compactions = HashSet::new();
        let mut incomplete = HashSet::new();
        for (id, record) in &self.records {
            check_cancel(cancel)?;
            if let Some(uuid) = record.compact_candidate {
                let boundary = match apply_guard.filter(|guard| guard.candidate == id) {
                    Some(guard) => guard.final_row,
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
            last_row: self.last_row,
            ..Hydrated::default()
        };
        for (i, (_, record)) in chain.into_iter().enumerate() {
            check_cancel(cancel)?;
            if start.is_some_and(|start| i >= start)
                && let Some(tokens) = record.prompt_tokens
            {
                hydrated.usage_anchor = Some((hydrated.messages.len(), tokens));
            }
            if let Some(payload) = record.payload {
                hydrated.messages.push(Arc::new(payload));
            }
        }
        Ok(hydrated)
    }
}

async fn next_record(
    stream: &mut (impl futures_util::Stream<Item = Result<HistoryRecord>> + Unpin),
    cancel: &CancellationToken,
) -> Result<Option<HistoryRecord>> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(cancelled()),
        next = stream.next() => next.transpose(),
    }
}

pub(super) async fn hydrate(log: &dyn HistoryLog, cancel: &CancellationToken) -> Result<Hydrated> {
    check_cancel(cancel)?;
    let apply_guard = log.read_aux(AUX_APPLY_GUARD, cancel).await?;
    let mut stream = log.records(cancel.clone()).await?.fuse();
    let mut history = History::default();
    loop {
        let mut batch = Vec::with_capacity(SCAN_BATCH);
        for _ in 0..SCAN_BATCH {
            let Some(row) = next_record(&mut stream, cancel).await? else {
                break;
            };
            batch.push(row);
        }
        if batch.is_empty() {
            break;
        }
        let stop = cancel.clone();
        history = compute(cancel, move || {
            history.ingest(batch, &stop)?;
            Ok(history)
        })
        .await?;
    }
    let stop = cancel.clone();
    compute(cancel, move || history.active(apply_guard, &stop)).await
}

fn string<'a>(record: &'a Document, key: &str) -> Option<&'a str> {
    record.get(key).and_then(Value::as_str)
}

fn decode_block(value: &Value) -> std::result::Result<ContentBlock, ()> {
    let fields = value.as_object().ok_or(())?;
    let required = |key| string(fields, key).map(str::to_owned).ok_or(());
    let optional = |key| match fields.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        _ => Err(()),
    };
    Ok(match string(fields, "type") {
        Some("text") => ContentBlock::Text(required("text")?),
        Some("thinking") => ContentBlock::Thinking {
            text: if fields.contains_key("thinking") {
                required("thinking")?
            } else {
                String::new()
            },
            signature: optional("signature")?,
            redacted: fields
                .get("redacted")
                .map_or(Ok(false), |value| value.as_bool().ok_or(()))?,
        },
        Some("tool_use") => {
            let id = required("id")?;
            let name = required("name")?;
            let arguments_error = optional("input_error")?;
            let arguments = match fields.get("input") {
                Some(value @ Value::Object(input))
                    if crate::boundary::json::history_literal(value).is_none() =>
                {
                    crate::boundary::json::copy_document(input)
                }
                None => Document::new(),
                _ => return Err(()),
            };
            ContentBlock::ToolUse(ToolCall {
                id,
                name,
                arguments,
                arguments_error,
            })
        }
        _ => return Err(()),
    })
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
                .map(|value| {
                    value
                        .as_array()
                        .ok_or(())?
                        .iter()
                        .map(decode_block)
                        .collect::<std::result::Result<Vec<_>, _>>()
                })
                .transpose()?;
            ModelContent::Assistant(blocks.unwrap_or_default())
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
