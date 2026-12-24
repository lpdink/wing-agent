use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex},
};

use futures_util::StreamExt;
use serde_json::Value;

use crate::provider::token_count::valid_receipt;
use crate::{
    agent::compact::TailUpdate,
    boundary::{CancellationToken, Document, ErrorKind, Result, ResultStream, storage::MediaRef},
};

use super::{error, str_field};
use crate::session::owner::{live::document_size, projection};

const TAIL_ROWS: usize = 17;

#[derive(Default)]
pub(in crate::session::owner) struct History {
    index: Mutex<Index>,
}

#[derive(Default)]
struct Index {
    by_id: HashMap<String, Node>,
    tip: Option<String>,
    rejected: HashMap<usize, usize>,
    rows: usize,
    tail: VecDeque<Option<String>>,
}

#[derive(Clone, Copy)]
pub(in crate::session::owner) struct HistoryCut {
    rows: usize,
    rejected: usize,
}

struct Node {
    row: usize,
    root: usize,
    readable: bool,
    parent: Option<String>,
    unzip: Option<String>,
    document: Option<Arc<Document>>,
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

pub(super) struct PreparedRow {
    document: Arc<Document>,
    readable: bool,
    replay_bytes: usize,
}

impl PreparedRow {
    pub(super) fn document(&self) -> &Document {
        &self.document
    }

    pub(super) fn new(record: Document) -> Self {
        let readable = readable(&record);
        let replay_bytes = payload_size(&record).saturating_mul(2);
        Self {
            document: Arc::new(record),
            readable,
            replay_bytes,
        }
    }
}

impl History {
    pub(in crate::session::owner) async fn load(
        mut records: ResultStream<Document>,
        cancel: &CancellationToken,
    ) -> Result<(Arc<Self>, Option<String>)> {
        let history = Arc::new(Self::default());
        loop {
            let mut batch = Vec::with_capacity(8);
            for _ in 0..8 {
                let next = tokio::select! {
                    biased;
                    () = cancel.cancelled() => return Err(error(ErrorKind::Cancelled, "history loading cancelled")),
                    next = records.next() => next.transpose()?,
                };
                let Some(record) = next else { break };
                batch.push(record);
            }
            if batch.is_empty() {
                break;
            }
            let index = history.clone();
            tokio::task::spawn_blocking(move || {
                batch
                    .into_iter()
                    .for_each(|record| index.add_record(PreparedRow::new(record)))
            })
            .await
            .map_err(|err| {
                error(
                    ErrorKind::Internal,
                    format!("history indexing failed: {err}"),
                )
            })?;
        }
        let tip = history.index.lock().unwrap().tip.clone();
        Ok((history, tip))
    }

    #[cfg(test)]
    pub(super) fn scan_record(&self, record: Document) {
        self.add_record(PreparedRow::new(record));
    }

    fn add_record(&self, row: PreparedRow) {
        self.index.lock().unwrap().push(row);
    }

    pub(super) fn commit_append(&self, records: Vec<PreparedRow>) -> Option<String> {
        let mut index = self.index.lock().unwrap();
        let mut tip = None;
        for row in records {
            if let Some(id) = index.push(row)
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
                let next = index.rejected.len() + 1;
                index.rejected.entry(root).or_insert(next);
            }
        }
    }

    pub(in crate::session::owner) fn is_rejected(&self, id: &str) -> bool {
        let index = self.index.lock().unwrap();
        index
            .by_id
            .get(id)
            .is_some_and(|node| index.rejected.contains_key(&node.root))
    }

    pub(in crate::session::owner) fn latest_visible_tip(&self) -> Option<String> {
        let index = self.index.lock().unwrap();
        index
            .by_id
            .iter()
            .filter(|(_, node)| node.readable && !index.rejected.contains_key(&node.root))
            .max_by_key(|(_, node)| node.row)
            .map(|(id, _)| id.clone())
    }

    pub(in crate::session::owner) fn get(&self, id: &str) -> Option<Arc<Document>> {
        let index = self.index.lock().unwrap();
        index.visible(id)?.document.clone()
    }

    pub(in crate::session::owner) fn cut(&self) -> HistoryCut {
        self.index.lock().unwrap().cut()
    }

