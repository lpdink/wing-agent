use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use chrono::{Local, NaiveDateTime};
use futures_util::StreamExt;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{Mutex, Semaphore};
use uuid::Uuid;

use crate::boundary::{
    CancellationToken, Document, ErrorKind, GatewayError, Result,
    event::{Audience, Event, EventSink},
    message::RequestContext,
    model::{ContentBlock, ModelContent, ModelMessage, ToolCall},
    provider::Usage,
    storage::{HistoryLog, MediaRef},
};

use super::{cancelled, check_cancel};

pub(super) const MAX_HISTORY_BYTES: usize = 128 * 1024 * 1024;
pub(super) const MAX_HISTORY_RECORDS: usize = 131_072;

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
    log: Arc<dyn HistoryLog>,
    sink: Arc<dyn EventSink>,
    workers: Arc<Semaphore>,
    tip: Mutex<Tip>,
}

#[derive(Clone, Copy)]
pub(super) enum Append {
    Regular,
    Pair,
    Result,
}

impl Journal {
    pub(super) fn new(
        log: Arc<dyn HistoryLog>,
        sink: Arc<dyn EventSink>,
        workers: Arc<Semaphore>,
        history: &Hydrated,
    ) -> Self {
        Self {
            log,
            sink,
            workers,
            tip: Mutex::new(Tip {
                uuid: history.tip.clone(),
                uncertain: None,
                used: history.space,
                tool_batch: Space::default(),
            }),
        }
    }

    pub(super) async fn reload(&self, cancel: &CancellationToken) -> Result<Hydrated> {
        let mut tip = self.tip.lock().await;
        tip.check()?;
        let history = hydrate(self.log.as_ref(), &self.workers, cancel).await?;
        tip.uuid.clone_from(&history.tip);
        tip.used = history.space;
        tip.tool_batch = Space::default();
        Ok(history)
    }

    pub(super) async fn reserve_tools(&self, space: Space) -> Result<()> {
        let mut tip = self.tip.lock().await;
        tip.check()?;
        tip.used.plus(space).plus(Space::CLOSURE).fits()?;
        tip.tool_batch = space;
        Ok(())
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
        let mut state = self.tip.lock().await;
        self.append_locked(&mut state, records, kind, cancel).await
    }

    async fn append_locked(
        &self,
        state: &mut Tip,
        records: Vec<Document>,
        kind: Append,
        cancel: &CancellationToken,
    ) -> Result<()> {
        state.check()?;
        check_cancel(cancel)?;
        let reserved = match kind {
            Append::Regular => Space::CLOSURE.plus(state.tool_batch),
            Append::Pair => Space::CLOSURE,
            Append::Result => Space::OWNER_CLOSURE,
        };
        let parent = state.uuid.clone();
        let (records, retry, tip, space) = compute(&self.workers, cancel, move || {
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
        state.used.plus(space).plus(reserved).fits()?;
        let mut result = self.log.append(records, cancel).await;
        if let Some(retry) = retry
            && result.as_ref().is_err_and(retryable_write)
        {
            tracing::warn!("retrying rolled-back assistant/tool history batch");
            result = self.log.append(retry, cancel).await;
        }
        match result {
            Ok(()) => {
                state.uuid = tip;
                state.used = state.used.plus(space);
                if !matches!(kind, Append::Regular) {
                    state.tool_batch = Space::default();
                }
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
        self.append_locked(&mut tip, vec![record], Append::Regular, cancel)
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

#[derive(Default)]
pub(super) struct Hydrated {
    pub(super) tip: Option<String>,
    pub(super) messages: Vec<ModelMessage>,
    pub(super) prompt_tokens: Option<u64>,
    pub(super) bytes: usize,
    pub(super) space: Space,
}

struct Record {
    parent: Option<String>,
    boundary: Option<String>,
    message: Option<ModelMessage>,
    prompt_tokens: Option<u64>,
    message_bytes: usize,
}

#[derive(Default)]
struct History {
    order: Vec<String>,
    parents: HashSet<String>,
    records: HashMap<String, Record>,
    space: Space,
}

impl History {
    fn ingest(&mut self, documents: Vec<Document>) -> Result<()> {
        for record in documents {
            let bytes = document_bytes(&record)?;
            self.space = self.space.plus(Space { bytes, rows: 1 });
            self.space.fits()?;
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
            let message = if role == Some("event") {
                if !string(&record, "type").is_some_and(known_event) {
                    continue;
                }
                if !valid_event(&record) {
                    tracing::warn!(uuid = id, "skipped malformed agent history event");
                    continue;
                }
                None
            } else {
                match decode_message(&record, id) {
                    Ok(message) => Some(message),
                    Err(()) => {
                        tracing::warn!(uuid = id, "skipped malformed agent history message");
                        continue;
                    }
                }
            };
            let parent = string(&record, "parent_uuid").map(str::to_owned);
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
                    message,
                    prompt_tokens,
                    message_bytes: bytes,
                    boundary: string(&record, "usage_boundary_uuid").map(str::to_owned),
                },
            );
        }
        Ok(())
    }

    fn active(mut self) -> Result<Hydrated> {
        let tip = self
            .order
            .iter()
            .rev()
            .find(|id| !self.parents.contains(*id))
            .or_else(|| self.order.last())
            .cloned();
        let mut chain = Vec::new();
        let mut next = tip.clone();
        let mut seen = HashSet::new();
        while let Some(id) = next.take() {
            if !seen.insert(id.clone()) {
                return Err(GatewayError::new(
                    ErrorKind::HistoryChanged,
                    "cycle in agent history parent chain",
                ));
            }
            let Some(record) = self.records.remove(&id) else {
                tracing::warn!(uuid = id, "agent history parent is missing");
                break;
            };
            next.clone_from(&record.parent);
            chain.push((id, record));
        }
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
            }
        }
        let mut hydrated = Hydrated {
            tip,
            space: self.space,
            ..Hydrated::default()
        };
        for (i, (_, record)) in chain.into_iter().enumerate() {
            if start.is_some_and(|start| i >= start) && record.prompt_tokens.is_some() {
                hydrated.prompt_tokens = record.prompt_tokens;
            }
            if let Some(message) = record.message {
                hydrated.bytes += record.message_bytes;
                hydrated.messages.push(message);
            }
        }
        Ok(hydrated)
    }
}

pub(super) async fn hydrate(
    log: &dyn HistoryLog,
    workers: &Arc<Semaphore>,
    cancel: &CancellationToken,
) -> Result<Hydrated> {
    check_cancel(cancel)?;
    let mut stream = log.records(cancel.clone()).await?;
    let mut history = History::default();
    loop {
        let mut batch = Vec::new();
        for _ in 0..8 {
            let next = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(cancelled()),
                next = stream.next() => next,
            };
            let Some(record) = next else { break };
            batch.push(record?);
        }
        if batch.is_empty() {
            return compute(workers, cancel, || history.active()).await;
        }
        history = compute(workers, cancel, move || {
            history.ingest(batch)?;
            Ok(history)
        })
        .await?;
    }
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
        Some("compact_done") => ints(&["original_tokens", "compressed_tokens"]),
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
