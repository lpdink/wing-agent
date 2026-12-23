use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io::{Read, Write},
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

use async_trait::async_trait;
use chrono::Local;
use flate2::{Compression, read::ZlibDecoder, write::ZlibEncoder};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, OwnedSemaphorePermit, Semaphore, oneshot};

use crate::boundary::{
    CancellationToken, Document, ErrorKind, GatewayError, Result,
    model::{CachePart, CacheSource},
    provider::{CacheLedger, CacheObservation},
    storage::Database,
};

use crate::storage::database::{Transaction, transaction as sqlite_transaction};

use super::fingerprint::{keys, prefixes};

const WINDOW: i64 = 200;
const MAX_HEAD_BYTES: usize = 32 << 20;
const MAX_HEAD_BLOB: usize = MAX_HEAD_BYTES + (64 << 10);
const MAX_HEAD_PARTS: usize = 16_384;
const COLUMNS: &str = "ts,ts_ms,fp,purpose,model,prompt,cached,expected,ref_fp,verdict,segment_count,\
    fork_kind,fork_index,fork_label,fork_segments_affected,fork_tokens_lost,\
    fork_sha_before,fork_sha_after,fork_ref_ts,fork_src_path,fork_src_mtime,fork_src_size";

pub(super) struct Ledger {
    db: Arc<dyn Database>,
    writers: Mutex<HashMap<String, Weak<AsyncMutex<()>>>>,
    work: Arc<Semaphore>,
}

struct Writer<'a> {
    ledger: &'a Ledger,
    sid: String,
    mutex: Arc<AsyncMutex<()>>,
}

impl Drop for Writer<'_> {
    fn drop(&mut self) {
        let mut writers = self
            .ledger
            .writers
            .lock()
            .expect("cache ledger writers lock");
        if Arc::strong_count(&self.mutex) == 1 {
            writers.remove(&self.sid);
        }
    }
}

#[async_trait]
impl CacheLedger for Ledger {
    async fn record(
        &self,
        observation: CacheObservation,
        cancel: &CancellationToken,
    ) -> Result<Option<Document>> {
        if observation.parts.is_empty() {
            return Ok(None);
        }
        let writer = self.writer(&observation.session_id);
        let _gate = writer.lock(cancel).await?;
        let permit = self.work_slot()?;
        let (prepared, permit) = blocking(move || Ok((prepare(observation)?, permit))).await?;
        let sid = prepared.data.session_id.clone();
        let hashes = prepared.prefixes.clone();
        let advance = prepared.data.advance_head;
        let snapshot = self
            .job(cancel, move |conn| {
                let tx = conn.transaction().map_err(sql_error)?;
                let head = head_fp(&tx, &sid)?;
                let calls = recent(&tx, &sid, head.as_deref())?;
                let blob = selections(&calls, head.as_deref(), &hashes, advance)
                    .2
                    .map(|fp| load_head(&tx, &sid, fp))
                    .transpose()?
                    .flatten();
                let revision = tx
                    .query_row(REVISION, [&sid], revision)
                    .map_err(sql_error)?;
                tx.commit().map_err(sql_error)?;
                Ok((head, calls, blob, revision))
            })
            .await?;
        let (update, permit) =
            blocking(move || Ok((plan_record(prepared, snapshot), permit))).await?;
        let Some(update) = update else {
            return Ok(None);
        };
        self.job(cancel, move |conn| {
            let _permit = permit;
            transaction(conn, |tx| commit_record(tx, update))
        })
        .await
    }

    async fn report(
        &self,
        session_id: &str,
        limit: usize,
        cancel: &CancellationToken,
    ) -> Result<Document> {
        let sid = session_id.to_owned();
        let outcome = self
            .job(cancel, move |conn| {
                let tx = conn.transaction().map_err(sql_error)?;
                let head = head_fp(&tx, &sid)?;
                let calls = recent(&tx, &sid, head.as_deref())?;
                tx.commit().map_err(sql_error)?;
                Ok((sid, calls))
            })
            .await;
        match outcome {
            // The main SQLite owner wraps its latched failure. Closure and live query errors lack that cause.
            Err(error) if self.db.readiness() == Some(false) && disabled_read(&error) => {
                Ok(report(session_id, limit, &[]))
            }
            Ok((sid, calls)) => {
                let permit = self.work_slot()?;
                blocking(move || {
                    let _permit = permit;
                    Ok(report(&sid, limit, &calls))
                })
                .await
            }
            Err(error) => Err(error),
        }
    }

