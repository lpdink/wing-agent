use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::{Arc, Mutex},
};

use futures_util::StreamExt;
use serde_json::Value;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::{
    agent::compact::TailUpdate,
    boundary::{Document, ErrorKind, Result, ResultStream, storage::MediaRef},
};

use super::{error, str_field};
use crate::session::owner::{live::document_size, projection};

pub(in crate::session::owner) const HISTORY_WORKING_SET: usize = 768 * 1024 * 1024;
const MAX_TOPOLOGY_BYTES: usize = 64 * 1024 * 1024;
const MAX_PAYLOAD_BYTES: usize = 256 * 1024 * 1024;
const TAIL_ROWS: usize = 17;

pub(in crate::session::owner) struct History {
    index: Mutex<Index>,
    budget: Arc<Semaphore>,
    payload_limit: usize,
}

#[derive(Default)]
struct Index {
    by_id: HashMap<String, Node>,
    tip: Option<String>,
    rejected: HashSet<usize>,
    pins: HashMap<String, usize>,
    rows: usize,
    tail: VecDeque<Option<String>>,
    topology: Option<OwnedSemaphorePermit>,
    payload: Option<OwnedSemaphorePermit>,
    sparse: bool,
}

struct Node {
    row: usize,
    root: usize,
    readable: bool,
    parent: Option<String>,
    unzip: Option<String>,
    view: Arc<Document>,
    document: Option<Arc<Document>>,
    bytes: usize,
    replay_bytes: usize,
    last_message: Option<usize>,
    terminal: Option<Terminal>,
    terminal_parent: Option<String>,
}

struct Terminal {
    sid: String,
    request: String,
    done: bool,
    subtype: String,
    at: chrono::NaiveDateTime,
}

pub(super) struct AppendBudget {
    topology: OwnedSemaphorePermit,
    payload: OwnedSemaphorePermit,
}

pub(in crate::session::owner) struct HistoryPin {
    history: Arc<History>,
    tip: String,
}

impl Drop for HistoryPin {
    fn drop(&mut self) {
        let mut index = self.history.index.lock().unwrap();
        if let Some(count) = index.pins.get_mut(&self.tip) {
            *count -= 1;
            if *count == 0 {
                index.pins.remove(&self.tip);
            }
        }
    }
}

impl Default for History {
    fn default() -> Self {
        Self::with_limits(
            Arc::new(Semaphore::new(HISTORY_WORKING_SET)),
            MAX_PAYLOAD_BYTES,
        )
    }
}

impl History {
    pub(in crate::session::owner) fn with_limits(
        budget: Arc<Semaphore>,
        payload_limit: usize,
    ) -> Self {
        Self {
            index: Mutex::default(),
            budget,
            payload_limit,
        }
    }

    #[cfg(test)]
    pub(in crate::session::owner) async fn load(
        records: ResultStream<Document>,
    ) -> Result<(Arc<Self>, Option<String>)> {
        Self::load_bounded(records, Arc::new(Semaphore::new(HISTORY_WORKING_SET))).await
    }

    pub(in crate::session::owner) async fn load_bounded(
        mut records: ResultStream<Document>,
        budget: Arc<Semaphore>,
    ) -> Result<(Arc<Self>, Option<String>)> {
        let history = Arc::new(Self::with_limits(budget, MAX_PAYLOAD_BYTES));
        loop {
            let Some(first) = records.next().await.transpose()? else {
                break;
            };
            let mut batch = vec![first];
            while batch.len() < 8 {
                let Some(record) = records.next().await.transpose()? else {
                    break;
                };
                batch.push(record);
            }
            let index = history.clone();
            tokio::task::spawn_blocking(move || {
                batch
                    .into_iter()
                    .try_for_each(|record| index.scan_record(record))
            })
            .await
            .map_err(|err| {
                error(
                    ErrorKind::Internal,
                    format!("history indexing failed: {err}"),
                )
            })??;
        }
        let tip = history.index.lock().unwrap().tip.clone();
        Ok((history, tip))
    }

