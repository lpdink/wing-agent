use std::sync::{Arc, Mutex};

use chrono::{Local, NaiveDateTime, TimeDelta, TimeZone};
use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::boundary::{CancellationToken, ErrorKind, GatewayError, Result};

use super::projection::{Attribution, Output};
use super::{Counts, Cursor, Point};
use crate::services::memory::{Memory, analyzer::index_text, cancelled, request, schema, sql};

#[derive(Clone)]
pub(super) struct Store {
    pub memory: Arc<Memory>,
    pub root: Arc<str>,
}

const CURSOR: &str = "offset, prefix, version, lineage, settled, paused, rejected_version,
    pending_offset, pending_prefix, bad, unmatched, model_known, model_total, workspace_known, workspace_total";
const COUNTS: &str = "bad, unmatched, model_known, model_total, workspace_known, workspace_total";
const PAGE: i64 = 16;
const SAVE_LINES: usize = 32;
const SAVE_BYTES: usize = 256 * 1024;

const VISIT_BYTES: usize = SAVE_BYTES / 4;

pub(super) struct SaveBudget(Mutex<usize>);

impl SaveBudget {
    pub fn new() -> Self {
        Self(Mutex::new(SAVE_BYTES))
    }

    pub fn reserve(&self) -> usize {
        let mut left = self.0.lock().expect("trace budget lock");
        let reserved = (*left).min(VISIT_BYTES);
        *left -= reserved;
        reserved
    }

    pub fn release(&self, bytes: usize) {
        *self.0.lock().expect("trace budget lock") += bytes;
    }
}

fn counts(row: &Row<'_>, column: usize) -> rusqlite::Result<Counts> {
    let values = Counts {
        bad: row.get(column)?,
        unmatched: row.get(column + 1)?,
        model_known: row.get(column + 2)?,
        model_total: row.get(column + 3)?,
        workspace_known: row.get(column + 4)?,
        workspace_total: row.get(column + 5)?,
    };
    Ok(values)
}

impl Store {
    async fn execute<T: Send + 'static>(
        &self,
        cancel: &CancellationToken,
        writing: bool,
        op: impl FnOnce(&Connection, &str) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let root = self.root.clone();
        self.memory
            .execute(cancel, move |db| {
                sql::transaction(db, writing, |tx| {
                    schema::check_current(tx)?;
                    op(tx, &root)
                })
            })
            .await
    }

    pub async fn load(&self, id: Arc<str>, cancel: &CancellationToken) -> Result<Cursor> {
        self.execute(cancel, false, move |db, root| {
            db.query_row(
                &format!("SELECT {CURSOR} FROM trace_cursors WHERE root = ? AND session_id = ?"),
                [root, &id],
                |row| {
                    Ok(Cursor {
                        point: Point {
                            offset: row
                                .get::<_, i64>(0)?
                                .try_into()
                                .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(0, -1))?,
                            prefix: row.get(1)?,
                        },
                        version: row.get(2)?,
                        lineage: row.get(3)?,
                        settled: row.get(4)?,
                        paused: row.get(5)?,
                        rejected_version: row.get(6)?,
                        pending: Point {
                            offset: row
                                .get::<_, i64>(7)?
                                .try_into()
                                .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(7, -1))?,
                            prefix: row.get(8)?,
                        },
                        counts: counts(row, 9)?,
                    })
                },
            )
            .optional()
            .map(|cursor| cursor.unwrap_or_default())
            .map_err(sql::sqlite)
        })
        .await
    }

    pub async fn ids(&self, after: String, cancel: &CancellationToken) -> Result<Vec<String>> {
        self.execute(cancel, false, move |db, root| {
            let mut query = db
                .prepare(
                    "SELECT session_id FROM trace_cursors WHERE root = ? AND session_id > ?
                ORDER BY session_id LIMIT ?",
                )
                .map_err(sql::sqlite)?;
            query
                .query_map(params![root, after, PAGE], |row| row.get(0))
                .map_err(sql::sqlite)?
                .collect::<rusqlite::Result<_>>()
                .map_err(sql::sqlite)
        })
        .await
    }

    pub async fn diagnostics(
        &self,
        after: String,
        cancel: &CancellationToken,
    ) -> Result<Vec<(String, bool, Counts)>> {
        self.execute(cancel, false, move |db, root| {
            let mut query = db
                .prepare(&format!(
                    "SELECT session_id, paused, {COUNTS} FROM trace_cursors
                WHERE root = ? AND session_id > ? ORDER BY session_id LIMIT 128"
                ))
                .map_err(sql::sqlite)?;
            query
                .query_map(params![root, after], |row| {
                    Ok((row.get(0)?, row.get(1)?, counts(row, 2)?))
                })
                .map_err(sql::sqlite)?
                .collect::<rusqlite::Result<_>>()
                .map_err(sql::sqlite)
        })
        .await
    }

    pub async fn commit(
        &self,
        id: Arc<str>,
        cursor: Option<Cursor>,
        segments: Vec<Segment>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.execute(cancel, true, move |db, root| {
            for segment in segments {
                segment.insert(db, root, &id)?;
            }
            if let Some(cursor) = cursor {
                let offset = i64::try_from(cursor.point.offset).map_err(|_| offset_limit())?;
                let pending = i64::try_from(cursor.pending.offset).map_err(|_| offset_limit())?;
                db.execute(
                    &format!(
                        "INSERT OR REPLACE INTO trace_cursors (root, session_id, {CURSOR})
                    VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"
                    ),
                    params![
                        root,
                        id.as_ref(),
                        offset,
                        cursor.point.prefix,
                        cursor.version,
                        cursor.lineage,
                        cursor.settled,
                        cursor.paused,
                        cursor.rejected_version,
                        pending,
                        cursor.pending.prefix,
                        cursor.counts.bad,
                        cursor.counts.unmatched,
                        cursor.counts.model_known,
                        cursor.counts.model_total,
                        cursor.counts.workspace_known,
                        cursor.counts.workspace_total
                    ],
                )
                .map_err(sql::sqlite)?;
            }
            Ok(())
        })
        .await
    }
}

