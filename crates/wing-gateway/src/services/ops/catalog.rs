use std::{
    collections::HashSet,
    sync::{Arc, OnceLock},
};

use async_trait::async_trait;
use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime, SecondsFormat, Timelike};
use futures_util::StreamExt;
use rusqlite::{TransactionBehavior, params, params_from_iter};
use serde_json::Value;

use crate::boundary::{
    CancellationToken, Document, ErrorKind, GatewayError, Result, ResultStream,
    storage::{Database, HistorySource, SessionStore, StorageArea, StoredSummary},
};

use crate::storage::{SessionBackend, Storage};

use super::{cancelled, query, sql, stamp};

const BATCH: usize = 128;
const HISTORY_PAGE_BYTES: usize = 128 * 1024;
const INSERT: &str = "INSERT INTO session_catalog (session_id, created_at_ms, created_ts,
    created_source, parent_session_id, forked_from, workspace, template_name, model_id)
    VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?) ON CONFLICT (session_id) DO NOTHING";

#[derive(Debug)]
pub struct CatalogEntry {
    pub session_id: String,
    pub created_at: NaiveDateTime,
    pub parent_session_id: Option<String>,
    pub forked_from: Option<String>,
    pub workspace: Option<String>,
    pub template_name: Option<String>,
    pub model_id: Option<String>,
}

struct CatalogRow {
    entry: CatalogEntry,
    source: &'static str,
    time: CatalogTime,
}

#[derive(Clone, Copy)]
enum CatalogTime {
    Local(NaiveDateTime),
    Offset(DateTime<FixedOffset>),
}

impl CatalogTime {
    fn local(self) -> NaiveDateTime {
        match self {
            Self::Local(time) => time,
            Self::Offset(time) => time.naive_local(),
        }
    }

    fn stamp(self) -> (i64, String) {
        match self {
            Self::Local(time) => stamp(time),
            Self::Offset(time) => {
                let precision = if time.nanosecond() / 1000 == 0 {
                    SecondsFormat::Secs
                } else {
                    SecondsFormat::Micros
                };
                (
                    time.timestamp_micros() / 1000,
                    time.to_rfc3339_opts(precision, false),
                )
            }
        }
    }
}

/// Enumerates committed session metadata, including empty sessions, independently of UI listing filters.
#[async_trait]
pub trait CatalogSource: Send + Sync {
    /// Exclude uncommitted creations, staged forks, and unresolved storage generations.
    async fn confirmed_sessions(
        &self,
        area: StorageArea,
        cancel: CancellationToken,
    ) -> Result<ResultStream<StoredSummary>>;
}

#[async_trait]
impl CatalogSource for Storage {
    async fn confirmed_sessions(
        &self,
        area: StorageArea,
        cancel: CancellationToken,
    ) -> Result<ResultStream<StoredSummary>> {
        cancelled(&cancel)?;
        let as_stream = |result| match result {
            Ok(stream) => stream,
            Err(error) => Box::pin(futures_util::stream::iter([Err(error)])) as ResultStream<_>,
        };
        let file = as_stream(
            self.creations(SessionBackend::File, area, cancel.clone())
                .await,
        );
        if area == StorageArea::Archived {
            return Ok(file);
        }
        let memory = as_stream(self.creations(SessionBackend::Memory, area, cancel).await);
        Ok(Box::pin(file.chain(memory)))
    }
}

enum Source<'a> {
    Confirmed(&'a dyn CatalogSource),
    Store(&'a dyn SessionStore),
}

impl Source<'_> {
    async fn summaries(
        &self,
        area: StorageArea,
        cancel: CancellationToken,
    ) -> Result<ResultStream<StoredSummary>> {
        match self {
            Self::Confirmed(source) => source.confirmed_sessions(area, cancel).await,
            Self::Store(store) => store.summaries(area, cancel).await,
        }
    }
}

pub struct Catalog {
    database: Arc<dyn Database>,
    confirmed: OnceLock<Arc<dyn CatalogSource>>,
}

impl Catalog {
    pub(super) fn new(database: Arc<dyn Database>) -> Self {
        Self {
            database,
            confirmed: OnceLock::new(),
        }
    }

    /// Bind the storage owner's confirmed enumeration before starting maintenance.
    pub fn bind_source(&self, source: Arc<dyn CatalogSource>) -> Result<()> {
        self.confirmed
            .set(source)
            .map_err(|_| GatewayError::new(ErrorKind::Conflict, "catalog source already bound"))
    }

    /// Called after creation or fork commits metadata. Duplicate registration preserves the original.
    pub async fn record(&self, entry: CatalogEntry, cancel: &CancellationToken) -> Result<bool> {
        let row = CatalogRow {
            time: CatalogTime::Local(entry.created_at),
            entry,
            source: "create",
        };
        Ok(self.write(vec![row], cancel).await? != 0)
    }

