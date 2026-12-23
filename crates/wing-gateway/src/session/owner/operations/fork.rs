use std::collections::{HashMap, HashSet, VecDeque};

use futures_util::StreamExt;
use serde_json::{Value, json};

use crate::boundary::{
    CancellationToken, Document, ErrorKind, Result, ResultStream, storage::HistoryLog,
};

use super::{canonical_record, error, fork_readable, history, missing, put, str_field};

pub(super) const PERMITS: u32 = 4;
pub(super) const MAX_SOURCE_ROWS: usize = 262_144;
const MAX_TOPOLOGY_BYTES: usize = 32 * 1024 * 1024;
const MAX_RECORD_BYTES: usize = 32 * 1024 * 1024;
const MAX_DRAFT_BYTES: usize = 16 * 1024 * 1024;
const MAX_MEDIA: usize = 16_384;
const COPY_BATCH_BYTES: usize = 4 * 1024 * 1024;
const COPY_BATCH_ROWS: usize = 512;
const MAX_FALLBACK_BYTES: usize = 64 * 1024 * 1024;

pub(super) struct ForkSource {
    rows: Vec<SourceRow>,
    target: Option<(usize, String)>,
}

#[derive(Default)]
struct SourceRow {
    id: Option<String>,
    parent: Option<String>,
    compact_boundary: Option<Option<String>>,
    readable: bool,
    rejected: bool,
}

pub(super) struct ForkPlan {
    selected: Vec<SourceRow>,
    ids: HashMap<String, String>,
    head: Option<String>,
    pub(super) draft: Option<String>,
}

fn retained_bytes(record: &Document) -> usize {
    fn value_bytes(value: &Value) -> usize {
        size_of::<Value>()
            + match value {
                Value::String(value) => value.len(),
                Value::Array(values) => values.iter().map(value_bytes).sum(),
                Value::Object(fields) => retained_bytes(fields),
                _ => 0,
            }
    }
    size_of::<Document>()
        + record
            .iter()
            .map(|(key, value)| size_of::<String>() + key.len() + value_bytes(value))
            .sum::<usize>()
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
    mut stream: ResultStream<Document>,
    target: &str,
    visibility: Option<&[Option<bool>]>,
) -> Result<ForkSource> {
    let mut rows = Vec::new();
    let mut target_row = None;
    let mut bytes = 0_usize;
    let mut bad_calls = HashSet::new();
    while let Some(row) = stream.next().await {
        let row = row?;
        let row_bytes = retained_bytes(&row);
        if row_bytes > MAX_RECORD_BYTES {
            return Err(error(
                ErrorKind::HistoryTooLarge,
                "fork source record exceeds its byte budget",
            ));
        }
        let id = str_field(&row, "uuid");
        let count = bad_calls.len();
        let readable = readable_record(&row, &mut bad_calls);
        let visible = if let Some(visibility) = visibility {
            *visibility.get(rows.len()).ok_or_else(|| {
                error(
                    ErrorKind::HistoryChanged,
                    "fork source moved beyond the confirmed history cut",
                )
            })?
        } else {
            Some(true)
        };
        let readable = readable && visible == Some(true);
        if bad_calls.len() != count {
            bytes = bytes.saturating_add(row_bytes);
        }
        if target != "current" && target_row.is_none() && id == Some(target) {
            if visible == Some(false) || str_field(&row, "role") == Some("event") {
                return Err(missing());
            }
            let draft = if readable {
                if row_bytes > MAX_DRAFT_BYTES {
                    return Err(error(
                        ErrorKind::HistoryTooLarge,
                        "fork draft exceeds its byte budget",
                    ));
                }
                str_field(&history::message(&row), "content")
                    .unwrap_or_default()
                    .to_owned()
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
        bytes = bytes.saturating_add(
            size_of::<SourceRow>()
                + id.map_or(0, str::len)
                + parent.map_or(0, str::len)
                + boundary.flatten().map_or(0, str::len),
        );
        if bytes > MAX_TOPOLOGY_BYTES || rows.len() == MAX_SOURCE_ROWS {
            return Err(error(
                ErrorKind::HistoryTooLarge,
                "fork source topology exceeds its budget",
            ));
        }
        rows.push(SourceRow {
            id: id.map(str::to_owned),
            parent: parent.map(str::to_owned),
            compact_boundary: boundary.map(|boundary| boundary.map(str::to_owned)),
            readable,
            rejected: visible == Some(false),
        });
    }
    if visibility.is_some_and(|visibility| rows.len() != visibility.len()) {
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
    guard: Option<&Document>,
    rejected_roots: &HashSet<String>,
) -> HashSet<String> {
    let index: HashMap<_, _> = rows
        .iter()
        .enumerate()
        .filter(|(_, row)| row.readable)
        .filter_map(|(offset, row)| Some((row.id.as_deref()?, (offset, row))))
        .collect();
    let explicit = guard.and_then(|doc| {
        Some((
            str_field(doc, "candidate_uuid")?,
            str_field(doc, "final_uuid"),
        ))
    });
    let mut rejected = rejected_roots.clone();
    rejected.extend(
        rows.iter()
            .filter(|row| row.rejected)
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
        if let (Some(id), Some(parent)) = (row.id.as_deref(), row.parent.as_deref()) {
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
    guard: Option<&Document>,
    rejected_roots: &HashSet<String>,
) -> Result<ForkPlan> {
    let rejected = rejected_compaction(&source.rows, guard, rejected_roots);
    let (end, draft) = if target == "current" {
        let end = tip
            .map(|tip| {
                source
                    .rows
                    .iter()
                    .position(|row| {
                        row.readable && row.id.as_deref() == Some(tip) && !rejected.contains(tip)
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
    mut stream: ResultStream<Document>,
    plan: &ForkPlan,
    stage: Option<&dyn HistoryLog>,
    cancel: &CancellationToken,
) -> Result<(Vec<Document>, HashSet<String>)> {
    let mut batch = Vec::new();
    let mut media = HashSet::new();
    let mut size = 0;
    for expected in &plan.selected {
        let mut row = stream
            .next()
            .await
            .transpose()?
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
        if media.len() > MAX_MEDIA {
            return Err(error(
                ErrorKind::HistoryTooLarge,
                "fork media references exceed their budget",
            ));
        }
        let bytes = retained_bytes(&row);
        if let Some(log) = stage {
            if !batch.is_empty()
                && (size + bytes > COPY_BATCH_BYTES || batch.len() == COPY_BATCH_ROWS)
            {
                log.append(std::mem::take(&mut batch), cancel).await?;
                size = 0;
            }
        } else if size + bytes > MAX_FALLBACK_BYTES {
            return Err(error(
                ErrorKind::HistoryTooLarge,
                "fork history exceeds its copy budget",
            ));
        }
        batch.push(row);
        size += bytes;
    }
    if let Some(log) = stage
        && !batch.is_empty()
    {
        log.append(std::mem::take(&mut batch), cancel).await?;
    }
    Ok((batch, media))
}

fn history_changed() -> crate::boundary::GatewayError {
    error(
        ErrorKind::HistoryChanged,
        "fork source changed after capturing its history cut",
    )
}