    pub(in crate::session::owner) fn get_at(
        &self,
        id: &str,
        cut: HistoryCut,
    ) -> Option<Arc<Document>> {
        self.index
            .lock()
            .unwrap()
            .visible_at(id, cut)?
            .document
            .clone()
    }

    pub(in crate::session::owner) fn chain(
        &self,
        tip: Option<String>,
        across_compaction: bool,
    ) -> Vec<Arc<Document>> {
        let index = self.index.lock().unwrap();
        index.chain(tip.as_deref(), across_compaction, index.cut())
    }

    pub(in crate::session::owner) fn chain_at(
        &self,
        tip: Option<&str>,
        across_compaction: bool,
        cut: HistoryCut,
    ) -> Vec<Arc<Document>> {
        self.index
            .lock()
            .unwrap()
            .chain(tip, across_compaction, cut)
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
                (!index.rejected.contains_key(&node.root)).then_some((node.row, terminal))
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

    pub(in crate::session::owner) fn fork_visibility(&self) -> Vec<Option<bool>> {
        let index = self.index.lock().unwrap();
        let mut rows = vec![None; index.rows];
        for node in index.by_id.values() {
            rows[node.row - 1] = if index.rejected.contains_key(&node.root) {
                Some(false)
            } else {
                node.readable.then_some(true)
            };
        }
        rows
    }

    pub(super) fn visibility_at(&self, row: usize, id: &str) -> Option<bool> {
        let index = self.index.lock().unwrap();
        let node = index.by_id.get(id).filter(|node| node.row == row)?;
        if index.rejected.contains_key(&node.root) {
            Some(false)
        } else {
            node.readable.then_some(true)
        }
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
    fn push(&mut self, row: PreparedRow) -> Option<String> {
        let PreparedRow {
            document,
            readable,
            replay_bytes,
        } = row;
        let record = document.as_ref();
        let id = valid_id(record, self);
        self.rows += 1;
        if self.tail.len() == TAIL_ROWS {
            self.tail.pop_front();
        }
        self.tail.push_back(id.clone().filter(|_| readable));
        let id = id?;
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
        let replay_bytes = ancestor
            .map_or(0, |node| node.replay_bytes)
            .saturating_add(replay_bytes);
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
            id.clone(),
            Node {
                row: self.rows,
                root,
                readable,
                parent,
                unzip,
                document: readable.then_some(document),
                replay_bytes,
                last_message,
                terminal,
                terminal_parent,
            },
        );
        Some(id)
    }

    fn cut(&self) -> HistoryCut {
        HistoryCut {
            rows: self.rows,
            rejected: self.rejected.len(),
        }
    }

    fn visible(&self, id: &str) -> Option<&Node> {
        self.visible_at(id, self.cut())
    }

    fn visible_at(&self, id: &str, cut: HistoryCut) -> Option<&Node> {
        self.by_id.get(id).filter(|node| {
            node.readable
                && node.row <= cut.rows
                && self
                    .rejected
                    .get(&node.root)
                    .is_none_or(|at| *at > cut.rejected)
        })
    }

    fn chain(&self, tip: Option<&str>, across: bool, cut: HistoryCut) -> Vec<Arc<Document>> {
        let mut chain = Vec::new();
        let mut cursor = tip;
        let mut last = cut.rows.saturating_add(1);
        while let Some(node) = cursor
            .and_then(|id| self.visible_at(id, cut))
            .filter(|node| node.row < last)
        {
            if let Some(document) = &node.document {
                chain.push(document.clone());
            }
            last = node.row;
            cursor = node
                .unzip
                .as_deref()
                .filter(|_| across)
                .or(node.parent.as_deref());
        }
        chain.reverse();
        chain
    }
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
        "compact_done" => valid_receipt(record),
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
        history.scan_record(row);
    }
    assert_eq!(
        history.last_result("source").unwrap(),
        ("error_during_execution".into(), later.parse().unwrap())
    );
    history.scan_record(terminal(
        "notice",
        Some("newer"),
        "source",
        "rid",
        "error",
        later,
    ));
    history.scan_record(terminal(
        "newer-done",
        Some("notice"),
        "source",
        "rid",
        "done",
        later,
    ));
    assert_eq!(
        history.last_result("source").unwrap(),
        ("success".into(), later.parse().unwrap())
    );
}
