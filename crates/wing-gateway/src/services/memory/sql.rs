use chrono::Utc;
use rusqlite::{
    Connection, Error as SqlError, ErrorCode, OptionalExtension, Row, TransactionBehavior, params,
    params_from_iter, types::Value as SqlValue,
};
use serde_json::{Value, json};

use crate::boundary::{CancellationToken, Document, ErrorKind, GatewayError, Result};

use super::{
    analyzer::{self, Stage},
    busy, cancelled, not_found,
    request::{self, Browse, CONTENT_LIMIT, Origin, Query, SOURCES, SUMMARY_LIMIT, Write},
    schema, unavailable, unconfirmed,
};

const FIELDS: &str = "id, source, ts, updated_at, session_id, workspace, model_name, message_uuid, summary, content, history_root, segment";
const VISIBLE_TRACE: &str = "(d.source <> 'trace' OR NOT EXISTS (SELECT 1 FROM trace_cursors AS c \
    WHERE c.root = d.history_root AND c.session_id = d.session_id AND c.paused = 1))";
const TRACE_DISABLED: &str = "轨迹采集已关闭，查询使用上次索引快照。";
const TRACE_PAUSED: &str =
    "记忆库中部分轨迹来源已失效并暂停，恢复历史来源或重建轨迹索引后可重新查询。";
const TRACE_STATUS_UNAVAILABLE: &str = "轨迹索引状态暂不可用。";
const PAUSED_ID_LIMIT: i64 = 64;

pub(super) fn is_busy(error: &SqlError) -> bool {
    matches!(
        error.sqlite_error_code(),
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
    )
}

pub(super) fn sqlite(error: SqlError) -> GatewayError {
    let mut failure = match error.sqlite_error_code() {
        Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => busy(),
        Some(ErrorCode::OperationInterrupted) => cancelled(),
        _ => unavailable(),
    };
    if failure.source.is_none() {
        failure.source = Some(error.into());
    }
    failure
}

pub(super) fn transaction<T>(
    db: &mut Connection,
    writing: bool,
    operation: impl FnOnce(&Connection) -> Result<T>,
) -> Result<T> {
    let behavior = if writing {
        // BASE durability requires FULL on the actual connection used to commit.
        db.pragma_update(None, "synchronous", "FULL")
            .map_err(sqlite)?;
        TransactionBehavior::Immediate
    } else {
        TransactionBehavior::Deferred
    };
    let tx = db.transaction_with_behavior(behavior).map_err(sqlite)?;
    let value = match operation(&tx) {
        Ok(value) => value,
        Err(error) => {
            if !tx.is_autocommit() {
                tx.rollback().map_err(sqlite)?;
            }
            return Err(error);
        }
    };
    if let Err(error) = tx.execute_batch("COMMIT") {
        let rolled_back = !tx.is_autocommit() && tx.rollback().is_ok();
        if writing && !rolled_back {
            let mut failure = unconfirmed();
            failure.source = Some(error.into());
            return Err(failure);
        }
        return Err(sqlite(error));
    }
    Ok(value)
}

struct Entry {
    id: i64,
    source: String,
    ts: Option<String>,
    updated_at: Option<String>,
    session_id: Option<String>,
    workspace: Option<String>,
    model_name: Option<String>,
    message_uuid: Option<String>,
    summary: Option<String>,
    content: String,
    history_root: Option<String>,
    segment: Option<i64>,
}

