use std::{cmp::Ordering, collections::BinaryHeap, fs, path::Path};

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use serde_json::json;

use crate::boundary::CancellationToken;

use super::{EntryStat, HttpResult, Operation, RouteError, case_fold, describe, io_error};

struct Candidate {
    key: (bool, String, String),
    stat: EntryStat,
}

impl PartialEq for Candidate {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key
    }
}
impl Eq for Candidate {}
impl PartialOrd for Candidate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Candidate {
    fn cmp(&self, other: &Self) -> Ordering {
        self.key.cmp(&other.key)
    }
}

pub(super) fn list(
    path: &Path,
    offset: usize,
    limit: usize,
    cancel: &CancellationToken,
) -> HttpResult<Response> {
    let end = offset.saturating_add(limit);
    let mut prefix = BinaryHeap::new();
    let total = scan(path, cancel, |entry| {
        if prefix.len() < end {
            prefix.push(entry);
        } else if let Some(mut maximum) = prefix.peek_mut().filter(|maximum| entry < **maximum) {
            *maximum = entry;
        }
    })?;
    let page = prefix.into_sorted_vec().into_iter().skip(offset);
    let entries: Vec<_> = page
        .map(|entry| describe(&path.join(&entry.key.2), &entry.key.2, &entry.stat))
        .collect();
    Ok(
        Json(json!({"path": path, "entries": entries, "total": total,
        "next_offset": (end < total).then_some(end)}))
        .into_response(),
    )
}

fn scan(
    path: &Path,
    cancel: &CancellationToken,
    mut push: impl FnMut(Candidate),
) -> HttpResult<usize> {
    let dir = fs::read_dir(path).map_err(|err| io_error(Operation::List, path, err))?;
    let mut total = 0;
    for entry in dir {
        if cancel.is_cancelled() {
            return Err(RouteError::new(
                StatusCode::SERVICE_UNAVAILABLE,
                "workspace listing cancelled",
            ));
        }
        let entry = entry.map_err(|err| io_error(Operation::List, path, err))?;
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if let Ok(meta) = fs::symlink_metadata(path.join(&name)) {
            let key = (!meta.is_dir(), case_fold(&name), name);
            push(Candidate {
                key,
                stat: EntryStat::from(&meta),
            });
            total += 1;
        }
    }
    Ok(total)
}

#[cfg(test)]
#[path = "pagination/tests.rs"]
mod tests;