pub(super) struct Segment {
    uuid: Arc<str>,
    timestamp: Option<Arc<str>>,
    ts_us: Option<i64>,
    attribution: Arc<Attribution>,
    number: i64,
    content: String,
    terms: (String, String),
}

impl Segment {
    fn insert(self, db: &Connection, root: &str, id: &str) -> Result<()> {
        let prior = db.query_row("SELECT content, ts, workspace, model_name FROM memory_documents
            WHERE source = 'trace' AND history_root = ? AND session_id = ? AND message_uuid = ? AND segment = ?",
            params![root, id, self.uuid, self.number], |row| {
                Ok(row.get_ref(0)?.as_str()? == self.content
                    && row.get::<_, Option<String>>(1)?.as_deref() == self.timestamp.as_deref()
                    && row.get::<_, Option<String>>(2)? == self.attribution.workspace
                    && row.get::<_, Option<String>>(3)? == self.attribution.model)
            }).optional().map_err(sql::sqlite)?;
        match prior {
            Some(true) => Ok(()),
            Some(false) => Err(GatewayError::new(
                ErrorKind::Conflict,
                "Trace coordinates conflict with an existing segment.",
            )),
            None => {
                db.execute("INSERT INTO memory_documents
                    (source, content, ts, ts_us, session_id, workspace, model_name, message_uuid, history_root, segment)
                    VALUES ('trace', ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                    params![self.content, self.timestamp, self.ts_us, id, self.attribution.workspace,
                        self.attribution.model, self.uuid, root, self.number]).map_err(sql::sqlite)?;
                sql::insert_terms(db, db.last_insert_rowid(), &self.terms)
            }
        }
    }
}

pub(super) fn prepare(
    output: &mut Output,
    cancel: &CancellationToken,
    bytes: Option<usize>,
) -> Result<(Vec<Segment>, usize)> {
    let cap = bytes.unwrap_or(SAVE_BYTES);
    let mut remaining = cap;
    let mut segments = Vec::new();
    while segments.len() < SAVE_LINES && remaining > 0 {
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        let Some(evidence) = output.evidence.front_mut() else {
            break;
        };
        let (number, content, end) = evidence.segment();
        let Some(left) = remaining.checked_sub(content.len()) else {
            break;
        };
        remaining = left;
        segments.push(Segment {
            uuid: evidence.uuid.clone(),
            timestamp: evidence.timestamp.clone(),
            ts_us: evidence.timestamp.as_deref().and_then(historical_time),
            attribution: evidence.attribution.clone(),
            number,
            terms: index_text(None, &content),
            content,
        });
        if evidence.advance(end) {
            output.evidence.pop_front();
        }
    }
    Ok((segments, cap - remaining))
}

fn historical_time(value: &str) -> Option<i64> {
    if let Some(time) = request::timestamp(value) {
        return Some(time);
    }
    if value.as_bytes().get(10) != Some(&b'T') || value.starts_with("0000") {
        return None;
    }
    let normalized = value.replace(',', ".");
    if let Ok(time) = chrono::DateTime::parse_from_rfc3339(&normalized) {
        return (time.timestamp_subsec_micros() < 1_000_000).then(|| time.timestamp_micros());
    }
    let time = ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M"]
        .into_iter()
        .find_map(|fmt| NaiveDateTime::parse_from_str(&normalized, fmt).ok())?;
    // Python treats naive history as local time with fold=0.
    Local
        .from_local_datetime(&time)
        .earliest()
        .map(|instant| instant.timestamp_micros())
        .or_else(|| {
            let prior = time.checked_sub_signed(TimeDelta::days(1))?;
            let offset = Local
                .from_local_datetime(&prior)
                .earliest()?
                .offset()
                .local_minus_utc();
            Some(time.and_utc().timestamp_micros() - i64::from(offset) * 1_000_000)
        })
}

fn offset_limit() -> GatewayError {
    GatewayError::new(
        ErrorKind::HistoryTooLarge,
        "Trace cursor exceeds SQLite offset capacity.",
    )
}