    async fn clear(&self, session_id: &str, cancel: &CancellationToken) -> Result<()> {
        let writer = self.writer(session_id);
        let _gate = writer.lock(cancel).await?;
        let sid = session_id.to_owned();
        self.job(cancel, move |conn| {
            transaction(conn, |tx| {
                tx.execute("DELETE FROM cache_call WHERE session_id=?", [&sid])?;
                tx.execute("DELETE FROM cache_head WHERE session_id=?", [&sid])?;
                Ok(())
            })
        })
        .await
    }
}

impl Writer<'_> {
    async fn lock(&self, cancel: &CancellationToken) -> Result<tokio::sync::MutexGuard<'_, ()>> {
        tokio::select! {
            biased;
            () = cancel.cancelled() => Err(super::cancelled()),
            guard = self.mutex.lock() => Ok(guard),
        }
    }
}

async fn blocking<T: Send + 'static>(
    task: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(task).await.map_err(|_| {
        GatewayError::new(ErrorKind::Internal, "cache ledger preparation task failed")
    })?
}

impl Ledger {
    pub(super) fn new(db: Arc<dyn Database>) -> Self {
        Self {
            db,
            writers: Mutex::new(HashMap::new()),
            work: Arc::new(Semaphore::new(4)),
        }
    }

    fn writer(&self, sid: &str) -> Writer<'_> {
        let mut writers = self.writers.lock().expect("cache ledger writers lock");
        let entry = writers.entry(sid.into()).or_default();
        let mutex = entry.upgrade().unwrap_or_else(|| {
            let mutex = Arc::new(AsyncMutex::new(()));
            *entry = Arc::downgrade(&mutex);
            mutex
        });
        Writer {
            ledger: self,
            sid: sid.into(),
            mutex,
        }
    }

    fn work_slot(&self) -> Result<OwnedSemaphorePermit> {
        self.work.clone().try_acquire_owned().map_err(|_| {
            GatewayError::new(ErrorKind::Overloaded, "cache ledger preparation is busy")
        })
    }

    async fn job<T: Send + 'static>(
        &self,
        cancel: &CancellationToken,
        operation: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let (send, receive) = oneshot::channel();
        self.db
            .execute(
                Box::new(move |conn| {
                    let value = operation(conn)?;
                    let _ = send.send(value);
                    Ok(())
                }),
                cancel,
            )
            .await?;
        receive.await.map_err(|_| {
            GatewayError::new(
                ErrorKind::Internal,
                "cache database job returned without a result",
            )
        })
    }
}

fn disabled_read(error: &GatewayError) -> bool {
    error.kind == ErrorKind::Unavailable
        && error
            .source
            .as_ref()
            .and_then(|source| source.downcast_ref::<Arc<GatewayError>>())
            .is_some_and(|cause| matches!(cause.kind, ErrorKind::Unavailable | ErrorKind::TimedOut))
}

fn sql_error(error: rusqlite::Error) -> GatewayError {
    let kind = match error.sqlite_error_code() {
        Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) => {
            ErrorKind::Unavailable
        }
        _ => ErrorKind::Internal,
    };
    let mut result = GatewayError::new(kind, "could not complete cache ledger SQLite operation");
    result.source = Some(error.into());
    result
}

