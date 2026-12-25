use crate::boundary::storage::{CompactionApplyGuard, HistoryRecord};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::Arc,
};

use futures_util::StreamExt;
use serde_json::{Value, json};

use crate::boundary::{
    CancellationToken, Document, ErrorKind, Result, ResultStream, storage::HistoryLog,
};

use super::{canonical_record, error, fork_readable, history, missing, put, str_field};

const COPY_BATCH_BYTES: usize = 4 * 1024 * 1024;
const COPY_BATCH_ROWS: usize = 512;

pub(super) struct ForkSource {
    rows: Vec<SourceRow>,
    target: Option<(usize, String)>,
}

#[cfg(test)]
impl ForkSource {
    pub(super) fn row_count(&self) -> usize {
        self.rows.len()
    }
}

#[derive(Default)]
struct SourceRow {
    id: Option<String>,
    parent: Option<String>,
    compact_boundary: Option<Option<String>>,
    readable: bool,
    rejected: bool,
    current_fork_skipped: bool,
}

pub(super) struct ForkPlan {
    selected: Vec<SourceRow>,
    ids: HashMap<String, String>,
    head: Option<String>,
    pub(super) draft: Option<String>,
}

fn retained_bytes(record: &Document, cancel: &CancellationToken) -> Result<usize> {
    fn document_bytes(fields: &Document) -> usize {
        fields.keys().fold(size_of::<Document>(), |total, key| {
            total
                .saturating_add(size_of::<String>())
                .saturating_add(key.len())
        })
    }
    let mut bytes = document_bytes(record);
    let mut stack: Vec<Box<dyn Iterator<Item = &Value>>> = vec![Box::new(record.values())];
    while let Some(values) = stack.last_mut() {
        super::check_cancel(cancel)?;
        let Some(value) = values.next() else {
            stack.pop();
            continue;
        };
        bytes = bytes.saturating_add(size_of::<Value>());
        match value {
            Value::String(value) => bytes = bytes.saturating_add(value.len()),
            Value::Array(items) => stack.push(Box::new(items.iter())),
            Value::Object(fields) => {
                bytes = bytes.saturating_add(document_bytes(fields));
                stack.push(Box::new(fields.values()));
            }
            _ => {}
        }
    }
    Ok(bytes)
}

pub(super) fn readable_record(record: &Document, bad_calls: &mut HashSet<String>) -> bool {
    let role = str_field(record, "role");
    let readable = fork_readable(record)
        && (role != Some("tool")
            || str_field(record, "tool_call_id").is_none_or(|id| !bad_calls.contains(id)));
    if !readable && role == Some("assistant") {
        bad_calls.extend(
            record
                .get("tool_calls")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|call| call.get("id")?.as_str().map(str::to_owned)),
        );
    }
    if !readable {
        tracing::warn!(role=?role, uuid=?str_field(record, "uuid"), "unreadable history record skipped during fork");
    }
    readable
}

pub(super) async fn index_source(
    stream: ResultStream<HistoryRecord>,
    target: &str,
    visibility: Option<(Arc<history::History>, history::HistoryCut, bool)>,
    cancel: &CancellationToken,
) -> Result<ForkSource> {
    let runtime = tokio::runtime::Handle::current();
    let target = target.to_owned();
    super::projection::run(cancel, move |token| {
        runtime.block_on(index(stream, &target, visibility, token))
    })
    .await
}

async fn next_record(
    stream: &mut ResultStream<HistoryRecord>,
    cancel: &CancellationToken,
) -> Result<Option<HistoryRecord>> {
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(error(ErrorKind::Cancelled, "fork history reading cancelled")),
        record = stream.next() => record.transpose(),
    }
}