    /// Record the creation snapshot of a session or fork whose publication is confirmed by storage.
    pub async fn record_confirmed_creation(
        &self,
        id: String,
        metadata: &Document,
        cancel: &CancellationToken,
    ) -> Result<bool> {
        cancelled(cancel)?;
        let time = creation_time(metadata).ok_or_else(|| {
            GatewayError::new(
                ErrorKind::InvalidInput,
                "invalid catalog creation timestamp",
            )
        })?;
        let row = catalog_row(id, metadata, time, "create");
        Ok(self.write(vec![row], cancel).await? != 0)
    }

    pub async fn backfill(
        &self,
        stores: &[Arc<dyn SessionStore>],
        history: &dyn HistorySource,
        cancel: &CancellationToken,
    ) -> Result<usize> {
        self.backfill_from(
            self.confirmed.get().map(Arc::as_ref),
            stores,
            history,
            cancel,
        )
        .await
    }

    pub(super) async fn backfill_from(
        &self,
        confirmed: Option<&dyn CatalogSource>,
        stores: &[Arc<dyn SessionStore>],
        history: &dyn HistorySource,
        cancel: &CancellationToken,
    ) -> Result<usize> {
        let sources = match confirmed {
            Some(source) => vec![Source::Confirmed(source)],
            None => stores
                .iter()
                .map(|store| Source::Store(store.as_ref()))
                .collect(),
        };
        let mut added = 0;
        let mut failure = None;
        for area in [StorageArea::Live, StorageArea::Archived] {
            for source in &sources {
                cancelled(cancel)?;
                let summaries = match source.summaries(area, cancel.clone()).await {
                    Ok(summaries) => summaries,
                    Err(error) => {
                        tracing::warn!(?area, ?error, "catalog could not list sessions");
                        failure = Some(error);
                        continue;
                    }
                };
                let mut pages = summaries.ready_chunks(BATCH);
                while let Some(page) = pages.next().await {
                    cancelled(cancel)?;
                    let mut candidates = Vec::with_capacity(page.len());
                    for summary in page {
                        match summary {
                            Ok(summary) => candidates.push(summary),
                            Err(error) => {
                                tracing::warn!(
                                    ?area,
                                    ?error,
                                    "catalog could not read a session summary"
                                );
                                failure = Some(error);
                            }
                        }
                    }
                    if candidates.is_empty() {
                        continue;
                    }
                    let known = self
                        .known(
                            candidates.iter().map(|c| c.session.id.clone()).collect(),
                            cancel,
                        )
                        .await?;
                    let mut entries = Vec::with_capacity(candidates.len());
                    for summary in candidates {
                        if known.contains(&summary.session.id) {
                            continue;
                        }
                        // The ordinary summary can see a fork after rename but before directory sync.
                        if matches!(source, Source::Store(_))
                            && summary
                                .metadata
                                .get("forked_from")
                                .is_some_and(Value::is_string)
                        {
                            failure.get_or_insert_with(|| {
                                GatewayError::new(
                                    ErrorKind::Unavailable,
                                    "catalog fork backfill requires confirmed storage enumeration",
                                )
                            });
                            continue;
                        }
                        match candidate(summary, history, cancel).await {
                            Ok(Some(entry)) => entries.push(entry),
                            Ok(None) => {}
                            Err(error) => {
                                cancelled(cancel)?;
                                tracing::warn!(
                                    ?error,
                                    "catalog could not resolve creation evidence"
                                );
                                failure = Some(error);
                            }
                        }
                    }
                    added += self.write(entries, cancel).await?;
                    tokio::task::yield_now().await;
                }
            }
        }
        cancelled(cancel)?;
        if let Some(error) = failure {
            return Err(error);
        }
        if added != 0 {
            tracing::info!("session_catalog: backfilled {added} session row(s)");
        }
        Ok(added)
    }

    async fn known(&self, ids: Vec<String>, cancel: &CancellationToken) -> Result<HashSet<String>> {
        query(self.database.as_ref(), cancel, move |conn| {
            let placeholders = vec!["?"; ids.len()].join(",");
            let mut statement = conn
                .prepare_cached(&format!(
                    "SELECT session_id FROM session_catalog
                WHERE session_id IN ({placeholders})"
                ))
                .map_err(sql)?;
            statement
                .query_map(params_from_iter(ids), |row| row.get(0))
                .map_err(sql)?
                .collect::<rusqlite::Result<_>>()
                .map_err(sql)
        })
        .await
    }

    async fn write(&self, entries: Vec<CatalogRow>, cancel: &CancellationToken) -> Result<usize> {
        cancelled(cancel)?;
        if entries.is_empty() {
            return Ok(0);
        }
        let cancel_on_start = cancel.clone();
        query(self.database.as_ref(), cancel, move |conn| {
            cancelled(&cancel_on_start)?;
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sql)?;
            let write = || {
                let mut stmt = tx.prepare_cached(INSERT)?;
                let mut added = 0;
                for CatalogRow {
                    entry,
                    source,
                    time,
                } in entries
                {
                    let (epoch, time) = time.stamp();
                    let changed = stmt.execute(params![
                        entry.session_id,
                        epoch,
                        time,
                        source,
                        entry.parent_session_id,
                        entry.forked_from,
                        entry.workspace,
                        entry.template_name,
                        entry.model_id
                    ])?;
                    if changed == 0 {
                        let present: bool = tx.query_row(
                            "SELECT EXISTS(SELECT 1 FROM session_catalog WHERE session_id = ?)",
                            [&entry.session_id],
                            |row| row.get(0),
                        )?;
                        if !present {
                            return Err(rusqlite::Error::StatementChangedRows(changed));
                        }
                    }
                    added += changed;
                }
                Ok(added)
            };
            let added = match write() {
                Ok(added) => added,
                Err(error) => return Err(super::abort_write(tx, error)?),
            };
            super::commit_write(tx)?;
            Ok(added)
        })
        .await
    }
}