    pub(super) fn scan_record(&self, record: Document) -> Result<()> {
        let record = Arc::new(record);
        let mut index = self.index.lock().unwrap();
        let id = valid_id(&record, &index);
        let mut payload = None;
        let readable = readable(&record);
        if id.is_some() {
            let size = topology_size(&record);
            let reserved = self.reserve(&index.topology, size, MAX_TOPOLOGY_BYTES)?;
            merge(&mut index.topology, reserved);
            if readable && !index.sparse {
                match self.reserve(&index.payload, payload_size(&record), self.payload_limit) {
                    Ok(reserved) => {
                        merge(&mut index.payload, reserved);
                        payload = Some(record.clone());
                    }
                    Err(_) => {
                        index.sparse = true;
                        for node in index.by_id.values_mut() {
                            node.document = None;
                        }
                        index.payload = None;
                    }
                }
            }
        }
        index.push(&record, id, readable, payload);
        Ok(())
    }

    fn reserve(
        &self,
        held: &Option<OwnedSemaphorePermit>,
        bytes: usize,
        limit: usize,
    ) -> Result<OwnedSemaphorePermit> {
        if held
            .as_ref()
            .map_or(0, OwnedSemaphorePermit::num_permits)
            .saturating_add(bytes)
            > limit
        {
            return Err(error(
                ErrorKind::HistoryTooLarge,
                "session history exceeds its working set limit",
            ));
        }
        self.budget
            .clone()
            .try_acquire_many_owned(bytes as u32)
            .map_err(|_| error(ErrorKind::Overloaded, "session history working set is full"))
    }

    pub(super) fn reserve_append(
        &self,
        records: &[Document],
        current: Option<&str>,
    ) -> Result<AppendBudget> {
        let topology = records.iter().map(topology_size).sum::<usize>();
        let payload = records.iter().map(payload_size).sum::<usize>();
        let mut index = self.index.lock().unwrap();
        let topology = self.reserve(&index.topology, topology, MAX_TOPOLOGY_BYTES)?;
        let payload = match self.reserve(&index.payload, payload, self.payload_limit) {
            Ok(permit) => permit,
            Err(_) => {
                index.retain_chain(current);
                self.reserve(&index.payload, payload, self.payload_limit)?
            }
        };
        Ok(AppendBudget { topology, payload })
    }

    pub(super) fn commit_append(
        &self,
        records: Vec<Document>,
        reserved: AppendBudget,
    ) -> Option<String> {
        let mut index = self.index.lock().unwrap();
        merge(&mut index.topology, reserved.topology);
        merge(&mut index.payload, reserved.payload);
        let mut tip = None;
        for record in records {
            let id = valid_id(&record, &index);
            let document = Arc::new(record);
            let readable = readable(&document);
            index.push(
                &document,
                id.clone(),
                readable,
                readable.then(|| document.clone()),
            );
            if let Some(id) = id
                && index.visible(&id).is_some()
            {
                tip = Some(id);
            }
        }
        tip
    }

    pub(in crate::session::owner) fn reject_roots(&self, rejected: &[String]) {
        let mut index = self.index.lock().unwrap();
        for id in rejected {
            if let Some(root) = index.by_id.get(id).map(|node| node.row) {
                index.rejected.insert(root);
            }
        }
    }

    pub(in crate::session::owner) fn is_rejected(&self, id: &str) -> bool {
        let index = self.index.lock().unwrap();
        index
            .by_id
            .get(id)
            .is_some_and(|node| index.rejected.contains(&node.root))
    }

    pub(in crate::session::owner) fn latest_visible_tip(&self) -> Option<String> {
        let index = self.index.lock().unwrap();
        index
            .by_id
            .iter()
            .filter(|(_, node)| node.readable && !index.rejected.contains(&node.root))
            .max_by_key(|(_, node)| node.row)
            .map(|(id, _)| id.clone())
    }