async fn index(
    mut stream: ResultStream<HistoryRecord>,
    target: &str,
    visibility: Option<(Arc<history::History>, history::HistoryCut, bool)>,
    cancel: &CancellationToken,
) -> Result<ForkSource> {
    let mut rows = Vec::new();
    let mut target_row = None;
    let mut bad_calls = HashSet::new();
    while let Some(row) = next_record(&mut stream, cancel).await? {
        let id = str_field(&row, "uuid");
        let current_fork_skipped = target == "current"
            && visibility.as_ref().is_some_and(|(_, _, file)| *file)
            && !crate::storage::current_fork_readable(&row);
        let readable = !current_fork_skipped && readable_record(&row, &mut bad_calls);
        let visible = if let Some((history, cut, _)) = &visibility {
            if rows.len() == cut.rows {
                return Err(error(
                    ErrorKind::HistoryChanged,
                    "fork source moved beyond the confirmed history cut",
                ));
            }
            id.and_then(|id| history.visibility_at(*cut, rows.len() + 1, id))
        } else {
            Some(true)
        };
        let readable = readable && visible == Some(true);
        if target != "current" && target_row.is_none() && id == Some(target) {
            if visible == Some(false) || str_field(&row, "role") == Some("event") {
                return Err(missing());
            }
            let draft = if readable {
                #[cfg(test)]
                {
                    let gate = visibility
                        .as_ref()
                        .and_then(|(history, _, _)| history.fork_draft_gate.lock().unwrap().take());
                    if let Some(gate) = gate {
                        gate.wait();
                    }
                }
                super::check_cancel(cancel)?;
                match history::message(&row).shift_remove("content") {
                    Some(Value::String(content)) => content,
                    _ => String::new(),
                }
            } else {
                String::new()
            };
            target_row = Some((rows.len(), draft));
        }
        let parent = str_field(&row, "parent_uuid");
        let boundary = (readable
            && parent.is_none()
            && str_field(&row, "sender") == Some("compaction")
            && id.is_some_and(|id| {
                uuid::Uuid::parse_str(id).is_ok_and(|id| id.get_version_num() == 5)
            }))
        .then(|| str_field(&row, "usage_boundary_uuid"));
        rows.push(SourceRow {
            id: id.map(str::to_owned),
            parent: parent.map(str::to_owned),
            compact_boundary: boundary.map(|boundary| boundary.map(str::to_owned)),
            readable,
            rejected: visible == Some(false),
            current_fork_skipped,
        });
    }
    if visibility.is_some_and(|(_, cut, _)| rows.len() != cut.rows) {
        return Err(error(
            ErrorKind::HistoryChanged,
            "fork source ended before the confirmed history cut",
        ));
    }
    Ok(ForkSource {
        rows,
        target: target_row,
    })
}

fn rejected_compaction(
    rows: &[SourceRow],
    guard: Option<CompactionApplyGuard<'_>>,
    rejected_roots: &HashSet<String>,
) -> HashSet<String> {
    let index: HashMap<_, _> = rows
        .iter()
        .enumerate()
        .filter(|(_, row)| row.readable)
        .filter_map(|(offset, row)| Some((row.id.as_deref()?, (offset, row))))
        .collect();
    let explicit = guard.map(|guard| (guard.candidate, guard.final_row));
    let mut rejected = rejected_roots.clone();
    rejected.extend(
        rows.iter()
            .filter(|row| row.rejected && !row.current_fork_skipped)
            .filter_map(|row| row.id.clone()),
    );
    for (&uuid, &(_, row)) in &index {
        let Some(boundary) = &row.compact_boundary else {
            continue;
        };
        let complete = match explicit.filter(|(root, _)| *root == uuid) {
            Some((root, final_uuid)) => {
                let mut current = final_uuid.and_then(|id| index.get(id));
                while let Some((offset, leaf)) = current {
                    if leaf.id.as_deref() == Some(root) {
                        break;
                    }
                    current = leaf
                        .parent
                        .as_deref()
                        .and_then(|parent| index.get(parent))
                        .filter(|(parent, _)| parent < offset);
                }
                current.is_some()
            }
            None => boundary
                .as_deref()
                .is_some_and(|boundary| index.contains_key(boundary)),
        };
        if !complete {
            rejected.insert(uuid.to_owned());
        }
    }
    let mut children = HashMap::<&str, Vec<&str>>::new();
    for row in rows {
        if !row.current_fork_skipped
            && let (Some(id), Some(parent)) = (row.id.as_deref(), row.parent.as_deref())
        {
            children.entry(parent).or_default().push(id);
        }
    }
    let mut pending: VecDeque<_> = rejected.iter().cloned().collect();
    while let Some(parent) = pending.pop_front() {
        for &child in children.get(parent.as_str()).into_iter().flatten() {
            if rejected.insert(child.to_owned()) {
                pending.push_back(child.to_owned());
            }
        }
    }
    rejected
}