impl Entry {
    fn load(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: row.get(0)?,
            source: row.get(1)?,
            ts: row.get(2)?,
            updated_at: row.get(3)?,
            session_id: row.get(4)?,
            workspace: row.get(5)?,
            model_name: row.get(6)?,
            message_uuid: row.get(7)?,
            summary: row.get(8)?,
            content: row.get(9)?,
            history_root: row.get(10)?,
            segment: row.get(11)?,
        })
    }

    fn validate(&self) -> Result<()> {
        let trace = self.source == "trace";
        let valid = self.id > 0
            && SOURCES.contains(&self.source.as_str())
            && self.session_id.as_deref().is_none_or(request::session_id)
            && self.session_id.is_some()
                == (self.source != "explicit" || self.model_name.is_some())
            && self
                .workspace
                .as_ref()
                .is_none_or(|_| self.session_id.is_some())
            && (self.source != "dream" || self.model_name.is_some())
            && (self.source == "explicit" || self.message_uuid.is_some())
            && (self.message_uuid.is_none() || self.session_id.is_some())
            && if trace {
                self.history_root.is_some()
                    && self.summary.is_none()
                    && self.segment.is_some_and(|segment| segment > 0)
                    && self.updated_at.is_none()
            } else {
                self.history_root.is_none()
                    && self.summary.is_some()
                    && self.segment.is_none()
                    && self.ts.as_deref().and_then(request::timestamp).is_some()
                    && self
                        .updated_at
                        .as_deref()
                        .is_none_or(|value| request::timestamp(value).is_some())
            };
        if !valid {
            return Err(unavailable());
        }
        for (field, value, limit) in [
            ("summary", self.summary.as_deref(), Some(SUMMARY_LIMIT)),
            ("content", Some(self.content.as_str()), Some(CONTENT_LIMIT)),
            ("workspace", self.workspace.as_deref(), None),
            ("model_name", self.model_name.as_deref(), None),
            ("message_uuid", self.message_uuid.as_deref(), None),
            ("history_root", self.history_root.as_deref(), None),
        ] {
            if let Some(value) = value {
                request::check_text(field, value, limit).map_err(|_| unavailable())?;
            }
        }
        Ok(())
    }

    fn receipt(&self) -> Document {
        let mut fields = Document::from_iter([
            ("id".into(), self.id.into()),
            ("source".into(), self.source.clone().into()),
        ]);
        for (key, field) in [
            ("ts", &self.ts),
            ("updated_at", &self.updated_at),
            ("session_id", &self.session_id),
            ("workspace", &self.workspace),
            ("model_name", &self.model_name),
            ("message_uuid", &self.message_uuid),
        ] {
            if let Some(field) = field {
                fields.insert(key.into(), field.clone().into());
            }
        }
        fields
    }

    fn detail(self) -> Document {
        let mut fields = self.receipt();
        if let Some(summary) = self.summary {
            fields.insert("summary".into(), summary.into());
        }
        if let Some(segment) = self.segment {
            fields.insert("segment".into(), segment.into());
        }
        fields.insert("content".into(), self.content.into());
        fields
    }
}

pub(super) fn insert_terms(db: &Connection, id: i64, terms: &(String, String)) -> Result<()> {
    db.execute(
        "INSERT INTO memory_fts(rowid, exact, words) VALUES (?, ?, ?)",
        params![id, terms.0, terms.1],
    )
    .map_err(sqlite)?;
    Ok(())
}

fn delete_terms(db: &Connection, entry: &Entry) -> Result<()> {
    let (exact, words) = analyzer::index_text(entry.summary.as_deref(), &entry.content);
    db.execute(
        "INSERT INTO memory_fts(memory_fts, rowid, exact, words) VALUES ('delete', ?, ?, ?)",
        params![entry.id, exact, words],
    )
    .map_err(sqlite)?;
    Ok(())
}