    pub(in crate::session::owner) fn get(&self, id: &str) -> Option<Arc<Document>> {
        let index = self.index.lock().unwrap();
        index.visible(id)?.document.clone()
    }

    pub(in crate::session::owner) fn chain(
        &self,
        tip: Option<String>,
        across_compaction: bool,
    ) -> Vec<Arc<Document>> {
        let index = self.index.lock().unwrap();
        let mut chain = index
            .chain(tip.as_deref(), across_compaction)
            .into_iter()
            .filter_map(|node| {
                node.document
                    .clone()
                    .or_else(|| across_compaction.then(|| node.view.clone()))
            })
            .collect::<Vec<_>>();
        chain.reverse();
        chain
    }

    pub(in crate::session::owner) fn last_result(
        &self,
        sid: &str,
    ) -> Option<(String, chrono::NaiveDateTime)> {
        let index = self.index.lock().unwrap();
        index
            .by_id
            .values()
            .filter_map(|node| {
                let terminal = node
                    .terminal
                    .as_ref()
                    .filter(|terminal| terminal.sid == sid)?;
                (!index.rejected.contains(&node.root)).then_some((node.row, terminal))
            })
            .max_by_key(|(row, _)| *row)
            .map(|(_, terminal)| {
                let subtype = if terminal.done {
                    &terminal.subtype
                } else {
                    super::super::live::UNCONFIRMED_TURN
                };
                (subtype.to_owned(), terminal.at)
            })
    }

    pub(in crate::session::owner) fn pin(
        self: &Arc<Self>,
        tip: Option<&str>,
    ) -> Option<HistoryPin> {
        let tip = tip?.to_owned();
        *self
            .index
            .lock()
            .unwrap()
            .pins
            .entry(tip.clone())
            .or_default() += 1;
        Some(HistoryPin {
            history: self.clone(),
            tip,
        })
    }

    pub(in crate::session::owner) fn replay_bytes(&self, tip: Option<&str>) -> usize {
        let index = self.index.lock().unwrap();
        tip.and_then(|id| index.visible(id))
            .map_or(0, |node| node.replay_bytes)
    }

    pub(in crate::session::owner) fn resolve_tip(
        &self,
        tip: Option<&str>,
        model_tip: Option<&str>,
    ) -> Option<String> {
        let index = self.index.lock().unwrap();
        match model_tip.and_then(|id| index.visible(id)) {
            None => tip.map(str::to_owned),
            Some(model) => {
                let latest = tip
                    .and_then(|tip| index.visible(tip))
                    .and_then(|node| node.last_message);
                if latest == Some(model.row) {
                    tip.map(str::to_owned)
                } else {
                    model_tip.map(str::to_owned)
                }
            }
        }
    }

    pub(in crate::session::owner) fn needs_payloads(&self, tip: Option<&str>) -> bool {
        let index = self.index.lock().unwrap();
        index.sparse
            && index
                .chain(tip, false)
                .iter()
                .any(|node| node.document.is_none())
    }

