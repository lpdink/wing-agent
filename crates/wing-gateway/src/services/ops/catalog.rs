use std::{collections::HashSet, sync::Arc};

use chrono::{DateTime, NaiveDateTime};
use futures_util::StreamExt;
use rusqlite::{TransactionBehavior, params, params_from_iter};
use serde_json::Value;

use crate::boundary::{
    CancellationToken, Document, Result,
    storage::{Database, HistorySource, SessionStore, StorageArea, StoredSummary},
};

use super::{cancelled, query, sql, stamp};

const BATCH: usize = 128;
const INSERT: &str = "INSERT OR IGNORE INTO session_catalog (session_id, created_at_ms, created_ts,
    created_source, parent_session_id, forked_from, workspace, template_name, model_id)
    VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)";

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

pub struct Catalog {
    database: Arc<dyn Database>,
}

impl Catalog {
    pub(super) fn new(database: Arc<dyn Database>) -> Self {
        Self { database }
    }

    /// Called after creation or fork commits metadata. Duplicate registration preserves the original.
    pub async fn record(&self, entry: CatalogEntry, cancel: &CancellationToken) -> Result<bool> {
        Ok(self.write(vec![(entry, "create")], cancel).await? != 0)
    }

    pub async fn backfill(
        &self,
        stores: &[Arc<dyn SessionStore>],
        history: &dyn HistorySource,
        cancel: &CancellationToken,
    ) -> Result<usize> {
        let mut added = 0;
        let mut failure = None;
        for area in [StorageArea::Live, StorageArea::Archived] {
            for store in stores {
                cancelled(cancel)?;
                let summaries = match store.summaries(area, cancel.clone()).await {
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
                        if let Some(entry) = candidate(summary, history, cancel).await? {
                            entries.push(entry);
                        }
                    }
                    added += self.write(entries, cancel).await?;
                    tokio::task::yield_now().await;
                }
            }
        }
        if let Some(error) = failure {
            return Err(error);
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

    async fn write(
        &self,
        entries: Vec<(CatalogEntry, &'static str)>,
        cancel: &CancellationToken,
    ) -> Result<usize> {
        cancelled(cancel)?;
        if entries.is_empty() {
            return Ok(0);
        }
        query(self.database.as_ref(), cancel, move |conn| {
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(sql)?;
            let added = {
                let mut stmt = tx.prepare_cached(INSERT).map_err(sql)?;
                let mut added = 0;
                for (entry, source) in entries {
                    let (epoch, time) = stamp(entry.created_at);
                    added += stmt
                        .execute(params![
                            entry.session_id,
                            epoch,
                            time,
                            source,
                            entry.parent_session_id,
                            entry.forked_from,
                            entry.workspace,
                            entry.template_name,
                            entry.model_id
                        ])
                        .map_err(sql)?;
                }
                added
            };
            tx.commit().map_err(sql)?;
            Ok(added)
        })
        .await
    }
}

fn value(object: &Document, key: &str) -> Option<String> {
    object.get(key)?.as_str().map(str::to_owned)
}

fn parse_time(value: &Value) -> Option<NaiveDateTime> {
    let text = value.as_str()?;
    text.parse::<NaiveDateTime>().ok().or_else(|| {
        DateTime::parse_from_rfc3339(text)
            .ok()
            .map(|time| time.naive_local())
    })
}

async fn candidate(
    summary: StoredSummary,
    history: &dyn HistorySource,
    cancel: &CancellationToken,
) -> Result<Option<(CatalogEntry, &'static str)>> {
    let metadata = summary.metadata;
    let initial = metadata.get("creation").and_then(Value::as_object);
    let created = initial
        .and_then(|initial| parse_time(initial.get("created_at")?))
        .map(|at| (at, "create"));
    let id = &summary.session.id;
    let from_id = || {
        NaiveDateTime::parse_from_str(id.get(..15)?, "%Y%m%d-%H%M%S")
            .ok()
            .map(|at| (at, "id"))
    };
    let mut created = created.or_else(from_id);
    if created.is_none() && summary.session.area == StorageArea::Live {
        match log_time(history, id, cancel).await {
            Ok(time) => created = time.map(|at| (at, "log")),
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
    let Some((created_at, source)) =
        created.or_else(|| parse_time(metadata.get("last_interaction")?).map(|at| (at, "meta")))
    else {
        return Ok(None);
    };
    let initial = initial.unwrap_or(&metadata);
    let entry = CatalogEntry {
        created_at,
        parent_session_id: value(&metadata, "parent_session_id"),
        forked_from: value(&metadata, "forked_from"),
        workspace: value(initial, "workspace"),
        template_name: value(initial, "template_name"),
        model_id: value(initial, "model_id"),
        session_id: summary.session.id,
    };
    Ok(Some((entry, source)))
}

async fn log_time(
    history: &dyn HistorySource,
    id: &str,
    cancel: &CancellationToken,
) -> Result<Option<NaiveDateTime>> {
    let Some(mut reader) = history.open_reader(id, cancel).await? else {
        return Ok(None);
    };
    let first = reader.read(32 * 1024 * 1024, 1, cancel).await?;
    let record = first.lines.into_iter().next().and_then(|line| line.record);
    Ok(record.and_then(|record| {
        ["ts", "created_at"]
            .into_iter()
            .find_map(|key| parse_time(record.get(key)?))
    }))
}
