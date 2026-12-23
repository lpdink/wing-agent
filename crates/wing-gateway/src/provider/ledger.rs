use std::{
    collections::{HashMap, HashSet},
    io::{Read, Write},
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use chrono::Local;
use flate2::{Compression, read::ZlibDecoder, write::ZlibEncoder};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::oneshot;

use crate::boundary::{
    CancellationToken, Document, ErrorKind, GatewayError, Result,
    model::{CachePart, CacheSource},
    provider::{CacheLedger, CacheObservation},
    storage::Database,
};

use super::fingerprint::{keys, python_json};

const WINDOW: i64 = 200;
const MAX_HEAD_BYTES: usize = 32 << 20;
const COLUMNS: &str = "ts,ts_ms,fp,purpose,model,prompt,cached,expected,ref_fp,verdict,segment_count,\
    fork_kind,fork_index,fork_label,fork_segments_affected,fork_tokens_lost,\
    fork_sha_before,fork_sha_after,fork_ref_ts,fork_src_path,fork_src_mtime,fork_src_size";

pub(super) struct Ledger(pub(super) Arc<dyn Database>);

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
        self.job(cancel, move |conn| {
            transaction(conn, |conn| record(conn, observation))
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
                Ok(report(&sid, limit, &calls))
            })
            .await;
        match outcome {
            // The main SQLite owner wraps its latched failure. Closure and live query errors lack that cause.
            Err(error) if self.0.readiness() == Some(false) && disabled_read(&error) => {
                Ok(report(session_id, limit, &[]))
            }
            outcome => outcome,
        }
    }

    async fn clear(&self, session_id: &str, cancel: &CancellationToken) -> Result<()> {
        let sid = session_id.to_owned();
        self.job(cancel, move |conn| {
            transaction(conn, |conn| {
                conn.execute("DELETE FROM cache_call WHERE session_id=?", [&sid])
                    .map_err(sql_error)?;
                conn.execute("DELETE FROM cache_head WHERE session_id=?", [&sid])
                    .map_err(sql_error)?;
                Ok(())
            })
        })
        .await
    }
}