fn value(object: &Document, key: &str) -> Option<String> {
    object.get(key)?.as_str().map(str::to_owned)
}

fn parse_time(value: &Value) -> Option<CatalogTime> {
    let text = value.as_str()?;
    if let Ok(time) = DateTime::parse_from_rfc3339(text) {
        return Some(CatalogTime::Offset(time));
    }
    text.parse::<NaiveDateTime>()
        .ok()
        .or_else(|| text.parse::<NaiveDate>().ok()?.and_hms_opt(0, 0, 0))
        .map(CatalogTime::Local)
}

async fn candidate(
    summary: StoredSummary,
    history: &dyn HistorySource,
    cancel: &CancellationToken,
) -> Result<Option<CatalogRow>> {
    let metadata = summary.metadata;
    let created = creation_time(&metadata).map(|at| (at, "create"));
    let id = &summary.session.id;
    let from_id = || {
        NaiveDateTime::parse_from_str(id.get(..15)?, "%Y%m%d-%H%M%S")
            .ok()
            .map(|at| (CatalogTime::Local(at), "id"))
    };
    let mut created = created.or_else(from_id);
    if created.is_none() && summary.session.area == StorageArea::Live {
        match log_time(history, id, cancel).await {
            Ok(time) => created = time.map(|at| (at, "log")),
            Err(error)
                if matches!(
                    error.kind,
                    ErrorKind::WriteUncertain
                        | ErrorKind::HistoryChanged
                        | ErrorKind::HistoryShrank
                ) =>
            {
                return Err(error);
            }
            Err(error) => {
                cancelled(cancel)?;
                tracing::warn!(
                    session_id = id,
                    ?error,
                    "catalog could not read the first history record"
                );
            }
        }
    }
    let Some((time, source)) =
        created.or_else(|| parse_time(metadata.get("last_interaction")?).map(|at| (at, "meta")))
    else {
        return Ok(None);
    };
    Ok(Some(catalog_row(
        summary.session.id,
        &metadata,
        time,
        source,
    )))
}

fn creation_time(metadata: &Document) -> Option<CatalogTime> {
    parse_time(metadata.get("creation")?.get("created_at")?)
}

fn catalog_row(
    session_id: String,
    metadata: &Document,
    time: CatalogTime,
    source: &'static str,
) -> CatalogRow {
    let initial = metadata
        .get("creation")
        .and_then(Value::as_object)
        .unwrap_or(metadata);
    CatalogRow {
        entry: CatalogEntry {
            created_at: time.local(),
            parent_session_id: value(metadata, "parent_session_id"),
            forked_from: value(metadata, "forked_from"),
            workspace: value(initial, "workspace"),
            template_name: value(initial, "template_name"),
            model_id: value(initial, "model_id"),
            session_id,
        },
        source,
        time,
    }
}

async fn log_time(
    history: &dyn HistorySource,
    id: &str,
    cancel: &CancellationToken,
) -> Result<Option<CatalogTime>> {
    let Some(mut reader) = history.open_reader(id, cancel).await? else {
        return Ok(None);
    };
    loop {
        cancelled(cancel)?;
        let batch = reader.read(HISTORY_PAGE_BYTES, BATCH, cancel).await?;
        if let Some(record) = batch.lines.into_iter().find_map(|line| line.record) {
            return Ok(["ts", "created_at"]
                .into_iter()
                .find_map(|key| parse_time(record.get(key)?)));
        }
        if batch.eof {
            return Ok(None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::boundary::config::Paths;

    #[tokio::test]
    async fn catalog_timestamp_follows_more_than_256_pages_of_empty_history_lines() {
        let temp = tempfile::tempdir().unwrap();
        let paths = Paths {
            core: temp.path().join("core"),
            sessions: temp.path().join("sessions"),
        };
        let stop = CancellationToken::new();
        let session = paths.sessions.join("undated-legacy");
        let storage = crate::storage::open(paths, stop.clone()).await.unwrap();
        std::fs::create_dir_all(&session).unwrap();
        std::fs::write(session.join("metadata.json"), "{}").unwrap();
        let mut history = "\n".repeat(256 * BATCH + 1);
        history.push_str("{\"ts\":\"2026-01-02T03:04:05\"}\n");
        std::fs::write(session.join("history.jsonl"), history).unwrap();
        let found = log_time(storage.history.as_ref(), "undated-legacy", &stop)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(found.local().to_string(), "2026-01-02 03:04:05");
        storage.shutdown.shutdown().await.unwrap();
    }
}
