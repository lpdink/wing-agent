use std::{
    collections::{HashMap, HashSet},
    fs,
    path::Path,
};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::boundary::storage::{StorageArea, StoredSession, StoredSummary};
use crate::boundary::{CancellationToken, Document, ErrorKind, Result, ResultStream};

use super::{Store, archive_title, content_on_disk, disk, listed, scan};

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ArchiveEntry {
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub template_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_interaction: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archived_at: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub provider_name: Option<String>,
}

pub struct SessionPresence {
    pub live: Option<StoredSession>,
    pub archived: Option<StoredSession>,
    pub archivable: bool,
}

pub struct SessionSummary {
    pub stored: StoredSummary,
    pub archived_at: Option<String>,
}

const LIMIT: u64 = 64 * 1024 * 1024;

struct Index {
    entries: Vec<ArchiveEntry>,
    bytes: Option<Vec<u8>>,
    dirty: bool,
}

fn read(root: &Path) -> Result<Index> {
    use std::io::Read;
    let Some(file) = disk::regular(&root.join("index.json"), false)? else {
        return Ok(Index {
            entries: Vec::new(),
            bytes: None,
            dirty: false,
        });
    };
    if file.metadata().map_err(disk::io)?.len() > LIMIT {
        return Err(index_too_large());
    }
    let mut bytes = Vec::new();
    file.take(LIMIT + 1)
        .read_to_end(&mut bytes)
        .map_err(disk::io)?;
    if bytes.len() as u64 > LIMIT {
        return Err(index_too_large());
    }
    let mut entries = Vec::new();
    let (dirty, malformed) = match serde_json::from_slice::<Document>(&bytes)
        .ok()
        .and_then(|mut record| record.remove("sessions"))
    {
        Some(Value::Array(rows)) => {
            let count = rows.len();
            entries.extend(
                rows.into_iter()
                    .filter_map(|row| serde_json::from_value::<ArchiveEntry>(row).ok())
                    .filter(|row| disk::valid_id(&row.id)),
            );
            (entries.len() != count, false)
        }
        _ => (true, true),
    };
    if dirty {
        tracing::warn!(malformed, path = %root.display(), "archive index has invalid entries; reconciling");
    }
    Ok(Index {
        entries,
        bytes: Some(bytes),
        dirty,
    })
}

fn index_too_large() -> crate::boundary::GatewayError {
    crate::boundary::GatewayError::new(
        ErrorKind::Overloaded,
        "archive index exceeds its size budget",
    )
}

fn write(root: &Path, rows: &[ArchiveEntry]) -> Result<()> {
    #[derive(Serialize)]
    struct Catalog<'a> {
        sessions: &'a [ArchiveEntry],
    }
    let data = serde_json::to_vec(&Catalog { sessions: rows })
        .map_err(|_| disk::invalid("archive index cannot be encoded"))?;
    if data.len() as u64 > LIMIT {
        return Err(crate::boundary::GatewayError::new(
            ErrorKind::Overloaded,
            "archive index exceeds write budget",
        ));
    }
    disk::atomic(&root.join("index.json"), &data)
}

fn names(root: &Path) -> Result<Vec<String>> {
    let Some(entries) = disk::directory_entries(root)? else {
        return Ok(Vec::new());
    };
    let mut ids = Vec::new();
    for entry in entries {
        let entry = entry.map_err(disk::io)?;
        if let Ok(id) = entry.file_name().into_string()
            && disk::valid_id(&id)
            && entry.file_type().map_err(disk::io)?.is_dir()
        {
            ids.push(id);
        }
    }
    Ok(ids)
}

fn canonical(root: &Path, id: &str) -> Result<Option<String>> {
    if !disk::valid_id(id) {
        return Ok(None);
    }
    let path = root.join(id);
    let Some(metadata) = disk::optional(fs::symlink_metadata(&path))?.filter(|info| info.is_dir())
    else {
        return Ok(None);
    };
    disk::actual_name(&path, &metadata).map(Some)
}

pub(super) fn entry(
    metadata: &Document,
    id: &str,
    title: Option<String>,
    archived_at: Option<String>,
) -> ArchiveEntry {
    let string = |key| metadata.get(key).and_then(Value::as_str).map(str::to_owned);
    let tags = metadata
        .get("tags")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    ArchiveEntry {
        id: id.into(),
        name: string("session_name")
            .filter(|name| !name.is_empty())
            .or(title),
        workspace: string("workspace"),
        template_name: string("template_name"),
        last_interaction: string("last_interaction"),
        archived_at,
        tags,
        model_id: string("model_id"),
        model_name: string("model_name"),
        provider_name: string("provider_name"),
    }
}

