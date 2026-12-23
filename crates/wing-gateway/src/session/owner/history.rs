use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Mutex, Weak},
};

use async_trait::async_trait;
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::boundary::{
    CancellationToken, Document, ErrorKind, Result, ResultStream,
    event::Event,
    storage::{HistoryLog, INBOX_CHECKPOINT},
};

use super::{
    State, error,
    metadata::{now, object, str_field},
};

#[derive(Default)]
pub(super) struct History(Mutex<HashMap<String, Arc<Document>>>);

impl History {
    pub(super) async fn load(
        log: &dyn HistoryLog,
        cancel: CancellationToken,
    ) -> Result<(Arc<Self>, Option<String>)> {
        let history = Arc::new(Self::default());
        let mut records = log.records(cancel.clone()).await?;
        let mut tip = None;
        while let Some(record) = records.next().await {
            let record = record?;
            if let (Some(id), Some(_)) = (str_field(&record, "uuid"), str_field(&record, "role")) {
                tip = Some(id.to_owned());
                history.insert(record);
            }
        }
        Ok((history, tip))
    }

    fn insert(&self, record: Document) {
        if let Some(id) = str_field(&record, "uuid") {
            self.0
                .lock()
                .unwrap()
                .insert(id.to_owned(), Arc::new(record));
        }
    }

    pub(super) fn get(&self, id: &str) -> Option<Arc<Document>> {
        self.0.lock().unwrap().get(id).cloned()
    }

    pub(super) fn chain(&self, tip: Option<String>, across_compaction: bool) -> Vec<Arc<Document>> {
        let mut records = Vec::new();
        let mut seen = HashSet::new();
        let mut cursor = tip;
        while let Some(id) = cursor.take() {
            if !seen.insert(id.clone()) {
                break;
            }
            let Some(record) = self.get(&id) else {
                break;
            };
            cursor = if across_compaction {
                str_field(&record, "unzip_last_uuid")
            } else {
                None
            }
            .or_else(|| str_field(&record, "parent_uuid"))
            .map(str::to_owned);
            records.push(record);
        }
        records.reverse();
        records
    }
}

pub(super) struct ObservedLog {
    pub(super) storage: Arc<dyn HistoryLog>,
    pub(super) state: Weak<Mutex<State>>,
    pub(super) writer: tokio::sync::Mutex<()>,
    pub(super) cpu: Arc<tokio::sync::Semaphore>,
}

#[derive(Deserialize, Serialize)]
struct InboxCheckpoint {
    uncertain: Vec<String>,
    candidate_ids: Vec<String>,
    candidate_records: Vec<String>,
    preceding_uuid: Option<String>,
}

impl ObservedLog {
    pub(super) async fn recover_inbox(
        log: &dyn HistoryLog,
        state: &mut State,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let Some(doc) = log.read_aux(INBOX_CHECKPOINT, cancel).await? else {
            return Ok(());
        };
        let checkpoint: InboxCheckpoint =
            serde_json::from_value(Value::Object(doc)).map_err(|err| {
                error(
                    ErrorKind::WriteUncertain,
                    format!("invalid inbox checkpoint: {err}"),
                )
            })?;
        state.uncertain.extend(checkpoint.uncertain);
        if checkpoint.candidate_records.is_empty() {
            if !checkpoint.candidate_ids.is_empty() {
                state.fenced = true;
            }
            return Ok(());
        }
        let mut previous = checkpoint.preceding_uuid.as_deref();
        let matches_chain = checkpoint.candidate_records.iter().all(|uuid| {
            let belongs = state
                .history
                .get(uuid)
                .is_some_and(|record| str_field(&record, "parent_uuid") == previous);
            previous = Some(uuid);
            belongs
        });
        if matches_chain {
            state.remember(checkpoint.candidate_ids);
        } else {
            state.fenced = checkpoint.candidate_ids.is_empty()
                || checkpoint
                    .candidate_records
                    .iter()
                    .any(|uuid| state.history.get(uuid).is_some())
                || state.tip != checkpoint.preceding_uuid;
            if state.fenced {
                tracing::error!("session history contains an incomplete input checkpoint batch");
            }
            state.uncertain.extend(checkpoint.candidate_ids);
        }
        Ok(())
    }

