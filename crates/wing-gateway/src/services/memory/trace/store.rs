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
const MAX_SEGMENT_BYTES: usize = 4 * 1024 * 1024;

pub(super) struct SaveBudget(Mutex<(usize, bool)>);

impl SaveBudget {
    pub fn new() -> Self {
        Self(Mutex::new((SAVE_BYTES, true)))
    }

    pub fn take(&self, bytes: usize) -> bool {
        let mut left = self.0.lock().expect("trace budget lock");
        if bytes <= VISIT_BYTES {
            if let Some(remaining) = left.0.checked_sub(bytes) {
                left.0 = remaining;
                return true;
            }
            return false;
        }
        std::mem::replace(&mut left.1, false)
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
        self.execute(cancel, false, move |db, root| load(db, root, &id))
            .await
    }

    pub async fn confirm(
        &self,
        id: Arc<str>,
        previous: Cursor,
        next: Option<Cursor>,
        segments: Arc<[Segment]>,
        cancel: &CancellationToken,
    ) -> Result<bool> {
        self.execute(cancel, false, move |db, root| {
            let actual = load(db, root, &id)?;
            let all = segments.iter().try_fold(true, |all, segment| {
                match segment.matches(db, root, &id)? {
                    Some(true) => Ok(all),
                    None => Ok(false),
                    Some(false) => Err(conflict()),
                }
            })?;
            if all && actual == *next.as_ref().unwrap_or(&previous) {
                return Ok(true);
            }
            if actual == previous {
                return Ok(false);
            }
            Err(GatewayError::new(
                ErrorKind::WriteUncertain,
                "Cannot reconcile the trace checkpoint after losing its write receipt.",
            ))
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
        segments: Arc<[Segment]>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        self.execute(cancel, true, move |db, root| {
            for segment in segments.iter() {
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

fn load(db: &Connection, root: &str, id: &str) -> Result<Cursor> {
    fn offset(row: &Row<'_>, column: usize) -> rusqlite::Result<u64> {
        let value = row.get::<_, i64>(column)?;
        value
            .try_into()
            .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(column, value))
    }
    db.query_row(
        &format!("SELECT {CURSOR} FROM trace_cursors WHERE root = ? AND session_id = ?"),
        [root, id],
        |row| {
            Ok(Cursor {
                point: Point {
                    offset: offset(row, 0)?,
                    prefix: row.get(1)?,
                },
                version: row.get(2)?,
                lineage: row.get(3)?,
                settled: row.get(4)?,
                paused: row.get(5)?,
                rejected_version: row.get(6)?,
                pending: Point {
                    offset: offset(row, 7)?,
                    prefix: row.get(8)?,
                },
                counts: counts(row, 9)?,
            })
        },
    )
    .optional()
    .map(|cursor| cursor.unwrap_or_default())
    .map_err(sql::sqlite)
}

fn conflict() -> GatewayError {
    GatewayError::new(
        ErrorKind::Conflict,
        "Trace coordinates conflict with an existing segment.",
    )
}

pub(super) struct Segment {
    uuid: Arc<str>,
    timestamp: Option<Arc<str>>,
    ts_us: Option<i64>,
    attribution: Arc<Attribution>,
    number: i64,
    content: String,
    terms: (String, String),
    pub bytes: usize,
}

impl Segment {
    fn matches(&self, db: &Connection, root: &str, id: &str) -> Result<Option<bool>> {
        db.query_row("SELECT content, ts, workspace, model_name FROM memory_documents
            WHERE source = 'trace' AND history_root = ? AND session_id = ? AND message_uuid = ? AND segment = ?",
            params![root, id, self.uuid, self.number], |row| {
                Ok(row.get_ref(0)?.as_str()? == self.content
                    && row.get::<_, Option<String>>(1)?.as_deref() == self.timestamp.as_deref()
                    && row.get::<_, Option<String>>(2)? == self.attribution.workspace
                    && row.get::<_, Option<String>>(3)? == self.attribution.model)
            }).optional().map_err(sql::sqlite)
    }

    fn insert(&self, db: &Connection, root: &str, id: &str) -> Result<()> {
        match self.matches(db, root, id)? {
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
    budget: Option<&SaveBudget>,
    scope_bytes: usize,
) -> Result<Vec<Segment>> {
    let mut written = 0;
    let mut segments = Vec::new();
    while segments.len() < SAVE_LINES {
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        let Some(evidence) = output.evidence.front_mut() else {
            break;
        };
        let (number, content, end) = evidence.segment();
        let terms = index_text(None, &content);
        // Allow for index keys as well as the document bindings and analyzed terms.
        let bytes = 256
            + scope_bytes * 3
            + evidence.uuid.len() * 2
            + evidence.timestamp.as_ref().map_or(0, |ts| ts.len())
            + evidence.attribution.model.as_ref().map_or(0, String::len)
            + evidence
                .attribution
                .workspace
                .as_ref()
                .map_or(0, |workspace| 3 * workspace.len())
            + content.len()
            + terms.0.len()
            + terms.1.len();
        if bytes > MAX_SEGMENT_BYTES {
            if !segments.is_empty() {
                break;
            }
            return Err(GatewayError::new(
                ErrorKind::HistoryTooLarge,
                "Trace segment exceeds the SQLite write capacity.",
            ));
        }
        if written > 0 && written + bytes > VISIT_BYTES
            || budget.is_some_and(|budget| !budget.take(bytes))
        {
            break;
        }
        segments.push(Segment {
            uuid: evidence.uuid.clone(),
            timestamp: evidence.timestamp.clone(),
            ts_us: evidence.timestamp.as_deref().and_then(historical_time),
            attribution: evidence.attribution.clone(),
            number,
            terms,
            content,
            bytes,
        });
        written += bytes;
        if evidence.advance(end) {
            output.evidence.pop_front();
        }
    }
    Ok(segments)
}

fn historical_time(value: &str) -> Option<i64> {
    if let Some(time) = request::timestamp(value) {
        return Some(time);
    }
    if value.as_bytes().get(10) != Some(&b'T') || value.starts_with("0000") || value.len() < 16 {
        return None;
    }
    let normalized = value.replace(',', ".");
    let parse = |time: &str| {
        [
            "%Y-%m-%dT%H:%M:%S%.f",
            "%Y-%m-%dT%H:%M",
            "%G-W%V-%uT%H:%M:%S%.f",
            "%G-W%V-%uT%H:%M",
        ]
        .into_iter()
        .find_map(|fmt| NaiveDateTime::parse_from_str(time, fmt).ok())
        .filter(|time| chrono::Timelike::nanosecond(time) < 1_000_000_000)
    };
    if let Some(tz) = normalized[11..].find(['+', '-', 'Z']).map(|i| i + 11) {
        let time = parse(&normalized[..tz])?;
        return Some(time.and_utc().timestamp_micros() - historical_offset(&normalized[tz..])?);
    }
    let time = parse(&normalized)?;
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

fn historical_offset(text: &str) -> Option<i64> {
    if text == "Z" {
        return Some(0);
    }
    let sign = if text.starts_with('-') { -1 } else { 1 };
    let (whole, fraction) = text[1..].split_once('.').unwrap_or((&text[1..], ""));
    let digits = whole.replace(':', "");
    if !matches!(digits.len(), 2 | 4 | 6)
        || !digits.bytes().all(|byte| byte.is_ascii_digit())
        || whole.contains(':') && !whole.split(':').all(|part| part.len() == 2)
        || !fraction.bytes().all(|byte| byte.is_ascii_digit())
        || text.ends_with('.')
    {
        return None;
    }
    let part = |pos| {
        digits
            .get(pos..pos + 2)
            .map_or(Some(0), |part| part.parse::<i64>().ok())
    };
    let seconds = part(0)? * 3600 + part(2)? * 60 + part(4)?;
    if seconds == 0 {
        return Some(0);
    }
    let micros = fraction
        .bytes()
        .chain(std::iter::repeat(b'0'))
        .take(6)
        .fold(0i64, |total, byte| 10 * total + i64::from(byte - b'0'));
    (seconds < 86_400).then_some(sign * (seconds * 1_000_000 + micros))
}

fn offset_limit() -> GatewayError {
    GatewayError::new(
        ErrorKind::HistoryTooLarge,
        "Trace cursor exceeds SQLite offset capacity.",
    )
}