fn create(db: &Connection, summary: String, content: String, origin: Origin) -> Result<Document> {
    let instant = Utc::now();
    let entry = db.query_row(&format!(
        "INSERT INTO memory_documents (source, summary, content, ts, ts_us, session_id, workspace, model_name)
        VALUES ('explicit', ?, ?, ?, ?, ?, ?, ?) RETURNING {FIELDS}"),
        params![summary, content, request::stamp(instant), instant.timestamp_micros(), origin.session_id,
            origin.workspace, origin.model_name], Entry::load,
    ).map_err(sqlite)?;
    entry.validate()?;
    insert_terms(
        db,
        entry.id,
        &analyzer::index_text(Some(&summary), &content),
    )?;
    Ok(entry.receipt())
}

fn editable(db: &Connection, id: i64) -> Result<Entry> {
    let entry = db
        .query_row(
            &format!("SELECT {FIELDS} FROM memory_documents WHERE id = ?"),
            [id],
            Entry::load,
        )
        .optional()
        .map_err(sqlite)?
        .ok_or_else(|| not_found(false))?;
    if entry.source == "trace" {
        return Err(GatewayError::new(
            ErrorKind::Conflict,
            "This trace comes from session history and is read-only. Create a note to add or correct a conclusion.",
        ));
    }
    entry.validate()?;
    Ok(entry)
}

fn update(
    db: &Connection,
    id: i64,
    summary: Option<String>,
    content: Option<String>,
) -> Result<Document> {
    let mut old = editable(db, id)?;
    let next_summary = summary.as_ref().or(old.summary.as_ref());
    let next_content = content.as_ref().unwrap_or(&old.content);
    if next_summary == old.summary.as_ref() && next_content == &old.content {
        return Ok(old.receipt());
    }
    let time = request::stamp(Utc::now());
    delete_terms(db, &old)?;
    db.execute(
        "UPDATE memory_documents SET summary = ?, content = ?, updated_at = ? WHERE id = ?",
        params![next_summary, next_content, time, id],
    )
    .map_err(sqlite)?;
    insert_terms(
        db,
        id,
        &analyzer::index_text(next_summary.map(String::as_str), next_content),
    )?;
    old.updated_at = Some(time);
    Ok(old.receipt())
}

pub(super) fn write(
    db: &mut Connection,
    request: Write,
    cancel: CancellationToken,
) -> Result<Value> {
    transaction(db, true, |tx| {
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        schema::check_current(tx)?;
        match request {
            Write::Create {
                summary,
                content,
                origin,
            } => Ok(create(tx, summary, content, origin)?.into()),
            Write::Update {
                id,
                summary,
                content,
            } => Ok(update(tx, id, summary, content)?.into()),
            Write::Delete(id) => {
                let old = editable(tx, id)?;
                delete_terms(tx, &old)?;
                tx.execute("DELETE FROM memory_documents WHERE id = ?", [id])
                    .map_err(sqlite)?;
                Ok(id.into())
            }
        }
    })
}

fn marks(count: usize) -> String {
    vec!["?"; count].join(", ")
}

fn browse_filters(db: &Connection, request: &Browse) -> Result<(String, Vec<SqlValue>, bool)> {
    let mut filters = String::new();
    let mut values: Vec<SqlValue> = Vec::new();
    let mut covering = request.model_name.is_none() && request.message_uuid.is_none();
    if request.sources.len() != SOURCES.len() {
        filters.push_str(&format!(
            " AND d.source IN ({})",
            marks(request.sources.len())
        ));
        values.extend(
            request
                .sources
                .iter()
                .map(|&source| SqlValue::from(source.to_owned())),
        );
    }
    for (clause, value) in [
        (
            "d.session_id = ?",
            request.session_id.clone().map(Into::into),
        ),
        ("d.workspace = ?", request.workspace.clone().map(Into::into)),
        (
            "d.model_name = ?",
            request.model_name.clone().map(Into::into),
        ),
        (
            "d.message_uuid = ?",
            request.message_uuid.clone().map(Into::into),
        ),
        ("d.ts_us >= ?", request.since.map(Into::into)),
        ("d.ts_us < ?", request.until.map(Into::into)),
    ] {
        if let Some(value) = value {
            filters.push_str(" AND ");
            filters.push_str(clause);
            values.push(value);
        }
    }
    if request.sources.contains("trace") {
        let mut statement = db
            .prepare(
                "SELECT paused.id FROM trace_cursors AS c CROSS JOIN memory_documents AS paused
            ON paused.history_root = c.root AND paused.session_id = c.session_id
            WHERE c.paused = 1 AND paused.source = 'trace' LIMIT ?",
            )
            .map_err(sqlite)?;
        let paused = statement
            .query_map([PAUSED_ID_LIMIT + 1], |row| row.get::<_, i64>(0))
            .map_err(sqlite)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(sqlite)?;
        if paused.len() as i64 > PAUSED_ID_LIMIT {
            filters.push_str(" AND ");
            filters.push_str(VISIBLE_TRACE);
            covering = false;
        } else if !paused.is_empty() {
            filters.push_str(&format!(" AND d.id NOT IN ({})", marks(paused.len())));
            values.extend(paused.into_iter().map(SqlValue::from));
        }
    }
    Ok((filters, values, covering))
}

fn ids(db: &Connection, sql: &str, values: impl IntoIterator<Item = SqlValue>) -> Result<Vec<i64>> {
    db.prepare(sql)
        .map_err(sqlite)?
        .query_map(params_from_iter(values), |row| row.get(0))
        .map_err(sqlite)?
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(sqlite)
}

fn search_ids<'a>(
    db: &Connection,
    stages: &'a [Stage],
    filters: &str,
    values: &[SqlValue],
    take: i64,
    mut skip: i64,
    covering: bool,
) -> Result<Vec<(i64, Option<&'a Stage>)>> {
    let index = if covering {
        "INDEXED BY memory_document_rank"
    } else {
        ""
    };
    let mut matches = Vec::new();
    let mut earlier = Vec::new();
    for stage in stages {
        let mut params = vec![SqlValue::from(stage.expression.clone())];
        params.extend_from_slice(values);
        let exclude = if earlier.is_empty() {
            ""
        } else {
            params.push(SqlValue::from(earlier.join(" OR ")));
            "AND d.id NOT IN (SELECT rowid FROM memory_fts WHERE memory_fts MATCH ?)"
        };
        let candidates = format!(
            "FROM memory_fts JOIN memory_documents AS d {index}
            ON d.id = memory_fts.rowid WHERE memory_fts MATCH ? {filters} {exclude}"
        );
        let rows = ids(
            db,
            &format!(
                "SELECT d.id {candidates} ORDER BY bm25(memory_fts),
            CASE d.source WHEN 'explicit' THEN 0 WHEN 'dream' THEN 1 ELSE 2 END,
            d.ts_us DESC, d.id LIMIT ? OFFSET ?"
            ),
            params
                .iter()
                .cloned()
                .chain([SqlValue::from(take - matches.len() as i64), skip.into()]),
        )?;
        let no_rows = rows.is_empty();
        matches.extend(rows.into_iter().map(|id| (id, Some(stage))));
        if matches.len() as i64 == take || std::ptr::eq(stage, &stages[stages.len() - 1]) {
            break;
        }
        if no_rows && skip > 0 {
            let count: i64 = db
                .query_row(
                    &format!("SELECT count(*) {candidates}"),
                    params_from_iter(params),
                    |row| row.get(0),
                )
                .map_err(sqlite)?;
            skip -= count;
        } else {
            skip = 0;
        }
        earlier.push(format!("({})", stage.expression));
    }
    Ok(matches)
}