    pub(super) async fn append_event(&self, event: &Event) -> Result<()> {
        let _writer = self.writer.lock().await;
        let state = self.state()?;
        let parent = state.lock().unwrap().tip.clone();
        self.append_locked(
            &state,
            vec![event_record(event, parent.as_deref())],
            &CancellationToken::new(),
        )
        .await
    }

    fn state(&self) -> Result<Arc<Mutex<State>>> {
        self.state
            .upgrade()
            .ok_or_else(|| error(ErrorKind::Cancelled, "session history is closed"))
    }

    async fn append_locked(
        &self,
        state: &Mutex<State>,
        records: Vec<Document>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        if state.lock().unwrap().fenced {
            return Err(error(
                ErrorKind::WriteUncertain,
                "session history requires recovery",
            ));
        }
        if records
            .iter()
            .any(|record| str_field(record, "uuid").is_none_or(str::is_empty))
        {
            return Err(error(
                ErrorKind::Internal,
                "history append needs a UUID per record",
            ));
        }
        if records.is_empty() {
            return Ok(());
        }
        let cpu = self
            .cpu
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| error(ErrorKind::Unavailable, "history processing closed"))?;
        let (storage, mirror) = tokio::task::spawn_blocking(move || {
            let _cpu = cpu;
            let mirror = records.clone();
            (records, mirror)
        })
        .await
        .map_err(|err| {
            error(
                ErrorKind::Internal,
                format!("history batch preparation failed: {err}"),
            )
        })?;
        let mut checkpoint = {
            let state = state.lock().unwrap();
            InboxCheckpoint {
                uncertain: state.uncertain.iter().cloned().collect(),
                preceding_uuid: mirror
                    .first()
                    .and_then(|row| str_field(row, "parent_uuid"))
                    .map(str::to_owned),
                candidate_ids: if mirror.iter().any(is_input) && !state.preparing.is_empty() {
                    state.preparing.clone()
                } else {
                    mirror
                        .iter()
                        .filter_map(|row| str_field(row, "request_id").map(str::to_owned))
                        .collect::<HashSet<_>>()
                        .into_iter()
                        .collect()
                },
                candidate_records: mirror
                    .iter()
                    .filter_map(|row| str_field(row, "uuid").map(str::to_owned))
                    .collect(),
            }
        };
        self.write_checkpoint(&checkpoint, cancel).await?;
        // Keep the write-ahead checkpoint until storage confirms the append or rollback.
        let outcome = self.storage.append(storage, cancel).await;
        if outcome
            .as_ref()
            .is_err_and(|err| err.kind == ErrorKind::WriteUncertain)
        {
            state.lock().unwrap().fenced = true;
            return outcome;
        }
        let finish = CancellationToken::new();
        let settled = if checkpoint.uncertain.is_empty() {
            self.storage.delete_aux(INBOX_CHECKPOINT, &finish).await
        } else {
            checkpoint.candidate_ids.clear();
            checkpoint.candidate_records.clear();
            checkpoint.preceding_uuid = None;
            self.write_checkpoint(&checkpoint, &finish).await
        };
        if let Err(err) = settled {
            tracing::error!(kind = ?err.kind, "could not clear settled inbox checkpoint");
        }
        outcome?;
        let mut state = state.lock().unwrap();
        let mut tip = None;
        let mut stream_committed = false;
        let mut input_committed = false;
        for record in mirror {
            tip = str_field(&record, "uuid").map(str::to_owned);
            match str_field(&record, "role") {
                Some("assistant" | "tool") => stream_committed = true,
                _ if is_input(&record) => input_committed = true,
                _ => {}
            }
            if str_field(&record, "type") == Some("ask_settled")
                && let Some(id) = str_field(&record, "tool_call_id")
            {
                state.asks.shift_remove(id);
            }
            state.history.insert(record);
        }
        state.tip = tip;
        state.revision = state.revision.wrapping_add(1);
        if stream_committed {
            state.clear_stream();
        }
        if input_committed {
            state.commit_preparing();
        }
        Ok(())
    }

    async fn write_checkpoint(
        &self,
        checkpoint: &InboxCheckpoint,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let data = serde_json::to_value(checkpoint)
            .map_err(|err| error(ErrorKind::Internal, err.to_string()))?;
        self.storage
            .write_aux(INBOX_CHECKPOINT, object(data), cancel)
            .await
    }
}