    pub(in crate::session::owner) async fn restore_payloads(
        &self,
        tip: Option<&str>,
        mut records: ResultStream<Document>,
    ) -> Result<()> {
        let (mut need, bytes, total_rows, reservation) = {
            let index = self.index.lock().unwrap();
            let need = index
                .chain(tip, false)
                .into_iter()
                .filter(|node| node.document.is_none())
                .map(|node| {
                    (
                        node.row,
                        str_field(&node.view, "uuid").unwrap().to_owned(),
                        node.bytes,
                    )
                })
                .collect::<Vec<_>>();
            let bytes = need.iter().map(|(_, _, bytes)| bytes).sum::<usize>();
            let reservation = self.reserve(&index.payload, bytes, self.payload_limit)?;
            (need, bytes, index.rows, reservation)
        };
        let mut restored = Vec::new();
        let mut row = 0;
        let mut read_bytes = 0;
        while let Some((wanted, id, size)) = need.last() {
            let record = records
                .next()
                .await
                .transpose()?
                .ok_or_else(history_changed)?;
            row += 1;
            if row != *wanted {
                continue;
            }
            if str_field(&record, "uuid") != Some(id) || payload_size(&record) != *size {
                return Err(history_changed());
            }
            read_bytes += size;
            restored.push((need.pop().unwrap().1, Arc::new(record)));
        }
        let mut index = self.index.lock().unwrap();
        if index.rows != total_rows || read_bytes != bytes {
            return Err(history_changed());
        }
        for (id, record) in restored {
            index.by_id.get_mut(&id).unwrap().document = Some(record);
        }
        merge(&mut index.payload, reservation);
        Ok(())
    }

    pub(in crate::session::owner) fn fork_visibility(
        &self,
        limit: usize,
    ) -> Result<Vec<Option<bool>>> {
        let index = self.index.lock().unwrap();
        if index.rows > limit {
            return Err(error(
                ErrorKind::HistoryTooLarge,
                "fork source topology exceeds its row budget",
            ));
        }
        let mut rows = vec![None; index.rows];
        for node in index.by_id.values() {
            rows[node.row - 1] = if index.rejected.contains(&node.root) {
                Some(false)
            } else {
                node.readable.then_some(true)
            };
        }
        Ok(rows)
    }

    pub(super) fn visibility_at(&self, row: usize, id: &str) -> Option<bool> {
        let index = self.index.lock().unwrap();
        let node = index.by_id.get(id).filter(|node| node.row == row)?;
        if index.rejected.contains(&node.root) {
            Some(false)
        } else {
            node.readable.then_some(true)
        }
    }

    #[cfg(test)]
    pub(super) fn reserve_fork(
        &self,
        held: &Option<OwnedSemaphorePermit>,
        record: &Document,
    ) -> Result<OwnedSemaphorePermit> {
        const MAX_FORK_BYTES: usize = 128 * 1024 * 1024;
        self.reserve(held, payload_size(record).saturating_mul(2), MAX_FORK_BYTES)
    }

    pub(in crate::session::owner) fn confirmed_tail(
        &self,
        rows: usize,
        tip: Option<&str>,
        current: Option<&str>,
    ) -> TailUpdate {
        let index = self.index.lock().unwrap();
        if rows == index.rows {
            return if tip == current {
                TailUpdate::Events(Vec::new())
            } else {
                TailUpdate::Reopen
            };
        }
        let start = index.rows - index.tail.len();
        if rows > index.rows || (rows == 0 && start != 0) || (rows != 0 && rows <= start) {
            return TailUpdate::Reopen;
        }
        let offset = rows - start;
        if offset.checked_sub(1).and_then(|i| index.tail[i].as_deref()) != tip {
            return TailUpdate::Reopen;
        }
        let mut previous = tip;
        let mut events = Vec::new();
        for id in index.tail.iter().skip(offset) {
            let Some(row) = id
                .as_deref()
                .and_then(|id| index.visible(id))
                .and_then(|node| node.document.as_ref())
            else {
                return TailUpdate::Reopen;
            };
            if str_field(row, "parent_uuid") != previous
                || str_field(row, "role") != Some("event")
                || !matches!(
                    str_field(row, "type"),
                    Some("done" | "error" | "interrupted" | "compact_done" | "turn_result")
                )
            {
                return TailUpdate::Reopen;
            }
            previous = id.as_deref();
            events.push((**row).clone());
        }
        if previous == current {
            TailUpdate::Events(events)
        } else {
            TailUpdate::Reopen
        }
    }
}