fn transaction<T>(
    conn: &mut Connection,
    operation: impl FnOnce(&mut Transaction<'_>) -> Result<T>,
) -> Result<T> {
    // S2 owns the connection's normal busy policy. Diagnostics borrow a shorter budget.
    let saved: i64 = conn
        .pragma_query_value(None, "busy_timeout", |row| row.get(0))
        .map_err(sql_error)?;
    conn.busy_timeout(Duration::from_millis(saved.clamp(0, 250) as u64))
        .map_err(sql_error)?;
    let result = sqlite_transaction(conn, operation);
    if let Err(error) = conn.busy_timeout(Duration::from_millis(saved.max(0) as u64)) {
        tracing::error!(kind = ?error.sqlite_error_code(), "could not restore cache database busy timeout");
    }
    result
}

#[derive(Default)]
struct CallRow {
    ts: String,
    stamp_ms: Option<i64>,
    fp: String,
    purpose: String,
    model: String,
    prompt: i64,
    cached: i64,
    expected: Option<i64>,
    ref_fp: Option<String>,
    verdict: String,
    count: usize,
    fork: Option<Fork>,
}

struct Fork {
    kind: String,
    index: usize,
    label: String,
    affected: usize,
    lost: Option<i64>,
    before: Option<String>,
    after: Option<String>,
    ref_ts: Option<String>,
    source: Option<Source>,
}

#[derive(Clone, Deserialize, Serialize)]
struct Source {
    path: String,
    mtime: Option<String>,
    size: Option<u64>,
}

impl From<&CacheSource> for Source {
    fn from(source: &CacheSource) -> Self {
        Self {
            path: source.path.clone(),
            mtime: source.mtime.clone(),
            size: source.size,
        }
    }
}

type Head = (Vec<(String, String)>, HashMap<usize, Source>);

fn head_fp(conn: &Connection, sid: &str) -> Result<Option<String>> {
    conn.query_row(
        "SELECT fp FROM cache_head WHERE session_id=?",
        [sid],
        |row| Ok(row.get(0).ok()),
    )
    .optional()
    .map(Option::flatten)
    .map_err(sql_error)
}

fn row_call(row: &Row<'_>) -> rusqlite::Result<CallRow> {
    let fork = (|| {
        Some(Fork {
            kind: row.get(11).ok()?,
            index: usize::try_from(row.get::<_, i64>(12).ok()?).ok()?,
            label: row.get(13).ok()?,
            affected: usize::try_from(row.get::<_, i64>(14).ok()?).ok()?,
            lost: row.get(15).ok(),
            before: row.get(16).ok(),
            after: row.get(17).ok(),
            ref_ts: row.get(18).ok(),
            source: row.get(19).ok().map(|path| Source {
                path,
                mtime: row.get(20).ok(),
                size: row
                    .get::<_, i64>(21)
                    .ok()
                    .and_then(|size| u64::try_from(size).ok()),
            }),
        })
    })();
    Ok(CallRow {
        ts: row.get(0)?,
        stamp_ms: row.get(1).ok(),
        fp: row.get(2)?,
        purpose: row.get(3).unwrap_or_default(),
        model: row.get(4).unwrap_or_default(),
        prompt: row.get(5)?,
        cached: row.get(6)?,
        expected: row.get(7).ok(),
        ref_fp: row.get(8).ok(),
        verdict: row.get(9)?,
        count: row
            .get::<_, i64>(10)
            .ok()
            .and_then(|count| usize::try_from(count).ok())
            .unwrap_or_default(),
        fork,
    })
}

fn recent(conn: &Connection, sid: &str, head: Option<&str>) -> Result<Vec<CallRow>> {
    let mut statement = conn
        .prepare(&format!(
            "SELECT {COLUMNS} FROM cache_call WHERE session_id=? ORDER BY id DESC LIMIT ?"
        ))
        .map_err(sql_error)?;
    let rows = statement
        .query_map(params![sid, WINDOW], row_call)
        .map_err(sql_error)?;
    let mut calls = Vec::new();
    for row in rows {
        match row {
            Ok(call) => calls.push(call),
            Err(
                rusqlite::Error::InvalidColumnType(..)
                | rusqlite::Error::FromSqlConversionFailure(..),
            ) => tracing::warn!("skipping unreadable cache ledger row"),
            Err(error) => return Err(sql_error(error)),
        }
    }
    if let Some(head) = head
        && !calls.iter().any(|call| call.fp == head)
    {
        let row = conn.query_row(&format!("SELECT {COLUMNS} FROM cache_call WHERE session_id=? AND fp=? ORDER BY id DESC LIMIT 1"), params![sid, head], row_call);
        match row {
            Ok(call) => calls.push(call),
            Err(rusqlite::Error::QueryReturnedNoRows) => (),
            Err(
                rusqlite::Error::InvalidColumnType(..)
                | rusqlite::Error::FromSqlConversionFailure(..),
            ) => tracing::warn!("skipping unreadable cache ledger head row"),
            Err(error) => return Err(sql_error(error)),
        }
    }
    Ok(calls)
}

fn decode_head(blob: &[u8], fingerprint: &str) -> Option<Head> {
    let (version, compressed) = blob.split_first()?;
    if *version != 1 {
        return None;
    }
    let mut bytes = Vec::new();
    ZlibDecoder::new(compressed)
        .take(MAX_HEAD_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > MAX_HEAD_BYTES {
        return None;
    }
    super::budget::json_nodes(std::str::from_utf8(&bytes).ok()?)?;
    let head: Head = serde_json::from_slice(&bytes).ok()?;
    if head.0.is_empty()
        || head.1.keys().any(|&index| index >= head.0.len())
        || keys(
            head.0
                .iter()
                .map(|(label, sha)| (label.as_str(), sha.as_str())),
        ) != fingerprint
    {
        return None;
    }
    Some(head)
}

fn load_head(conn: &Connection, sid: &str, fp: &str) -> Result<Option<Vec<u8>>> {
    conn.query_row(
        "SELECT CASE WHEN length(segments)<=?3 THEN segments END FROM cache_head WHERE session_id=?1 AND fp=?2",
        params![sid, fp, MAX_HEAD_BLOB as i64],
        |row| Ok(row.get::<_, Vec<u8>>(0).ok()),
    ).optional().map(Option::flatten).map_err(sql_error)
}

fn encode_head(parts: &[CachePart]) -> Result<Vec<u8>> {
    struct Limited {
        encoder: ZlibEncoder<Vec<u8>>,
        remaining: usize,
    }
    impl Write for Limited {
        fn write(&mut self, chunk: &[u8]) -> std::io::Result<usize> {
            if chunk.len() > self.remaining {
                return Err(std::io::ErrorKind::FileTooLarge.into());
            }
            let written = self.encoder.write(chunk)?;
            self.remaining -= written;
            Ok(written)
        }
        fn flush(&mut self) -> std::io::Result<()> {
            self.encoder.flush()
        }
    }
    let pairs: Vec<_> = parts.iter().map(|part| (&part.label, &part.sha)).collect();
    let sources: BTreeMap<_, _> = parts
        .iter()
        .enumerate()
        .filter_map(|(index, part)| {
            part.source
                .as_ref()
                .map(|source| (index, Source::from(source)))
        })
        .collect();
    let mut output = Limited {
        encoder: ZlibEncoder::new(vec![1], Compression::fast()),
        remaining: MAX_HEAD_BYTES,
    };
    serde_json::to_writer(&mut output, &(pairs, sources)).map_err(|error| {
        if error.io_error_kind() == Some(std::io::ErrorKind::FileTooLarge) {
            head_limit()
        } else {
            compression_failed()
        }
    })?;
    output.encoder.finish().map_err(|_| compression_failed())
}

fn compression_failed() -> GatewayError {
    GatewayError::new(
        ErrorKind::Internal,
        "could not compress cache ledger snapshot",
    )
}

fn head_limit() -> GatewayError {
    GatewayError::new(
        ErrorKind::InvalidInput,
        "cache ledger snapshot exceeds its size limit",
    )
}

fn make_fork(
    head: &Head,
    parts: &[CachePart],
    reference: Option<&CallRow>,
    latest: &CallRow,
) -> Option<Fork> {
    let (old, sources) = head;
    let index = old
        .iter()
        .zip(parts)
        .take_while(|((label, sha), part)| *label == part.label && *sha == part.sha)
        .count();
    if index >= reference.map_or(old.len(), |call| call.count) {
        return None;
    }
    let prior = old.get(index);
    let next = parts.get(index);
    let old_labels: HashSet<_> = old[index..]
        .iter()
        .map(|(label, _)| label.as_str())
        .collect();
    let new_labels: HashSet<_> = parts[index..]
        .iter()
        .map(|part| part.label.as_str())
        .collect();
    let (kind, label) = match (prior, next) {
        (_, Some(new)) if !old_labels.contains(new.label.as_str()) => {
            ("insert", new.label.as_str())
        }
        (Some((previous, _)), _) if !new_labels.contains(previous.as_str()) => {
            ("remove", previous.as_str())
        }
        (_, Some(new)) => ("modify", new.label.as_str()),
        _ => return None,
    };
    let source = next
        .filter(|part| part.label == label)
        .and_then(|part| part.source.as_ref())
        .map(Source::from)
        .or_else(|| {
            prior
                .filter(|(prior, _)| prior == label)
                .and_then(|_| sources.get(&index).cloned())
        });
    let lost = reference.map(|call| {
        let count = |parts: &[CachePart]| parts.iter().map(|part| part.chars as f64).sum::<f64>();
        let total = count(&parts[..call.count]);
        if total > 0.0 {
            (call.prompt as f64 * (1.0 - count(&parts[..index]) / total)).round_ties_even() as i64
        } else {
            0
        }
    });
    Some(Fork {
        kind: kind.into(),
        index,
        label: label.into(),
        affected: old.len() - index,
        lost,
        before: prior.map(|(_, sha)| sha.clone()),
        after: next.map(|part| part.sha.clone()),
        ref_ts: Some(latest.ts.clone()),
        source,
    })
}

fn decide(
    reference: Option<&CallRow>,
    fork: Option<&Fork>,
    had_history: bool,
    cached: i64,
    now_ms: i64,
) -> (&'static str, Option<i64>) {
    if let Some(reference) = reference {
        let prompt = reference.prompt;
        if reference
            .stamp_ms
            .is_some_and(|stamp| now_ms.saturating_sub(stamp) > 72 * 3_600_000)
        {
            return ("cold_expired", None);
        }
        if fork.is_some() {
            return ("prefix_broken", None);
        }
        if cached >= prompt {
            return ("hit", Some(prompt));
        }
        let tolerance = 256.max(prompt / 50 + i64::from(prompt % 50 != 0));
        if prompt.saturating_sub(cached) <= tolerance {
            ("block_granularity", Some(prompt))
        } else {
            ("provider_underdelivered", Some(prompt))
        }
    } else if fork.is_some() || had_history {
        ("prefix_broken", None)
    } else {
        ("cold", None)
    }
}

type Revision = (i64, String, String, String);
const REVISION: &str = "SELECT COALESCE(c.id,0), COALESCE(c.ts,''), COALESCE(c.fp,''), COALESCE(h.fp,'') \
    FROM (SELECT ?1 AS sid) AS session \
    LEFT JOIN cache_call AS c ON c.id=(SELECT id FROM cache_call WHERE session_id=session.sid ORDER BY id DESC LIMIT 1) \
    LEFT JOIN cache_head AS h ON h.session_id=session.sid";

fn revision(row: &Row<'_>) -> rusqlite::Result<Revision> {
    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
}

fn selections<'a>(
    calls: &'a [CallRow],
    head: Option<&str>,
    hashes: &[String],
    advance: bool,
) -> (Option<&'a CallRow>, Option<&'a CallRow>, Option<&'a str>) {
    let latest = match head {
        Some(fp) => calls.iter().find(|row| row.fp == fp),
        None => calls.first(),
    };
    let continues = |row: &CallRow| hashes.get(row.count).is_some_and(|fp| row.fp == *fp);
    let mut reference = calls.iter().find(|row| row.prompt > 0 && continues(row));
    let mut needed = None;
    if let Some(latest) = latest {
        let extends = continues(latest);
        if !advance && extends && latest.prompt > 0 {
            reference = Some(latest);
        }
        if !extends
            || (advance && reference.is_some_and(|reference| latest.count < reference.count))
        {
            needed = Some(latest.fp.as_str());
        }
    }
    (latest, reference, needed)
}

struct PreparedRecord {
    data: CacheObservation,
    prefixes: Arc<[String]>,
    blob: Option<Vec<u8>>,
    prompt: i64,
    cached: i64,
}

fn prepare(data: CacheObservation) -> Result<PreparedRecord> {
    // Include source-map keys and fields in the node ceiling used when the snapshot is read back.
    let sources = data
        .parts
        .iter()
        .filter(|part| part.source.is_some())
        .count();
    if data.parts.len() > MAX_HEAD_PARTS || data.parts.len() * 3 + sources * 8 + 3 > 65_536 {
        return Err(head_limit());
    }
    let bytes = data.parts.iter().fold(0usize, |total, part| {
        let source = part.source.as_ref().map_or(0, |src| {
            src.path.len() + src.mtime.as_ref().map_or(0, String::len)
        });
        total
            .saturating_add(part.label.len())
            .saturating_add(part.sha.len())
            .saturating_add(source)
    });
    if bytes > MAX_HEAD_BYTES {
        return Err(head_limit());
    }
    let blob = data
        .advance_head
        .then(|| encode_head(&data.parts))
        .transpose()?;
    let prefixes = prefixes(&data.parts).into();
    let (Ok(prompt), Ok(cached)) = (
        i64::try_from(data.prompt_tokens),
        i64::try_from(data.cached_tokens),
    ) else {
        return Err(GatewayError::new(
            ErrorKind::InvalidInput,
            "cache ledger token count exceeds SQLite integer range",
        ));
    };
    Ok(PreparedRecord {
        data,
        prefixes,
        blob,
        prompt,
        cached,
    })
}

type Snapshot = (Option<String>, Vec<CallRow>, Option<Vec<u8>>, Revision);

struct RecordUpdate {
    prepared: PreparedRecord,
    revision: Revision,
    reference: Option<String>,
    bad_head: Option<String>,
    fork: Option<Fork>,
    verdict: &'static str,
    expected: Option<i64>,
    now: chrono::DateTime<Local>,
}

fn plan_record(
    prepared: PreparedRecord,
    (head, calls, blob, revision): Snapshot,
) -> Option<RecordUpdate> {
    if !prepared.data.advance_head && head.is_none() {
        return None;
    }
    let (latest, mut reference, needed) = selections(
        &calls,
        head.as_deref(),
        &prepared.prefixes,
        prepared.data.advance_head,
    );
    let mut bad_head = None;
    let fork = if let Some((latest, needed)) = latest.zip(needed) {
        if let Some(head) = blob.and_then(|bytes| decode_head(&bytes, needed)) {
            make_fork(&head, &prepared.data.parts, reference, latest)
        } else {
            tracing::warn!("cache ledger prefix snapshot is unavailable");
            bad_head = Some(needed.to_owned());
            reference = None;
            None
        }
    } else {
        None
    };
    let now = Local::now();
    let (verdict, expected) = decide(
        reference,
        fork.as_ref(),
        latest.is_some(),
        prepared.cached,
        now.timestamp_millis(),
    );
    Some(RecordUpdate {
        prepared,
        revision,
        reference: reference.map(|row| row.fp.clone()),
        bad_head,
        fork,
        verdict,
        expected,
        now,
    })
}

fn commit_record(tx: &mut Transaction<'_>, update: RecordUpdate) -> Result<Option<Document>> {
    let RecordUpdate {
        prepared,
        revision: expected_revision,
        reference,
        bad_head,
        fork,
        verdict,
        expected,
        now,
    } = update;
    let PreparedRecord {
        data,
        prefixes,
        blob,
        prompt,
        cached,
    } = prepared;
    let sid = &data.session_id;
    if tx.query_row(REVISION, [sid], revision)? != expected_revision {
        return Err(GatewayError::new(
            ErrorKind::Conflict,
            "cache ledger changed while preparing the observation",
        ));
    }
    if let Some(old) = bad_head {
        tx.execute(
            "DELETE FROM cache_head WHERE session_id=? AND fp=?",
            params![sid, old],
        )?;
    }
    let fp = prefixes.last().expect("full request fingerprint");
    let fork = fork.as_ref();
    let src = fork.and_then(|fork| fork.source.as_ref());
    tx.execute("INSERT INTO cache_call(session_id,ts,ts_ms,fp,purpose,model,provider,prompt,cached,expected,ref_fp,verdict,segment_count,\
        fork_kind,fork_index,fork_label,fork_segments_affected,fork_tokens_lost,fork_sha_before,fork_sha_after,\
        fork_ref_ts,fork_src_path,fork_src_mtime,fork_src_size) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)", params![
        sid, now.format("%Y-%m-%dT%H:%M:%S%.3f").to_string(), now.timestamp_millis(), fp, data.purpose, data.model, data.provider, prompt, cached, expected,
        reference, verdict, data.parts.len() as i64, fork.map(|fork| &fork.kind), fork.map(|fork| fork.index as i64), fork.map(|fork| &fork.label),
        fork.map(|fork| fork.affected as i64), fork.and_then(|fork| fork.lost), fork.and_then(|fork| fork.before.as_ref()), fork.and_then(|fork| fork.after.as_ref()),
        fork.and_then(|fork| fork.ref_ts.as_ref()), src.map(|src| &src.path), src.and_then(|src| src.mtime.as_ref()), src.and_then(|src| src.size).and_then(|size| i64::try_from(size).ok()),
    ])?;
    if let Some(blob) = blob {
        tx.execute(
            "INSERT INTO cache_head (session_id,fp,segments) VALUES (?,?,?) \
            ON CONFLICT(session_id) DO UPDATE SET fp=excluded.fp,segments=excluded.segments \
            WHERE fp<>excluded.fp OR segments<>excluded.segments",
            params![sid, fp, blob],
        )?;
    }
    tx.execute("DELETE FROM cache_call WHERE session_id=?1 AND id<=(\
        SELECT id FROM cache_call WHERE session_id=?1 ORDER BY id DESC LIMIT 1 OFFSET ?2) AND id NOT IN (\
        SELECT id FROM cache_call WHERE session_id=?1 AND fp=(SELECT fp FROM cache_head WHERE session_id=?1) ORDER BY id DESC LIMIT 1)", params![sid, WINDOW])?;
    Ok(Some(Document::from_iter([
        ("expected".into(), json!(expected)),
        ("verdict".into(), json!(verdict)),
        (
            "diverged".into(),
            json!(fork.map_or("", |fork| fork.label.as_str())),
        ),
    ])))
}

fn blame(call: &CallRow, fork: &Fork, older: &[CallRow]) -> (&'static str, Option<bool>) {
    match call.verdict.as_str() {
        "provider_underdelivered" => return ("provider", None),
        "cold" | "cold_expired" => return ("cold", None),
        _ => (),
    }
    if fork.label.starts_with("rules:") || fork.label.starts_with("skills:") {
        return ("external", Some(true));
    }
    if fork.label.starts_with("tools:") {
        return ("tools", Some(true));
    }
    if fork.label.starts_with("history:")
        && let Some(fp) = call.ref_fp.as_ref()
        && let Some(position) = older.iter().position(|prior| &prior.fp == fp)
        && older[..position]
            .iter()
            .any(|prior| prior.purpose == "compact")
    {
        return ("compact", Some(false));
    }
    ("composition", Some(false))
}

fn report(sid: &str, limit: usize, calls: &[CallRow]) -> Document {
    let mut prompt = 0u64;
    let mut cached = 0u64;
    let mut expected = 0u64;
    let mut debt = 0u64;
    let mut forks = Vec::new();
    let mut projected = Vec::new();
    for (position, call) in calls.iter().enumerate() {
        prompt = prompt.saturating_add(call.prompt.max(0) as u64);
        cached = cached.saturating_add(call.cached.max(0) as u64);
        expected = expected.saturating_add(call.expected.unwrap_or_default().max(0) as u64);
        if matches!(
            call.verdict.as_str(),
            "provider_underdelivered" | "block_granularity"
        ) {
            debt = debt.saturating_add(
                call.expected
                    .unwrap_or_default()
                    .saturating_sub(call.cached.max(0))
                    .max(0) as u64,
            );
        }
        if projected.len() < limit {
            projected.push(json!({"ts":call.ts, "model":call.model, "purpose":call.purpose, "prompt":call.prompt, "cached":call.cached,
                "expected":call.expected, "verdict":call.verdict, "fp":call.fp}));
        }
        if forks.len() < limit
            && let Some(fork) = &call.fork
        {
            let (blame, avoidable) = blame(call, fork, &calls[position + 1..]);
            let source = fork.source.as_ref();
            forks.push(json!({"ts":call.ts, "index":fork.index, "label":fork.label, "kind":fork.kind, "blame":blame,
                "avoidable":avoidable, "tokens_lost":fork.lost, "segments_affected":fork.affected, "verdict":call.verdict, "detail":{
                    "path":source.map(|source| &source.path), "mtime":source.and_then(|source| source.mtime.as_ref()),
                    "size":source.and_then(|source| source.size), "ref_ts":fork.ref_ts, "sha_before":fork.before, "sha_after":fork.after,
                }}));
        }
    }
    let rate = |numerator| {
        (prompt != 0).then(|| {
            (numerator as f64 / prompt as f64 * 1_000_000.0).round_ties_even() / 1_000_000.0
        })
    };
    Document::from_iter([
        ("session_id".into(), json!(sid)),
        ("calls".into(), Value::Array(projected)),
        ("forks".into(), Value::Array(forks)),
        (
            "summary".into(),
            json!({"calls":calls.len(), "prompt_tokens":prompt, "cached_tokens":cached, "expected_tokens":expected,
            "theory_rate":rate(expected), "actual_rate":rate(cached), "provider_debt_rate":rate(debt)}),
        ),
    ])
}