fn is_input(record: &Document) -> bool {
    str_field(record, "role") == Some("user")
        && !matches!(str_field(record, "sender"), Some("compaction" | "system"))
}

#[async_trait]
impl HistoryLog for ObservedLog {
    async fn records(&self, cancel: CancellationToken) -> Result<ResultStream<Document>> {
        self.storage.records(cancel).await
    }

    async fn append(&self, records: Vec<Document>, cancel: &CancellationToken) -> Result<()> {
        let _writer = self.writer.lock().await;
        self.append_locked(&*self.state()?, records, cancel).await
    }

    async fn read_aux(&self, key: &str, cancel: &CancellationToken) -> Result<Option<Document>> {
        self.storage.read_aux(key, cancel).await
    }
    async fn write_aux(&self, key: &str, data: Document, cancel: &CancellationToken) -> Result<()> {
        if self
            .state
            .upgrade()
            .is_none_or(|state| state.lock().unwrap().fenced)
        {
            return Err(error(
                ErrorKind::WriteUncertain,
                "session history requires recovery",
            ));
        }
        if key == INBOX_CHECKPOINT {
            return Err(error(ErrorKind::InvalidInput, "reserved inbox checkpoint"));
        }
        self.storage.write_aux(key, data, cancel).await
    }
    async fn delete_aux(&self, key: &str, cancel: &CancellationToken) -> Result<()> {
        if self
            .state
            .upgrade()
            .is_none_or(|state| state.lock().unwrap().fenced)
        {
            return Err(error(
                ErrorKind::WriteUncertain,
                "session history requires recovery",
            ));
        }
        if key == INBOX_CHECKPOINT {
            return Err(error(ErrorKind::InvalidInput, "reserved inbox checkpoint"));
        }
        self.storage.delete_aux(key, cancel).await
    }
    async fn seal(&self) -> Result<()> {
        self.storage.seal().await
    }
}

pub(super) fn event_record(event: &Event, parent: Option<&str>) -> Document {
    let mut record = wire_event(event);
    if event.kind == "turn_result" {
        record.shift_remove("result");
    }
    record.insert("role".into(), "event".into());
    record.insert("ts".into(), now().into());
    if let Some(parent) = parent {
        record.insert("parent_uuid".into(), parent.into());
    }
    record
}

fn wire_event(event: &Event) -> Document {
    let mut result = event.fields.clone();
    result.insert("type".into(), event.kind.clone().into());
    result.insert("request_id".into(), event.request_id.clone().into());
    result.insert(
        "created_at".into(),
        event
            .created_at
            .format("%Y-%m-%dT%H:%M:%S%.6f")
            .to_string()
            .into(),
    );
    if let Some(id) = &event.session_id {
        result.insert("session_id".into(), id.clone().into());
    }
    if let Some(id) = &event.uuid {
        result.insert("uuid".into(), id.clone().into());
    }
    result.retain(|key, value| {
        !value.is_null()
            && !matches!(
                key.as_str(),
                "target" | "role" | "parent_uuid" | "unzip_last_uuid"
            )
    });
    result
}