impl Index {
    fn push(
        &mut self,
        record: &Document,
        id: Option<String>,
        readable: bool,
        document: Option<Arc<Document>>,
    ) {
        self.rows += 1;
        if self.tail.len() == TAIL_ROWS {
            self.tail.pop_front();
        }
        self.tail.push_back(id.clone().filter(|_| readable));
        let Some(id) = id else {
            return;
        };
        let parent = str_field(record, "parent_uuid").map(str::to_owned);
        let unzip = str_field(record, "unzip_last_uuid").map(str::to_owned);
        let ancestor = parent.as_deref().and_then(|id| self.by_id.get(id));
        let last_message = if readable && str_field(record, "role") != Some("event") {
            Some(self.rows)
        } else {
            ancestor
                .filter(|node| node.readable)
                .and_then(|node| node.last_message)
        };
        let bytes = payload_size(record);
        let replay_bytes = ancestor
            .map_or(0, |node| node.replay_bytes)
            .saturating_add(bytes.saturating_mul(2));
        let mut view = Document::new();
        view.insert("uuid".into(), id.clone().into());
        if let Some(role) = record.get("role") {
            view.insert("role".into(), role.clone());
        }
        if str_field(record, "role") == Some("user")
            && let Some(content) = str_field(record, "content")
        {
            view.insert(
                "content".into(),
                content.chars().take(100).collect::<String>().into(),
            );
        }
        let event = (readable && str_field(record, "role") == Some("event"))
            .then(|| str_field(record, "type"))
            .flatten();
        let terminal = (|| {
            if event != Some("turn_result") {
                return None;
            }
            Some(Terminal {
                sid: str_field(record, "session_id")?.to_owned(),
                request: str_field(record, "request_id")?.to_owned(),
                done: false,
                subtype: str_field(record, "subtype")?.to_owned(),
                at: str_field(record, "created_at")?.parse().ok()?,
            })
        })();
        let terminal_parent = ancestor.and_then(|node| {
            node.terminal
                .as_ref()
                .and(parent.as_ref())
                .or(node.terminal_parent.as_ref())
        });
        let terminal_parent = terminal_parent.filter(|id| {
            self.by_id
                .get(*id)
                .and_then(|node| node.terminal.as_ref())
                .is_some_and(|terminal| {
                    str_field(record, "session_id") == Some(terminal.sid.as_str())
                        && str_field(record, "request_id") == Some(terminal.request.as_str())
                })
        });
        let root = ancestor.map_or(self.rows, |node| node.root);
        let terminal_parent = match (event, terminal_parent.cloned()) {
            (Some("done"), Some(result)) => {
                self.by_id
                    .get_mut(&result)
                    .unwrap()
                    .terminal
                    .as_mut()
                    .unwrap()
                    .done = true;
                None
            }
            (Some("error"), parent) => parent,
            _ => None,
        };
        if readable {
            self.tip = Some(id.clone());
        }
        self.by_id.insert(
            id,
            Node {
                row: self.rows,
                root,
                readable,
                parent,
                unzip,
                view: Arc::new(view),
                document,
                bytes,
                replay_bytes,
                last_message,
                terminal,
                terminal_parent,
            },
        );
    }

    fn visible(&self, id: &str) -> Option<&Node> {
        self.by_id
            .get(id)
            .filter(|node| node.readable && !self.rejected.contains(&node.root))
    }

    fn chain<'a>(&'a self, tip: Option<&'a str>, across: bool) -> Vec<&'a Node> {
        let mut chain = Vec::new();
        let mut cursor = tip;
        let mut last = self.rows.saturating_add(1);
        while let Some(node) = cursor
            .and_then(|id| self.visible(id))
            .filter(|node| node.row < last)
        {
            chain.push(node);
            last = node.row;
            cursor = node
                .unzip
                .as_deref()
                .filter(|_| across)
                .or(node.parent.as_deref());
        }
        chain
    }