fn trace_state(db: &Connection) -> Result<(bool, bool)> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM memory_documents WHERE source = 'trace'),
        EXISTS(SELECT 1 FROM trace_cursors WHERE paused = 1)",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .map_err(sqlite)
}

fn warnings(
    db: &Connection,
    index_history: bool,
    status: &[String],
    has_trace: bool,
    fields: &mut Document,
) {
    let mut messages: Vec<&str> = status.iter().map(String::as_str).collect();
    let state = trace_state(db);
    if !index_history && (has_trace || state.as_ref().is_ok_and(|&(trace, paused)| trace || paused))
    {
        messages.push(TRACE_DISABLED);
    }
    match state {
        Ok((_, true)) => messages.push(TRACE_PAUSED),
        Ok((_, false)) => {}
        Err(_) => messages.push(TRACE_STATUS_UNAVAILABLE),
    }
    if !messages.is_empty() {
        fields.insert("warnings".into(), json!(messages));
    }
}

pub(super) fn missing_with_pause() -> GatewayError {
    GatewayError::new(
        ErrorKind::NotFound,
        format!("Memory not found. {TRACE_PAUSED}"),
    )
}

fn get(db: &Connection, id: i64, index_history: bool, status: &[String]) -> Result<Document> {
    let row = db
        .query_row(
            &format!("SELECT {FIELDS} FROM memory_documents AS d WHERE id = ? AND {VISIBLE_TRACE}"),
            [id],
            Entry::load,
        )
        .optional()
        .map_err(sqlite)?;
    let Some(entry) = row else {
        return Err(not_found(trace_state(db).is_ok_and(|(_, paused)| paused)));
    };
    entry.validate()?;
    let trace = entry.source == "trace";
    let mut fields = entry.detail();
    if trace {
        warnings(db, index_history, status, true, &mut fields);
    }
    Ok(fields)
}

