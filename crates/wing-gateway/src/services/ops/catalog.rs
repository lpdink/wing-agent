use std::{
    collections::HashSet,
    sync::{Arc, OnceLock},
};

use async_trait::async_trait;
use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime, SecondsFormat, Timelike};
use futures_util::StreamExt;
use rusqlite::{TransactionBehavior, params};
use serde_json::Value;

use crate::boundary::{
    CancellationToken, Document, ErrorKind, GatewayError, Result, ResultStream,
    storage::{Database, SessionStore, StorageArea, StoredSession, StoredSummary},
};

use crate::storage::{SessionBackend, Storage};

use super::{cancelled, query, sql, stamp};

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
    Confirmed(&'a dyn CatalogSource, &'a [Arc<dyn SessionStore>]),
    Store(&'a dyn SessionStore),
}

impl Source<'_> {
    async fn summaries(
        &self,
        area: StorageArea,
        cancel: CancellationToken,
    ) -> Result<ResultStream<StoredSummary>> {
        match self {
            Self::Confirmed(source, _) => source.confirmed_sessions(area, cancel).await,
            Self::Store(store) => store.summaries(area, cancel).await,
        }
    }
    async fn first_record(
        &self,
        session: &StoredSession,
        cancel: &CancellationToken,
    ) -> Result<Option<crate::boundary::storage::HistoryRecord>> {
        let store = match self {
            Self::Store(store) => *store,
            Self::Confirmed(_, stores) => {
                let mut selected = None;
                for store in *stores {
                    if let Some(current) = store.resolve(&session.id, cancel).await? {
                        if current.generation != session.generation || current.area != session.area
                        {
                            return Err(GatewayError::new(
                                ErrorKind::WriteUncertain,
                                "Catalog history generation changed during discovery.",
                            ));
                        }
                        selected = Some(store.as_ref());
                        break;
                    }
                }
                let Some(store) = selected else {
                    return Ok(None);
                };
                store
            }
        };
        let log = store.open_log(session, cancel).await?;
        log.first_record_for_catalog(cancel.clone()).await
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
        cancel: &CancellationToken,
    ) -> Result<usize> {
        self.backfill_from(self.confirmed.get().map(Arc::as_ref), stores, cancel)
            .await
    }

    pub(super) async fn backfill_from(
        &self,
        confirmed: Option<&dyn CatalogSource>,
        stores: &[Arc<dyn SessionStore>],
        cancel: &CancellationToken,
    ) -> Result<usize> {
        let sources = match confirmed {
            Some(source) => vec![Source::Confirmed(source, stores)],
            None => stores
                .iter()
                .map(|store| Source::Store(store.as_ref()))
                .collect(),
        };
        let mut known = self.known(cancel).await?;
        let mut entries = Vec::new();
        let mut failure = None;
        for area in [StorageArea::Live, StorageArea::Archived] {
            for source in &sources {
                cancelled(cancel)?;
                let mut summaries = match source.summaries(area, cancel.clone()).await {
                    Ok(summaries) => summaries,
                    Err(error) => {
                        tracing::warn!(?area, ?error, "catalog could not list sessions");
                        failure = Some(error);
                        continue;
                    }
                };
                while let Some(summary) = summaries.next().await {
                    cancelled(cancel)?;
                    let summary = match summary {
                        Ok(summary) => summary,
                        Err(error) => {
                            tracing::warn!(
                                ?area,
                                ?error,
                                "catalog could not read a session summary"
                            );
                            failure = Some(error);
                            continue;
                        }
                    };
                    if known.contains(&summary.session.id) {
                        continue;
                    }
                    // An ordinary summary can see a fork after rename but before directory sync.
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
                    match candidate(summary, source, cancel).await {
                        Ok(Some(entry)) => {
                            known.insert(entry.entry.session_id.clone());
                            entries.push(entry);
                        }
                        Ok(None) => {}
                        Err(error) => {
                            cancelled(cancel)?;
                            tracing::warn!(?error, "catalog could not resolve creation evidence");
                            failure = Some(error);
                        }
                    }
                }
            }
        }
        let added = self.write(entries, cancel).await?;
        if let Some(error) = failure {
            return Err(error);
        }
        if added != 0 {
            tracing::info!("session_catalog: backfilled {added} session row(s)");
        }
        Ok(added)
    }

    async fn known(&self, cancel: &CancellationToken) -> Result<HashSet<String>> {
        query(self.database.as_ref(), cancel, move |conn| {
            let mut statement = conn
                .prepare_cached("SELECT session_id FROM session_catalog")
                .map_err(sql)?;
            statement
                .query_map([], |row| row.get(0))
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
    source: &Source<'_>,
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
        match log_time(source, &summary.session, cancel).await {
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
    source: &Source<'_>,
    session: &StoredSession,
    cancel: &CancellationToken,
) -> Result<Option<CatalogTime>> {
    let record = source.first_record(session, cancel).await?;
    Ok(record.and_then(|record| {
        ["ts", "created_at"]
            .into_iter()
            .find_map(|key| parse_time(record.get(key)?))
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::boundary::config::Paths;

    async fn storage(root: &std::path::Path, stop: &CancellationToken) -> Storage {
        crate::storage::open(
            Paths {
                core: root.join("core"),
                sessions: root.join("sessions"),
            },
            stop.clone(),
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn catalog_uses_ordinary_history_beyond_trace_limits_and_at_unterminated_eof() {
        let temp = tempfile::tempdir().unwrap();
        let stop = CancellationToken::new();
        let storage = storage(temp.path(), &stop).await;
        for (id, prefix, suffix) in [
            (
                "undated-legacy",
                "\n".repeat(256 * 128 + 1) + &" ".repeat(32 * 1024 * 1024),
                "\n",
            ),
            ("unterminated-legacy", String::new(), ""),
        ] {
            let session = temp.path().join("sessions").join(id);
            std::fs::create_dir_all(&session).unwrap();
            std::fs::write(
                session.join("metadata.json"),
                r#"{"last_interaction":"2026-02-01T01:00:00"}"#,
            )
            .unwrap();
            std::fs::write(
                session.join("history.jsonl"),
                format!("{prefix}{{\"ts\":\"2026-01-02T03:04:05\"}}{suffix}"),
            )
            .unwrap();
        }
        let catalog = Catalog::new(storage.db.clone());
        let stores = [storage.file.clone(), storage.memory.clone()];
        assert_eq!(
            catalog
                .backfill_from(Some(&storage), &stores, &stop)
                .await
                .unwrap(),
            2
        );
        let conn = rusqlite::Connection::open(temp.path().join("core/wing.db")).unwrap();
        for id in ["undated-legacy", "unterminated-legacy"] {
            let row: (String, String) = conn
                .query_row(
                    "SELECT created_source, created_ts FROM session_catalog WHERE session_id = ?",
                    [id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            assert_eq!(row, ("log".into(), "2026-01-02T03:04:05".into()));
        }
        drop(conn);
        storage.shutdown.shutdown().await.unwrap();
    }

    struct BulkCatalog;

    #[async_trait]
    impl CatalogSource for BulkCatalog {
        async fn confirmed_sessions(
            &self,
            area: StorageArea,
            cancel: CancellationToken,
        ) -> Result<ResultStream<StoredSummary>> {
            cancelled(&cancel)?;
            let count = if area == StorageArea::Live { 129 } else { 0 };
            Ok(Box::pin(futures_util::stream::iter((0..count).map(
                move |index| {
                    Ok(StoredSummary {
                        session: StoredSession {
                            id: format!("child-{index:03}"),
                            area,
                            generation: 1,
                        },
                        metadata: serde_json::from_value(serde_json::json!({
                            "creation":{"created_at":"2026-02-01T01:00:00"},
                            "parent_session_id":"parent"
                        }))
                        .unwrap(),
                        first_user_message: None,
                    })
                },
            ))))
        }
    }

    #[tokio::test]
    async fn later_database_failure_rolls_back_the_entire_catalog_backfill() {
        use crate::services::ops::usage;

        let temp = tempfile::tempdir().unwrap();
        let stop = CancellationToken::new();
        let storage = storage(temp.path(), &stop).await;
        let catalog = Catalog::new(storage.db.clone());
        let mut conn = rusqlite::Connection::open(temp.path().join("core/wing.db")).unwrap();
        conn.execute_batch(
            "INSERT INTO audit_user_message(ts_ms, ts, session_id, sender_kind)
             VALUES (1769918706654,'2026-02-01T04:05:06.654321','child-000','user');
             CREATE TRIGGER reject_later_catalog BEFORE INSERT ON session_catalog
             WHEN NEW.session_id = 'child-128' BEGIN SELECT RAISE(ABORT, 'late failure'); END;",
        )
        .unwrap();
        assert!(
            catalog
                .backfill_from(Some(&BulkCatalog), &[], &stop)
                .await
                .is_err()
        );
        let count = |conn: &rusqlite::Connection| {
            conn.query_row("SELECT COUNT(*) FROM session_catalog", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap()
        };
        let agent_messages = |conn: &mut rusqlite::Connection| {
            let request = usage::Query::parse(Some("since=all&group_by=origin".into()))
                .unwrap()
                .validate()
                .unwrap();
            let report =
                serde_json::to_value(usage::report(conn, request, &Document::new()).unwrap())
                    .unwrap();
            report["rows"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["key"] == "agents")
                .unwrap()["user_messages"]
                .clone()
        };
        assert_eq!(count(&conn), 0);
        assert_eq!(agent_messages(&mut conn), 0);
        conn.execute_batch("DROP TRIGGER reject_later_catalog")
            .unwrap();
        assert_eq!(
            catalog
                .backfill_from(Some(&BulkCatalog), &[], &stop)
                .await
                .unwrap(),
            129
        );
        assert_eq!(count(&conn), 129);
        assert_eq!(agent_messages(&mut conn), 1);
        drop(conn);
        storage.shutdown.shutdown().await.unwrap();
    }
}