pub(super) fn plan(
    mut source: ForkSource,
    tip: Option<&str>,
    target: &str,
    guard: Option<&crate::boundary::json::OwnedDocument>,
    rejected_roots: &HashSet<String>,
) -> Result<ForkPlan> {
    let guard = guard
        .map(|guard| CompactionApplyGuard::read(guard))
        .transpose()?;
    let rejected = rejected_compaction(&source.rows, guard, rejected_roots);
    let (end, draft) = if target == "current" {
        let end = tip
            .map(|tip| {
                source
                    .rows
                    .iter()
                    .position(|row| {
                        row.id.as_deref() == Some(tip)
                            && (row.current_fork_skipped || row.readable && !rejected.contains(tip))
                    })
                    .map(|position| position + 1)
                    .ok_or_else(|| {
                        error(
                            ErrorKind::HistoryChanged,
                            "confirmed fork tip is unavailable",
                        )
                    })
            })
            .transpose()?
            .unwrap_or(0);
        (end, String::new())
    } else {
        if rejected.contains(target) {
            return Err(missing());
        }
        source.target.ok_or_else(missing)?
    };
    source.rows.truncate(end);
    let mut ids = HashMap::new();
    let mut head = None;
    for row in &mut source.rows {
        row.readable &= row.id.as_ref().is_none_or(|id| !rejected.contains(id));
        if row.readable
            && let Some(id) = &row.id
        {
            let replacement = uuid::Uuid::new_v4().to_string();
            head = Some(replacement.clone());
            ids.insert(id.clone(), replacement);
        }
    }
    Ok(ForkPlan {
        selected: source.rows,
        ids,
        head,
        draft: Some(draft),
    })
}

pub(super) fn remap_row(
    record: &mut Document,
    ids: &HashMap<String, String>,
    head: Option<&String>,
    media: &mut HashSet<String>,
) {
    canonical_record(record);
    for key in [
        "uuid",
        "parent_uuid",
        "unzip_last_uuid",
        "usage_boundary_uuid",
    ] {
        if let Some(uuid) = str_field(record, key) {
            let value = ids.get(uuid).or(if key == "usage_boundary_uuid" {
                head
            } else {
                None
            });
            put(record, key, json!(value));
        }
    }
    if let Some(refs) = record.get("media").and_then(Value::as_array) {
        media.extend(
            refs.iter()
                .filter_map(|row| row.get("id").and_then(Value::as_str))
                .map(str::to_owned),
        );
    }
}

pub(super) async fn copy(
    stream: ResultStream<HistoryRecord>,
    plan: Arc<ForkPlan>,
    stage: Option<Arc<dyn HistoryLog>>,
    cancel: &CancellationToken,
) -> Result<(Vec<HistoryRecord>, HashSet<String>)> {
    let runtime = tokio::runtime::Handle::current();
    let cancel = cancel.clone();
    // Discard must wait for any staged append already settling on this pass.
    super::projection::settle(move || {
        runtime.block_on(copy_records(stream, &plan, stage.as_deref(), &cancel))
    })
    .await
}

async fn copy_records(
    mut stream: ResultStream<HistoryRecord>,
    plan: &ForkPlan,
    stage: Option<&dyn HistoryLog>,
    cancel: &CancellationToken,
) -> Result<(Vec<HistoryRecord>, HashSet<String>)> {
    let mut batch = Vec::new();
    let mut media = HashSet::new();
    let mut size = 0_usize;
    for expected in &plan.selected {
        let mut row = next_record(&mut stream, cancel)
            .await?
            .ok_or_else(history_changed)?;
        if str_field(&row, "uuid") != expected.id.as_deref()
            || str_field(&row, "parent_uuid") != expected.parent.as_deref()
        {
            return Err(history_changed());
        }
        if !expected.readable {
            continue;
        }
        remap_row(&mut row, &plan.ids, plan.head.as_ref(), &mut media);
        if let Some(log) = stage {
            let bytes = retained_bytes(&row, cancel)?;
            if !batch.is_empty()
                && (size.saturating_add(bytes) > COPY_BATCH_BYTES || batch.len() == COPY_BATCH_ROWS)
            {
                log.append_records(std::mem::take(&mut batch), cancel)
                    .await?;
                size = 0;
            }
            size = size.saturating_add(bytes);
        }
        batch.push(row);
    }
    if let Some(log) = stage
        && !batch.is_empty()
    {
        log.append_records(std::mem::take(&mut batch), cancel)
            .await?;
    }
    Ok((batch, media))
}

fn history_changed() -> crate::boundary::GatewayError {
    error(
        ErrorKind::HistoryChanged,
        "fork source changed after capturing its history cut",
    )
}