fn browse(
    db: &Connection,
    request: Browse,
    index_history: bool,
    status: &[String],
) -> Result<Document> {
    let (filters, values, covering) = browse_filters(db, &request)?;
    let stages;
    let matches = if let Some(text) = &request.text {
        stages = analyzer::search_stages(text).ok_or_else(|| {
            request::invalid("Use a more specific search term or shorten the memory query.")
        })?;
        search_ids(
            db,
            &stages,
            &filters,
            &values,
            request.limit + 1,
            request.offset,
            covering,
        )?
    } else {
        ids(
            db,
            &format!(
                "SELECT d.id FROM memory_documents AS d WHERE 1 {filters}
            ORDER BY d.ts_us DESC, d.id DESC LIMIT ? OFFSET ?"
            ),
            values
                .into_iter()
                .chain([(request.limit + 1).into(), request.offset.into()]),
        )?
        .into_iter()
        .map(|id| (id, None))
        .collect()
    };
    let limit = request.limit as usize;
    let mut items = Vec::with_capacity(matches.len().min(limit));
    let mut has_trace = false;
    let mut statement = db
        .prepare(&format!(
            "SELECT {FIELDS} FROM memory_documents WHERE id = ?"
        ))
        .map_err(sqlite)?;
    for &(id, stage) in matches.iter().take(limit) {
        let entry = statement.query_row([id], Entry::load).map_err(sqlite)?;
        entry.validate()?;
        let mut fields = entry.receipt();
        let summary = match entry.summary {
            Some(summary) => summary,
            None => {
                has_trace = true;
                match stage {
                    Some(stage) => analyzer::trace_excerpt(&entry.content, stage),
                    None => entry
                        .content
                        .trim_start_matches(analyzer::space)
                        .chars()
                        .take(SUMMARY_LIMIT)
                        .collect::<String>()
                        .trim_end_matches(analyzer::space)
                        .to_owned(),
                }
            }
        };
        request::check_text("summary", &summary, Some(SUMMARY_LIMIT)).map_err(|_| unavailable())?;
        fields.insert("summary".into(), summary.into());
        items.push(Value::from(fields));
    }
    let mut page = Document::from_iter([("items".into(), Value::Array(items))]);
    if matches.len() > limit {
        let next = request
            .offset
            .checked_add(request.limit)
            .ok_or_else(unavailable)?;
        page.insert("next_offset".into(), next.into());
    }
    if request.sources.contains("trace") {
        warnings(db, index_history, status, has_trace, &mut page);
    }
    Ok(page)
}

pub(super) fn query(
    db: &mut Connection,
    request: Query,
    index_history: bool,
    status: &[String],
    cancel: CancellationToken,
) -> Result<Document> {
    read_transaction(db, cancel, |tx| {
        schema::check_current(tx)?;
        match request {
            Query::Get(id) => get(tx, id, index_history, status),
            Query::Browse(request) => browse(tx, request, index_history, status),
        }
    })
}

pub(super) fn read_transaction<T>(
    db: &mut Connection,
    cancel: CancellationToken,
    operation: impl FnOnce(&Connection) -> Result<T>,
) -> Result<T> {
    if cancel.is_cancelled() {
        return Err(cancelled());
    }
    db.progress_handler(1024, Some(move || cancel.is_cancelled()))
        .map_err(sqlite)?;
    let result = transaction(db, false, operation);
    db.progress_handler(0, None::<fn() -> bool>)
        .map_err(sqlite)?;
    result
}
