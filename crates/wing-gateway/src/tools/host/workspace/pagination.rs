use std::{cmp::Ordering, collections::BinaryHeap, fs, path::Path};

use axum::{
    Json,
    http::StatusCode,
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use rusqlite::{Connection, params};
use serde_json::json;

use crate::boundary::CancellationToken;

use super::{EntryStat, HttpResult, Operation, RouteError, case_fold, describe, io_error};

const IN_MEMORY_PREFIX: usize = 4096;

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
    let (total, page) = if end <= IN_MEMORY_PREFIX {
        let mut prefix = BinaryHeap::new();
        let total = scan(path, cancel, |entry| {
            if prefix.len() < end {
                prefix.push(entry);
            } else if let Some(mut maximum) = prefix.peek_mut().filter(|maximum| entry < **maximum)
            {
                *maximum = entry;
            }
            Ok(())
        })?;
        (
            total,
            prefix
                .into_sorted_vec()
                .into_iter()
                .skip(offset)
                .map(|entry| (entry.key.2, entry.stat))
                .collect(),
        )
    } else {
        disk_page(path, offset, limit, cancel)?
    };
    let entries: Vec<_> = page
        .into_iter()
        .map(|(name, stat)| describe(&path.join(&name), &name, &stat))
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
    mut push: impl FnMut(Candidate) -> HttpResult<()>,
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
            })?;
            total += 1;
        }
    }
    Ok(total)
}

fn disk_page(
    path: &Path,
    offset: usize,
    limit: usize,
    cancel: &CancellationToken,
) -> HttpResult<(usize, Vec<(String, EntryStat)>)> {
    let error = |error: rusqlite::Error| {
        tracing::warn!(%error, "could not index workspace directory page");
        RouteError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "could not index workspace directory page",
        )
    };
    // The index is private to this listing, disposable on failure, and uses a bounded page cache.
    let index = tempfile::NamedTempFile::new().map_err(|error| {
        tracing::warn!(%error, "could not stage workspace directory page");
        RouteError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "could not index workspace directory page",
        )
    })?;
    let mut db = Connection::open(index.path()).map_err(error)?;
    db.execute_batch("PRAGMA cache_size=-1024; PRAGMA journal_mode=OFF;
        CREATE TABLE entry (nondir INTEGER, folded TEXT, name TEXT, kind TEXT,
            size INTEGER, seconds INTEGER, nanos INTEGER, PRIMARY KEY (nondir, folded, name)) WITHOUT ROWID;")
        .map_err(error)?;
    let tx = db.transaction().map_err(error)?;
    let total = {
        let mut insert = tx
            .prepare("INSERT INTO entry VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)")
            .map_err(error)?;
        scan(
            path,
            cancel,
            |Candidate {
                 key: (nondir, folded, name),
                 stat,
             }| {
                insert
                    .execute(params![
                        nondir,
                        folded,
                        name,
                        stat.kind,
                        stat.size.map(|size| size as i64),
                        stat.modified.timestamp(),
                        stat.modified.timestamp_subsec_nanos()
                    ])
                    .map_err(error)?;
                Ok(())
            },
        )?
    };
    tx.commit().map_err(error)?;
    let mut query = db
        .prepare(
            "SELECT name, kind, size, seconds, nanos FROM entry
        ORDER BY nondir, folded, name LIMIT ?1 OFFSET ?2",
        )
        .map_err(error)?;
    let rows = query
        .query_map(
            params![limit as i64, i64::try_from(offset).unwrap_or(i64::MAX)],
            |row| {
                let kind: String = row.get(1)?;
                let kind = match kind.as_str() {
                    "dir" => "dir",
                    "file" => "file",
                    "symlink" => "symlink",
                    _ => "other",
                };
                let size: Option<i64> = row.get(2)?;
                let modified = DateTime::from_timestamp(row.get(3)?, row.get(4)?)
                    .unwrap_or(DateTime::<Utc>::UNIX_EPOCH);
                Ok((
                    row.get(0)?,
                    EntryStat {
                        kind,
                        size: size.map(|size| size as u64),
                        modified,
                    },
                ))
            },
        )
        .map_err(error)?;
    Ok((total, rows.collect::<Result<_, _>>().map_err(error)?))
}

#[cfg(test)]
#[path = "pagination/tests.rs"]
mod tests;