    fn retain_chain(&mut self, tip: Option<&str>) {
        let active = tip
            .into_iter()
            .chain(self.pins.keys().map(String::as_str))
            .flat_map(|tip| self.chain(Some(tip), false))
            .map(|node| node.row)
            .collect::<HashSet<_>>();
        let freed = self
            .by_id
            .values_mut()
            .filter(|node| !active.contains(&node.row))
            .filter_map(|node| node.document.take().map(|_| node.bytes))
            .sum::<usize>();
        if let Some(permit) = &mut self.payload {
            drop(permit.split(freed));
        }
        self.sparse = true;
    }
}

pub(super) fn merge(total: &mut Option<OwnedSemaphorePermit>, reserve: OwnedSemaphorePermit) {
    if let Some(total) = total {
        total.merge(reserve);
    } else {
        *total = Some(reserve);
    }
}

fn history_changed() -> crate::boundary::GatewayError {
    error(
        ErrorKind::HistoryChanged,
        "session history changed while reading its active records",
    )
}

fn payload_size(record: &Document) -> usize {
    fn heap(value: &Value) -> usize {
        match value {
            Value::Object(fields) => object_heap(fields),
            Value::Array(items) => items.iter().map(|item| 32 + heap(item)).sum(),
            Value::String(text) => text.capacity(),
            _ => 0,
        }
    }
    fn object_heap(fields: &Document) -> usize {
        fields
            .iter()
            .map(|(key, value)| 80 + key.capacity() + heap(value))
            .sum()
    }
    document_size(record)
        .max(object_heap(record))
        .saturating_add(256)
}

fn topology_size(record: &Document) -> usize {
    [
        "uuid",
        "parent_uuid",
        "unzip_last_uuid",
        "session_id",
        "request_id",
        "subtype",
    ]
    .into_iter()
    .filter_map(|key| str_field(record, key))
    .map(str::len)
    .sum::<usize>()
        * 3
        + 512
        + str_field(record, "content").map_or(0, |text| text.len().min(400))
}

fn valid_id(record: &Document, index: &Index) -> Option<String> {
    let id = str_field(record, "uuid").filter(|id| !id.is_empty())?;
    if index.by_id.contains_key(id)
        || ["parent_uuid", "unzip_last_uuid"].iter().any(|key| {
            record
                .get(*key)
                .is_some_and(|v| !v.is_null() && !v.is_string())
        })
    {
        return None;
    }
    Some(id.to_owned())
}

fn readable(record: &Document) -> bool {
    match str_field(record, "role") {
        Some("event") => {
            let Some(kind) = str_field(record, "type") else {
                return false;
            };
            projection::validate_kinds(Some(&[kind.to_owned()].into())).is_ok()
                && event_fields(record, kind)
                && record.get("request_id").is_none_or(Value::is_string)
                && record
                    .get("session_id")
                    .is_none_or(|value| value.is_null() || value.is_string())
        }
        Some("assistant") => {
            !["content", "reasoning_content", "tool_calls"]
                .iter()
                .any(|key| record.contains_key(*key))
                && record.get("content_blocks").is_none_or(|value| {
                    value.is_null()
                        || value.as_array().is_some_and(|blocks| {
                            blocks.iter().all(|block| {
                                match block.get("type").and_then(Value::as_str) {
                                    Some("text") => block.get("text").is_some_and(Value::is_string),
                                    Some("thinking") => {
                                        block.get("thinking").is_none_or(Value::is_string)
                                            && block
                                                .get("signature")
                                                .is_none_or(|v| v.is_null() || v.is_string())
                                            && block.get("redacted").is_none_or(Value::is_boolean)
                                    }
                                    Some("tool_use") => {
                                        ["id", "name"]
                                            .into_iter()
                                            .all(|key| block.get(key).is_some_and(Value::is_string))
                                            && block.get("input").is_none_or(Value::is_object)
                                    }
                                    _ => false,
                                }
                            })
                        })
                })
        }
        Some("user" | "tool" | "system") => {
            record.get("content_blocks").is_none_or(Value::is_null)
                && record.get("media").is_none_or(|value| {
                    value.is_null()
                        || serde::Deserialize::deserialize(value).is_ok_and(|_: Vec<MediaRef>| true)
                })
        }
        _ => false,
    }
}