const STAMP: &str = ".archive-index-time";

pub(super) fn put_stamp(path: &Path, timestamp: &str) -> Result<()> {
    disk::atomic(&path.join(STAMP), timestamp.as_bytes())?;
    disk::sync_directory(path)
}

fn stamp(path: &Path) -> Result<Option<String>> {
    use std::io::Read;
    let Some(file) = disk::regular(&path.join(STAMP), false)? else {
        return Ok(None);
    };
    let mut value = String::new();
    file.take(27).read_to_string(&mut value).map_err(disk::io)?;
    if chrono::NaiveDateTime::parse_from_str(&value, "%Y-%m-%dT%H:%M:%S%.6f").is_err() {
        return Err(disk::changed("invalid archive directory timestamp"));
    }
    Ok(Some(value))
}

fn archive_time(stamp: Option<&str>, indexed: Option<&str>) -> Option<String> {
    let indexed = indexed?;
    if let Some(own) = stamp
        && indexed != own
        && (indexed < own
            || chrono::NaiveDateTime::parse_from_str(indexed, "%Y-%m-%dT%H:%M:%S%.f").is_err())
    {
        return None;
    }
    Some(indexed.to_owned())
}

impl Store {
    async fn index_guard(
        &self,
        cancel: &CancellationToken,
    ) -> Result<(
        tokio::sync::OwnedSemaphorePermit,
        tokio::sync::OwnedMutexGuard<()>,
    )> {
        let slot = self
            .index_slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| super::overloaded())?;
        let index = self.archive_index.clone();
        let guard = tokio::select! {
            biased;
            _ = self.jobs.stop.cancelled() => return Err(super::cancelled()),
            _ = cancel.cancelled() => return Err(super::cancelled()),
            guard = index.lock_owned() => guard,
        };
        Ok((slot, guard))
    }

    pub(super) async fn update_archive_index(
        &self,
        id: &str,
        new: Option<ArchiveEntry>,
        cancel: &CancellationToken,
    ) {
        let Some(root) = self.area(StorageArea::Archived) else {
            return;
        };
        let name = id.to_owned();
        let updated = async {
            let guard = self.index_guard(cancel).await?;
            self.jobs
                .background(cancel, move || {
                    let _guard = guard;
                    let path = root.join(&name);
                    let exists = disk::directory(&path)?.is_some();
                    if match &new {
                        Some(entry) => !exists || stamp(&path)? != entry.archived_at,
                        None => exists,
                    } {
                        return Ok(());
                    }
                    let mut current = read(&root)?;
                    let before = current.entries.len();
                    current.entries.retain(|row| row.id != name);
                    if let Some(new) = new {
                        current.entries.push(new);
                    } else if current.entries.len() == before {
                        return Ok(());
                    }
                    write(&root, &current.entries).and_then(|()| disk::sync_directory(&root))
                })
                .await
        }
        .await;
        if let Err(error) = updated {
            tracing::warn!(%error, session_id = %id, "archive moved but its index update failed");
        }
    }

    pub async fn archive_entries(&self, cancel: &CancellationToken) -> Result<Vec<ArchiveEntry>> {
        let Some(root) = self.area(StorageArea::Archived) else {
            return Ok(Vec::new());
        };
        for _ in 0..4 {
            let started = self.moves.revision.load(super::Ordering::SeqCst);
            let guard = self.index_guard(cancel).await?;
            let directory = root.clone();
            let (mut entries, missing, mut dirty, bytes) = self
                .jobs
                .background(cancel, move || {
                    let _guard = guard;
                    let current = read(&directory)?;
                    let ids = names(&directory)?;
                    let real: HashSet<_> = ids.iter().collect();
                    let mut dirty = current.dirty;
                    let mut exact = HashMap::new();
                    let mut aliases = Vec::new();
                    for row in current.entries {
                        if real.contains(&row.id) {
                            let id = row.id.clone();
                            dirty |= exact.insert(id, row).is_some();
                        } else {
                            aliases.push(row);
                        }
                    }
                    for mut row in aliases {
                        dirty = true;
                        if let Some(real_id) = canonical(&directory, &row.id)?
                            && real.contains(&real_id)
                            && !exact.contains_key(&real_id)
                        {
                            row.id = real_id.clone();
                            exact.insert(real_id, row);
                        }
                    }
                    let mut entries = Vec::new();
                    let mut missing = Vec::new();
                    for id in ids {
                        let row = exact.remove(&id);
                        let stamp = stamp(&directory.join(&id))?;
                        let time = archive_time(
                            stamp.as_deref(),
                            row.as_ref().and_then(|r| r.archived_at.as_deref()),
                        );
                        if row.as_ref().is_some_and(|entry| {
                            entry.archived_at == time && (time.is_some() || stamp.is_none())
                        }) {
                            entries.extend(row);
                        } else {
                            missing.push((id, row, time));
                        }
                    }
                    Ok((entries, missing, dirty, current.bytes))
                })
                .await?;
            for (id, indexed, time) in missing {
                if let Some(summary) = self
                    .summary_id(&id, StorageArea::Archived, None, cancel)
                    .await?
                {
                    let current = entry(
                        &summary.stored.metadata,
                        &id,
                        summary.stored.first_user_message,
                        time,
                    );
                    dirty |= indexed.as_ref() != Some(&current);
                    entries.push(current);
                } else {
                    dirty |= indexed.is_some();
                }
            }
            let store = self.clone();
            let directory = root.clone();
            let guard = self.index_guard(cancel).await?;
            let (entries, settled) = self
                .jobs
                .background(cancel, move || {
                    let _guard = guard;
                    if !store.moves.unchanged(started) {
                        return Ok((entries, false));
                    }
                    if dirty && (!entries.is_empty() || bytes.is_some()) {
                        if read(&directory)?.bytes != bytes {
                            return Ok((entries, false));
                        }
                        if let Err(error) = write(&directory, &entries)
                            .and_then(|()| disk::sync_directory(&directory))
                        {
                            tracing::warn!(%error, "archive index healing could not be persisted");
                        }
                    }
                    Ok((entries, true))
                })
                .await?;
            if settled {
                return Ok(entries);
            }
        }
        Err(super::overloaded())
    }

    pub(super) async fn archived_summaries(
        &self,
        cancel: CancellationToken,
    ) -> Result<ResultStream<StoredSummary>> {
        let root = self.area(StorageArea::Archived).expect("file archive");
        let blocked = self
            .jobs
            .background(&cancel, move || {
                Ok(disk::optional(fs::symlink_metadata(root))?.is_some_and(|info| info.is_file()))
            })
            .await?;
        if blocked {
            return Ok(Box::pin(futures_util::stream::empty()));
        }
        let entries = self.archive_entries(&cancel).await?;
        let store = self.clone();
        Ok(Box::pin(async_stream::try_stream! {
            for row in entries {
                if let Some(mut summary) = store.summary_id(&row.id, StorageArea::Archived, None, &cancel).await? {
                    summary.stored.metadata.remove("archived_at");
                    if let Some(time) = row.archived_at {
                        summary.stored.metadata.insert("archived_at".into(), time.into());
                    }
                    yield summary.stored;
                }
            }
        }))
    }

    pub async fn presence(&self, id: &str, cancel: &CancellationToken) -> Result<SessionPresence> {
        let absent = SessionPresence {
            live: None,
            archived: None,
            archivable: false,
        };
        let Some(id) = self.canonical(id, cancel).await? else {
            return Ok(absent);
        };
        let name = id.clone();
        let owner = self.clone();
        let mut presence = self
            .at(&id, cancel, move |state| {
                let mut presence = absent;
                if state.stage.is_some() {
                    return Ok(presence);
                }
                if owner.root.is_none() {
                    presence.live = owner.resolved_at(state, &name)?;
                    return Ok(presence);
                }
                if let Some((path, info)) = owner.owned_dir(&name, StorageArea::Live)? {
                    let metadata = disk::json_object(&path.join(disk::METADATA))?;
                    presence.archivable = content_on_disk(&path, metadata.as_ref())?;
                    presence.live =
                        Some(owner.stamp(state, &name, StorageArea::Live, disk::entry_id(&info)));
                }
                Ok(presence)
            })
            .await?;
        if let Some(root) = self.area(StorageArea::Archived) {
            let requested = id.to_owned();
            if let Some(name) = self
                .jobs
                .background(cancel, move || canonical(&root, &requested))
                .await?
            {
                let owner = self.clone();
                let actual = name.clone();
                presence.archived = self
                    .at(&name, cancel, move |state| {
                        Ok(owner
                            .owned_dir(&actual, StorageArea::Archived)?
                            .map(|(_, info)| {
                                owner.stamp(
                                    state,
                                    &actual,
                                    StorageArea::Archived,
                                    disk::entry_id(&info),
                                )
                            }))
                    })
                    .await?;
            }
        }
        Ok(presence)
    }

    pub async fn summary(
        &self,
        session: &StoredSession,
        cancel: &CancellationToken,
    ) -> Result<Option<SessionSummary>> {
        if !disk::valid_id(&session.id) {
            return Ok(None);
        }
        self.summary_id(&session.id, session.area, Some(session.generation), cancel)
            .await
    }

    pub(super) async fn summary_id(
        &self,
        id: &str,
        area: StorageArea,
        generation: Option<u64>,
        cancel: &CancellationToken,
    ) -> Result<Option<SessionSummary>> {
        let owner = self.clone();
        let name = id.to_owned();
        let scoped = self
            .at(id, cancel, move |state| {
                if state.stage.is_some() {
                    return Ok(None);
                }
                if owner.root.is_none() {
                    if area == StorageArea::Archived
                        || (!listed(state.memory.metadata.as_ref()) && state.memory.log.is_empty())
                    {
                        return Ok(None);
                    }
                    let metadata = state.memory.metadata.clone().unwrap_or_default();
                    let first_user_message = if metadata
                        .get("session_name")
                        .and_then(Value::as_str)
                        .is_none_or(str::is_empty)
                    {
                        disk::title(state.memory.log.iter().map(|record| (**record).clone()))
                    } else {
                        None
                    };
                    let session = owner.stamp(state, &name, area, String::new());
                    check_generation(generation, &session)?;
                    return Ok(Some((
                        StoredSummary {
                            session,
                            metadata,
                            first_user_message,
                        },
                        None,
                        None,
                    )));
                }
                let Some((path, info)) = owner.owned_dir(&name, area)? else {
                    return Ok(None);
                };
                let session = owner.stamp(state, &name, area, disk::entry_id(&info));
                check_generation(generation, &session)?;
                let metadata = disk::json_object(&path.join(disk::METADATA))?.unwrap_or_default();
                if !content_on_disk(&path, Some(&metadata))? {
                    return Ok(None);
                }
                let snapshot = if metadata
                    .get("session_name")
                    .and_then(Value::as_str)
                    .is_none_or(str::is_empty)
                {
                    archive_title(owner.history_snapshot(state, &name, area), area, &name)?
                } else {
                    None
                };
                let archived_identity = (area == StorageArea::Archived && generation.is_some())
                    .then(|| disk::entry_id(&info));
                Ok(Some((
                    StoredSummary {
                        session,
                        metadata,
                        first_user_message: None,
                    },
                    snapshot,
                    archived_identity,
                )))
            })
            .await?;
        let Some((mut stored, snapshot, archived_identity)) = scoped else {
            return Ok(None);
        };
        if let Some(snapshot) = snapshot {
            let token = cancel.clone();
            let stop = self.jobs.stop.clone();
            stored.first_user_message = archive_title(
                self.jobs
                    .background(cancel, move || {
                        scan::snapshot_title(snapshot, &token, &stop)
                    })
                    .await,
                area,
                id,
            )?;
        }
        let archived_at = if let Some(identity) = archived_identity {
            let root = self.area(area).expect("file archive");
            let name = stored.session.id.clone();
            let guard = self.index_guard(cancel).await?;
            self.jobs
                .background(cancel, move || {
                    let _guard = guard;
                    let path = root.join(&name);
                    if disk::directory(&path)?.is_none_or(|info| disk::entry_id(&info) != identity)
                    {
                        return Err(disk::changed("archive changed during summary"));
                    }
                    let index = read(&root)?;
                    let exact = index.entries.iter().find(|row| row.id == name);
                    let mut matching = exact;
                    if matching.is_none() {
                        for row in &index.entries {
                            if canonical(&root, &row.id)?.as_deref() == Some(name.as_str()) {
                                matching = Some(row);
                                break;
                            }
                        }
                    }
                    let timestamp = matching.and_then(|row| row.archived_at.as_deref());
                    Ok(archive_time(stamp(&path)?.as_deref(), timestamp))
                })
                .await?
        } else {
            None
        };
        Ok(Some(SessionSummary {
            stored,
            archived_at,
        }))
    }
}

fn check_generation(expected: Option<u64>, session: &StoredSession) -> Result<()> {
    if expected.is_some_and(|generation| session.generation != generation) {
        return Err(disk::changed("stale summary generation"));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