impl Ledger {
    async fn job<T: Send + 'static>(
        &self,
        cancel: &CancellationToken,
        operation: impl FnOnce(&mut Connection) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let (send, receive) = oneshot::channel();
        self.0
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
    operation: impl FnOnce(&Connection) -> Result<T>,
) -> Result<T> {
    // S2 owns the connection's normal busy policy. Diagnostics borrow a shorter budget.
    let saved: i64 = conn
        .pragma_query_value(None, "busy_timeout", |row| row.get(0))
        .map_err(sql_error)?;
    conn.busy_timeout(Duration::from_millis(saved.clamp(0, 250) as u64))
        .map_err(sql_error)?;
    let result = (|| {
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(sql_error)?;
        let value = operation(&tx)?;
        tx.commit().map_err(sql_error)?;
        Ok(value)
    })();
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

fn load_head(conn: &Connection, sid: &str, fp: &str) -> Result<Option<Head>> {
    let blob = conn
        .query_row(
            "SELECT segments FROM cache_head WHERE session_id=? AND fp=?",
            params![sid, fp],
            |row| Ok(row.get::<_, Vec<u8>>(0).ok()),
        )
        .optional()
        .map_err(sql_error)?;
    let Some(blob) = blob else { return Ok(None) };
    let head = blob.and_then(|blob| decode_head(&blob, fp));
    if head.is_none() {
        tracing::warn!("discarding invalid cache head snapshot");
        conn.execute(
            "DELETE FROM cache_head WHERE session_id=? AND fp=?",
            params![sid, fp],
        )
        .map_err(sql_error)?;
    }
    Ok(head)
}

fn save_head(conn: &Connection, sid: &str, fp: &str, parts: &[CachePart]) -> Result<()> {
    let pairs: Vec<_> = parts.iter().map(|part| (&part.label, &part.sha)).collect();
    let sources: HashMap<_, _> = parts
        .iter()
        .enumerate()
        .filter_map(|(index, part)| {
            part.source
                .as_ref()
                .map(|source| (index, Source::from(source)))
        })
        .collect();
    let canonical = python_json(&json!([pairs, sources]), true);
    if canonical.len() > MAX_HEAD_BYTES {
        return Err(GatewayError::new(
            ErrorKind::InvalidInput,
            "cache ledger snapshot exceeds its byte limit",
        ));
    }
    let mut encoder = ZlibEncoder::new(vec![1], Compression::fast());
    let compression_failed = |_| {
        GatewayError::new(
            ErrorKind::Internal,
            "could not compress cache ledger snapshot",
        )
    };
    encoder
        .write_all(canonical.as_bytes())
        .map_err(compression_failed)?;
    let data = encoder.finish().map_err(compression_failed)?;
    conn.execute(
        "INSERT INTO cache_head (session_id,fp,segments) VALUES (?,?,?) \
        ON CONFLICT(session_id) DO UPDATE SET fp=excluded.fp,segments=excluded.segments \
        WHERE fp<>excluded.fp OR segments<>excluded.segments",
        params![sid, fp, data],
    )
    .map_err(sql_error)?;
    Ok(())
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

fn record(conn: &Connection, data: CacheObservation) -> Result<Option<Document>> {
    let sid = &data.session_id;
    let head = head_fp(conn, sid)?;
    if !data.advance_head && head.is_none() {
        return Ok(None);
    }
    let calls = recent(conn, sid, head.as_deref())?;
    let latest = match &head {
        Some(fp) => calls.iter().find(|row| row.fp == *fp),
        None => calls.first(),
    };
    let mut hashes = HashMap::new();
    let mut hash_prefix = |count: usize| {
        hashes
            .entry(count)
            .or_insert_with(|| {
                keys(
                    data.parts[..count]
                        .iter()
                        .map(|part| (part.label.as_str(), part.sha.as_str())),
                )
            })
            .clone()
    };
    let fp = hash_prefix(data.parts.len());
    let mut continues =
        |row: &CallRow| row.count <= data.parts.len() && row.fp == hash_prefix(row.count);
    let mut reference = calls.iter().find(|row| row.prompt > 0 && continues(row));
    let mut fork = None;
    if let Some(latest) = latest {
        let extends_latest = continues(latest);
        if !data.advance_head && extends_latest && latest.prompt > 0 {
            reference = Some(latest);
        }
        if !(extends_latest
            && (!data.advance_head
                || reference.is_none_or(|reference| latest.count >= reference.count)))
        {
            if let Some(snapshot) = load_head(conn, sid, &latest.fp)? {
                fork = make_fork(&snapshot, &data.parts, reference, latest);
            } else {
                tracing::warn!("cache ledger prefix snapshot is unavailable");
                reference = None;
            }
        }
    }
    let now = Local::now();
    let (prompt, cached) = (
        i64::try_from(data.prompt_tokens),
        i64::try_from(data.cached_tokens),
    );
    let (Ok(prompt), Ok(cached)) = (prompt, cached) else {
        return Err(GatewayError::new(
            ErrorKind::InvalidInput,
            "cache ledger token count exceeds SQLite integer range",
        ));
    };
    let (verdict, expected) = decide(
        reference,
        fork.as_ref(),
        latest.is_some(),
        cached,
        now.timestamp_millis(),
    );
    let fork = fork.as_ref();
    let src = fork.and_then(|fork| fork.source.as_ref());
    conn.execute("INSERT INTO cache_call(session_id,ts,ts_ms,fp,purpose,model,provider,prompt,cached,expected,ref_fp,verdict,segment_count,\
        fork_kind,fork_index,fork_label,fork_segments_affected,fork_tokens_lost,fork_sha_before,fork_sha_after,\
        fork_ref_ts,fork_src_path,fork_src_mtime,fork_src_size) VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)", params![
        sid, now.format("%Y-%m-%dT%H:%M:%S%.3f").to_string(), now.timestamp_millis(), fp, data.purpose, data.model, data.provider, prompt, cached, expected,
        reference.map(|reference| &reference.fp), verdict, data.parts.len() as i64, fork.map(|fork| &fork.kind), fork.map(|fork| fork.index as i64), fork.map(|fork| &fork.label),
        fork.map(|fork| fork.affected as i64), fork.and_then(|fork| fork.lost), fork.and_then(|fork| fork.before.as_ref()), fork.and_then(|fork| fork.after.as_ref()),
        fork.and_then(|fork| fork.ref_ts.as_ref()), src.map(|src| &src.path), src.and_then(|src| src.mtime.as_ref()), src.and_then(|src| src.size).and_then(|size| i64::try_from(size).ok()),
    ]).map_err(sql_error)?;
    if data.advance_head {
        save_head(conn, sid, &fp, &data.parts)?;
    }
    conn.execute("DELETE FROM cache_call WHERE session_id=?1 AND id<=(\
        SELECT id FROM cache_call WHERE session_id=?1 ORDER BY id DESC LIMIT 1 OFFSET ?2) AND id NOT IN (\
        SELECT id FROM cache_call WHERE session_id=?1 AND fp=(SELECT fp FROM cache_head WHERE session_id=?1) ORDER BY id DESC LIMIT 1)", params![sid, WINDOW]).map_err(sql_error)?;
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