pub(super) fn message(record: &Document) -> Document {
    let role = str_field(record, "role").unwrap_or_default();
    let mut result = object(
        json!({"role":role,"content":str_field(record,"content").unwrap_or_default(),"uuid":record.get("uuid")}),
    );
    for key in ["ts", "tool_call_id", "media", "origin_session_id", "sender"] {
        if let Some(v) = record.get(key).filter(|v| {
            !v.is_null() && v.as_str() != Some("") && !v.as_array().is_some_and(Vec::is_empty)
        }) {
            result.insert(key.into(), v.clone());
        }
    }
    if role == "tool"
        && let Some(success) = record.get("tool_success").and_then(Value::as_bool)
    {
        result.insert("tool_success".into(), success.into());
    }
    if role == "assistant"
        && let Some(blocks) = record.get("content_blocks").and_then(Value::as_array)
    {
        let mut content = String::new();
        let mut thinking = String::new();
        let mut tools = Vec::new();
        for block in blocks {
            match block.get("type").and_then(Value::as_str) {
                Some("text") => content.push_str(block.get("text").and_then(Value::as_str).unwrap_or_default()),
                Some("thinking") if block.get("redacted").and_then(Value::as_bool) != Some(true) => thinking.push_str(block.get("thinking").and_then(Value::as_str).unwrap_or_default()),
                Some("tool_use") => tools.push(json!({"id":block.get("id"),"name":block.get("name"),"arguments":block.get("input")})),
                _ => {}
            }
        }
        result.insert("content".into(), content.into());
        if !thinking.is_empty() {
            result.insert("reasoning_content".into(), thinking.into());
        }
        if !tools.is_empty() {
            result.insert("tool_calls".into(), tools.into());
        }
    } else {
        for key in ["reasoning_content", "tool_calls"] {
            if let Some(value) = record.get(key).filter(|v| {
                !v.is_null() && v.as_str() != Some("") && !v.as_array().is_some_and(Vec::is_empty)
            }) {
                result.insert(key.into(), value.clone());
            }
        }
    }
    result
}

pub(super) fn messages(chain: &[Arc<Document>]) -> Vec<Document> {
    let mut result: Vec<Document> = Vec::new();
    let mut anchor = None::<usize>;
    for record in chain {
        match (str_field(record, "role"), str_field(record, "type")) {
            (Some("event"), Some("turn_result")) => {
                if let Some(index) = anchor.take() {
                    result[index].insert("turn_result".into(), json!({"is_error":record.get("is_error").and_then(Value::as_bool).unwrap_or(false),"duration_ms":record.get("duration_ms").and_then(Value::as_u64).unwrap_or_default()}));
                }
            }
            (Some("event"), Some("interrupted")) => anchor = None,
            (Some("event") | None, _) => {}
            (Some(role), _) => {
                if matches!(role, "user" | "assistant") {
                    anchor = Some(result.len());
                }
                result.push(message(record));
            }
        }
    }
    result
}

pub(super) fn facts(chain: &[Arc<Document>], asks: &[String]) -> Vec<Document> {
    let mut seen = HashSet::new();
    let mut result: Vec<_> = chain
        .iter()
        .rev()
        .filter_map(|record| {
            match str_field(record, "type")? {
                "ask" => {
                    let id = str_field(record, "tool_call_id")?;
                    if !asks.iter().any(|ask| ask == id) || !seen.insert(id.to_owned()) {
                        return None;
                    }
                }
                "ask_settled" => {
                    if let Some(id) = str_field(record, "tool_call_id") {
                        seen.insert(id.to_owned());
                    }
                }
                "error" | "interrupted" | "diff_content" | "compact_done" => {}
                _ => return None,
            }
            let mut wire = (**record).clone();
            wire.retain(|key, value| {
                !value.is_null()
                    && !matches!(
                        key.as_str(),
                        "ts" | "target"
                            | "role"
                            | "parent_uuid"
                            | "unzip_last_uuid"
                            | "usage_boundary_uuid"
                    )
            });
            Some(wire)
        })
        .collect();
    result.reverse();
    result
}