fn event_fields(record: &Document, kind: &str) -> bool {
    let typed = |field, valid: fn(&Value) -> bool| record.get(field).is_none_or(valid);
    if !record.get("created_at").is_none_or(|value| {
        value.is_number()
            || value.as_str().is_some_and(|text| {
                text.parse::<chrono::NaiveDateTime>().is_ok()
                    || chrono::DateTime::parse_from_rfc3339(text).is_ok()
                    || chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f").is_ok()
            })
    }) {
        return false;
    }
    match kind {
        "interrupted" => record
            .get("dropped_request_ids")
            .and_then(Value::as_array)
            .is_some_and(|ids| ids.iter().all(Value::is_string)),
        "compact_done" => ["original_tokens", "compressed_tokens"]
            .into_iter()
            .all(|key| record.get(key).is_some_and(Value::is_number)),
        "turn_result" => {
            typed("subtype", Value::is_string)
                && typed("is_error", Value::is_boolean)
                && typed("errors", |errors| {
                    errors
                        .as_array()
                        .is_some_and(|errors| errors.iter().all(Value::is_string))
                })
        }
        "error" => typed("message", Value::is_string) && typed("status_code", Value::is_number),
        "ask" | "ask_settled" => record
            .get("questions")
            .and_then(Value::as_array)
            .is_some_and(|questions| questions.iter().all(Value::is_object)),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn row(id: &str, parent: Option<&str>, body: &str) -> Document {
        json!({"uuid":id,"role":"user","parent_uuid":parent,"content":body})
            .as_object()
            .unwrap()
            .clone()
    }

    #[tokio::test]
    async fn large_physical_history_retains_small_active_chain_and_reloads_legal_old_nodes() {
        let budget = Arc::new(Semaphore::new(32_768));
        let history = Arc::new(History::with_limits(budget.clone(), 2_600));
        let mut active = row("active", None, "small active branch");
        active.insert("unzip_last_uuid".into(), "old-tail".into());
        let rows = vec![
            row("old", None, &"旧".repeat(320)),
            row("old-tail", Some("old"), &"x".repeat(512)),
            active,
            row("tip", Some("active"), "new user"),
        ];
        for row in &rows {
            history.scan_record(row.clone()).unwrap();
        }
        assert!(history.needs_payloads(Some("tip")));
        assert!(history.get("old").is_none());
        let stream =
            |rows: Vec<Document>| Box::pin(futures_util::stream::iter(rows.into_iter().map(Ok)));
        history
            .restore_payloads(Some("tip"), stream(rows.clone()))
            .await
            .unwrap();
        assert_eq!(
            history
                .chain(Some("tip".into()), false)
                .iter()
                .map(|row| str_field(row, "uuid").unwrap())
                .collect::<Vec<_>>(),
            ["active", "tip"]
        );
        let branch = history.chain(Some("tip".into()), true);
        assert_eq!(
            branch
                .iter()
                .map(|row| str_field(row, "uuid").unwrap())
                .collect::<Vec<_>>(),
            ["old", "old-tail", "active", "tip"]
        );
        assert_eq!(
            str_field(&branch[0], "content").unwrap().chars().count(),
            100
        );
        let pin = history.pin(Some("tip")).unwrap();
        assert_eq!(
            history
                .restore_payloads(Some("old-tail"), stream(rows.clone()))
                .await
                .unwrap_err()
                .kind,
            ErrorKind::HistoryTooLarge
        );
        let append = vec![row("next", None, &"q".repeat(560))];
        let reserved = history.reserve_append(&append, None).unwrap();
        assert_eq!(
            history.commit_append(append, reserved).as_deref(),
            Some("next")
        );
        assert_eq!(history.chain(Some("tip".into()), false).len(), 2);
        drop(pin);
        let append = vec![row("later", None, &"q".repeat(800))];
        let reserved = history.reserve_append(&append, None).unwrap();
        assert_eq!(
            history.commit_append(append, reserved).as_deref(),
            Some("later")
        );
        assert!(history.get("tip").is_none());
        assert_eq!(history.visibility_at(1, "old"), Some(true));
        drop(history);
        assert_eq!(budget.available_permits(), 32_768);
    }

    #[tokio::test]
    async fn reread_rejects_a_changed_row_and_keeps_the_authoritative_view() {
        let history = History::with_limits(Arc::new(Semaphore::new(16_384)), 950);
        let rows = vec![
            row("old", None, &"q".repeat(768)),
            row("tip", None, "confirmed"),
        ];
        for row in &rows {
            history.scan_record(row.clone()).unwrap();
        }
        let changed = vec![rows[0].clone(), row("foreign", None, "confirmed")];
        let stream =
            |rows: Vec<Document>| Box::pin(futures_util::stream::iter(rows.into_iter().map(Ok)));
        assert_eq!(
            history
                .restore_payloads(Some("tip"), stream(changed))
                .await
                .unwrap_err()
                .kind,
            ErrorKind::HistoryChanged
        );
        assert!(history.get("tip").is_none());
        assert_eq!(history.visibility_at(2, "tip"), Some(true));
        history
            .restore_payloads(Some("tip"), stream(rows))
            .await
            .unwrap();
        assert_eq!(history.get("tip").unwrap()["content"], "confirmed");
    }

    #[test]
    fn aggregate_budget_refuses_another_owner_and_releases_on_drop() {
        let budget = Arc::new(Semaphore::new(2_600));
        let first = History::with_limits(budget.clone(), 1_500);
        let next = History::with_limits(budget.clone(), 1_500);
        first
            .scan_record(row("resident", None, &"q".repeat(850)))
            .unwrap();
        assert_eq!(
            next.scan_record(row("other", None, "text"))
                .unwrap_err()
                .kind,
            ErrorKind::Overloaded
        );
        drop(first);
        next.scan_record(row("other", None, "text")).unwrap();
        assert_eq!(next.get("other").unwrap()["content"], "text");
    }
}

#[cfg(test)]
#[test]
fn session_completion_requires_its_own_done_even_when_request_ids_repeat() {
    let history = History::default();
    let terminal = |id, parent, sid, request, kind, at| {
        crate::session::owner::metadata::object(serde_json::json!({
            "uuid":id, "parent_uuid":parent, "session_id":sid, "request_id":request,
            "role":"event", "type":kind, "subtype":"success", "created_at":at,
        }))
    };
    let at = "2026-12-24T01:00:00";
    let later = "2026-12-24T02:00:00";
    for row in [
        terminal("older", None, "source", "rid", "turn_result", at),
        terminal("other-done", Some("older"), "other", "rid", "done", at),
        terminal(
            "same-rid-different-parent",
            Some("other-done"),
            "source",
            "rid",
            "done",
            at,
        ),
        terminal(
            "newer",
            Some("older"),
            "source",
            "rid",
            "turn_result",
            later,
        ),
        terminal("older-done", Some("older"), "source", "rid", "done", at),
    ] {
        history.scan_record(row).unwrap();
    }
    assert_eq!(
        history.last_result("source").unwrap(),
        ("error_during_execution".into(), later.parse().unwrap())
    );
    history
        .scan_record(terminal(
            "notice",
            Some("newer"),
            "source",
            "rid",
            "error",
            later,
        ))
        .unwrap();
    history
        .scan_record(terminal(
            "newer-done",
            Some("notice"),
            "source",
            "rid",
            "done",
            later,
        ))
        .unwrap();
    assert_eq!(
        history.last_result("source").unwrap(),
        ("success".into(), later.parse().unwrap())
    );
}
