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
    if disk::directory(root)?.is_none() {
        return Ok(Index {
            entries: Vec::new(),
            bytes: None,
            dirty: false,
        });
    }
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

pub(super) struct CreationHints {
    entries: HashMap<String, ArchiveEntry>,
    modified: Option<std::time::SystemTime>,
}

pub(super) fn creation_hints(root: &Path) -> Result<CreationHints> {
    if disk::directory(root)?.is_none() {
        return Ok(CreationHints {
            entries: HashMap::new(),
            modified: None,
        });
    }
    let path = root.join("index.json");
    let before = disk::optional(fs::symlink_metadata(&path))?.filter(|info| info.is_file());
    let index = read(root)?;
    let after = disk::optional(fs::symlink_metadata(&path))?.filter(|info| info.is_file());
    let stable = before.as_ref().map(disk::file_key) == after.as_ref().map(disk::file_key);
    let modified = if stable {
        after.and_then(|info| info.modified().ok())
    } else {
        None
    };
    Ok(CreationHints {
        entries: index
            .entries
            .into_iter()
            .map(|entry| (entry.id.clone(), entry))
            .collect(),
        modified,
    })
}

impl CreationHints {
    pub(super) fn get(
        &self,
        id: &str,
        directory: &fs::Metadata,
        scan_started: std::time::SystemTime,
    ) -> Option<ArchiveEntry> {
        let indexed = self.modified?;
        let birth = directory.created().or_else(|_| directory.modified()).ok()?;
        if birth > indexed
            || disk::changed_at(directory)
                .is_some_and(|changed| changed > scan_started.max(indexed))
        {
            return None;
        }
        self.entries.get(id).cloned()
    }
}

fn read_for_listing(root: &Path) -> Option<Index> {
    match read(root) {
        Ok(index) => Some(index),
        Err(error) => {
            tracing::warn!(path = %root.display(), %error, "archive index unavailable; using directory contents");
            None
        }
    }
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
    disk::atomic_visible(&root.join("index.json"), &data)
}

fn project_move(
    root: &Path,
    name: &str,
    next: Option<ArchiveEntry>,
    current_move_matches: impl FnOnce() -> Result<bool>,
) -> Result<bool> {
    let path = root.join(name);
    let mut current = read(root)?;
    if let Some(native) = next.as_ref().and_then(|row| row.archived_at.as_deref())
        && let Some(row) = current.entries.iter().find(|row| row.id == name)
        && let Some(existing) = archive_time(&path, Some(native), row)?
        && existing.as_str() > native
    {
        return Ok(true);
    }
    let before = current.entries.len();
    current.entries.retain(|row| row.id != name);
    if let Some(new) = next {
        current.entries.push(new);
    } else if current.entries.len() == before {
        return Ok(true);
    }
    if !current_move_matches()? {
        return Ok(false);
    }
    if current.entries.is_empty() {
        disk::optional(fs::remove_file(root.join("index.json")))?;
    } else {
        write(root, &current.entries)?;
    }
    Ok(true)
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

pub(super) fn put_stamp(path: &Path, timestamp: &str, recoverable: bool) -> Result<()> {
    let marker = if recoverable {
        timestamp.to_owned()
    } else {
        format!("index:{timestamp}")
    };
    disk::atomic(&path.join(STAMP), marker.as_bytes())?;
    disk::sync_directory(path)
}

fn stamp(path: &Path) -> Result<Option<(String, bool)>> {
    use std::io::Read;
    let Some(file) = disk::regular(&path.join(STAMP), false)? else {
        return Ok(None);
    };
    let mut value = String::new();
    file.take(33).read_to_string(&mut value).map_err(disk::io)?;
    let index = value.strip_prefix("index:");
    let stamp = index.unwrap_or(&value);
    if chrono::NaiveDateTime::parse_from_str(stamp, "%Y-%m-%dT%H:%M:%S%.6f").is_err() {
        return Err(disk::changed("invalid archive directory timestamp"));
    }
    Ok(Some((stamp.to_owned(), index.is_none())))
}

pub(in crate::storage) fn check_cutback_stamp(path: &Path) -> anyhow::Result<()> {
    stamp(path)?;
    Ok(())
}

pub(in crate::storage) fn check_cutback_index(
    root: &Path,
    archived: &HashSet<String>,
    moves: &HashMap<String, String>,
) -> anyhow::Result<()> {
    let index = read(root)?;
    anyhow::ensure!(!index.dirty, "archive index contains invalid rows");
    let index_path = root.join("index.json");
    let mut ids = HashSet::new();
    for row in index.entries {
        anyhow::ensure!(
            archived.contains(&row.id) && ids.insert(row.id.clone()),
            "stale or duplicate archive index row for {:?}",
            row.id
        );
        let path = root.join(&row.id);
        let directory = fs::symlink_metadata(&path)?;
        let indexed_at = fs::metadata(&index_path)?.modified()?;
        let birth = directory.created().or_else(|_| directory.modified())?;
        anyhow::ensure!(
            birth <= indexed_at,
            "archive directory was replaced after indexing: {path:?}"
        );
        let stamp = stamp(&path)?;
        let native = moves
            .get(&row.id)
            .map(String::as_str)
            .or(stamp.as_ref().map(|(time, _)| time.as_str()));
        anyhow::ensure!(
            archive_time(&path, native, &row)?.is_some(),
            "archive index and confirmed timestamp disagree: {path:?}"
        );
    }
    anyhow::ensure!(
        &ids == archived,
        "archive directory is missing from the BASE index"
    );
    Ok(())
}

fn archive_time(path: &Path, native: Option<&str>, row: &ArchiveEntry) -> Result<Option<String>> {
    let Some(indexed) = row.archived_at.as_deref() else {
        return Ok(None);
    };
    let Some(native) = native.filter(|native| *native != indexed) else {
        return Ok(Some(indexed.to_owned()));
    };
    let format = "%Y-%m-%dT%H:%M:%S%.f";
    let python_activity = row.last_interaction.as_deref().filter(|activity| {
        *activity > native
            && *activity <= indexed
            && chrono::NaiveDateTime::parse_from_str(activity, format).is_ok()
            && chrono::NaiveDateTime::parse_from_str(indexed, format).is_ok()
    });
    if let Some(activity) = python_activity
        && disk::json_object(&path.join(disk::METADATA))?
            .and_then(|metadata| {
                metadata
                    .get("last_interaction")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .as_deref()
            == Some(activity)
    {
        return Ok(Some(indexed.to_owned()));
    }
    Ok(None)
}

enum ArchiveFact {
    Missing,
    Pending,
    Present(Option<String>),
}

fn archive_time_with_proof(
    path: &Path,
    proof: Option<&(String, bool)>,
    row: Option<&ArchiveEntry>,
) -> Result<Option<String>> {
    if let Some(row) = row
        && row.archived_at.is_some()
        && let Some(indexed) = archive_time(path, proof.map(|(time, _)| time.as_str()), row)?
    {
        return Ok(Some(indexed));
    }
    Ok(proof
        .filter(|(_, recoverable)| *recoverable)
        .map(|(time, _)| time.clone()))
}

impl ArchiveEntry {
    pub(super) fn into_summary(self, session: StoredSession) -> StoredSummary {
        let mut metadata = Document::new();
        for (key, value) in [
            ("workspace", self.workspace),
            ("template_name", self.template_name),
            ("last_interaction", self.last_interaction),
            ("model_id", self.model_id),
            ("model_name", self.model_name),
            ("provider_name", self.provider_name),
            ("archived_at", self.archived_at),
        ] {
            if let Some(value) = value {
                metadata.insert(key.into(), value.into());
            }
        }
        metadata.insert("tags".into(), self.tags.into());
        StoredSummary {
            session,
            metadata,
            first_user_message: self.name,
        }
    }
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
        receipt: &super::MoveReceipt,
        cancel: &CancellationToken,
    ) -> bool {
        let Some(root) = self.area(StorageArea::Archived) else {
            return false;
        };
        let name = receipt.id().to_owned();
        let next = receipt.archive_entry();
        let ticket = receipt.clone();
        let owner = self.clone();
        let updated = async {
            let guard = self.index_guard(cancel).await?;
            self.jobs
                .background(cancel, move || {
                    let _guard = guard;
                    if !owner.index_move_matches(&ticket)? {
                        return Ok(false);
                    }
                    if !project_move(&root, &name, next, || owner.index_move_matches(&ticket))? {
                        return Ok(false);
                    }
                    disk::sync_directory(&root)?;
                    owner.index_move_matches(&ticket)
                })
                .await
        }
        .await;
        match updated {
            Ok(result) => result,
            Err(error) => {
                tracing::warn!(%error, session_id = %receipt.id(), "archive moved but its index update failed");
                false
            }
        }
    }

    pub(super) fn sync_legacy_archive_parent(
        &self,
        root: &Path,
        receipt: &super::MoveReceipt,
    ) -> Result<bool> {
        let Ok(_guard) = self.archive_index.try_lock() else {
            disk::sync_directory(root)?;
            return Ok(false);
        };
        // The session lane owns the installed move. The index lock only covers projection and its barrier.
        let installed = || self.legacy_index_move_matches(receipt);
        let projected = if installed()? {
            project_move(root, receipt.id(), receipt.archive_entry(), installed)
        } else {
            Ok(false)
        };
        disk::sync_directory(root)?;
        match projected {
            Ok(projected) => Ok(projected),
            Err(error) => {
                tracing::warn!(%error, session_id = %receipt.id(), "archive moved but its index update failed");
                Ok(false)
            }
        }
    }

    pub async fn archive_entries(&self, cancel: &CancellationToken) -> Result<Vec<ArchiveEntry>> {
        Ok(self.archive_snapshot(cancel).await?.0)
    }

    fn archived_time_proof(&self, path: &Path, id: &str) -> Result<Option<(String, bool)>> {
        match self.move_archive_time(id, path)? {
            Some(proof) => Ok(Some(proof)),
            None => stamp(path),
        }
    }

    pub(super) async fn archive_snapshot(
        &self,
        cancel: &CancellationToken,
    ) -> Result<(Vec<ArchiveEntry>, u64)> {
        let Some(root) = self.area(StorageArea::Archived) else {
            return Ok((Vec::new(), 0));
        };
        for _ in 0..4 {
            let started = self.moves.revision.load(super::Ordering::SeqCst);
            let guard = self.index_guard(cancel).await?;
            let directory = root.clone();
            let (ids, mut indexed, mut dirty, bytes) = self
                .jobs
                .background(cancel, move || {
                    let _guard = guard;
                    let current = read_for_listing(&directory);
                    let mut ids: HashSet<_> = names(&directory)?.into_iter().collect();
                    let mut dirty = current.as_ref().is_some_and(|index| index.dirty);
                    let (rows, bytes) = match current {
                        Some(index) => (index.entries, Some(index.bytes)),
                        None => (Vec::new(), None),
                    };
                    let mut indexed = HashMap::new();
                    for mut row in rows {
                        if !ids.contains(&row.id)
                            && let Some(actual) = canonical(&directory, &row.id)?
                        {
                            dirty = true;
                            row.id = actual;
                        }
                        ids.insert(row.id.clone());
                        match indexed.entry(row.id.clone()) {
                            std::collections::hash_map::Entry::Vacant(slot) => {
                                slot.insert(row);
                            }
                            std::collections::hash_map::Entry::Occupied(_) => dirty = true,
                        }
                    }
                    Ok((ids, indexed, dirty, bytes))
                })
                .await?;
            let mut entries = Vec::new();
            let mut hidden = Vec::new();
            for id in ids {
                let owner = self.clone();
                let name = id.clone();
                let row = indexed.remove(&id);
                let candidate = row.clone();
                let fact = self
                    .at(&id, cancel, move |state| {
                        if !owner.move_catalog_visible(state, &name)? {
                            return Ok(ArchiveFact::Pending);
                        }
                        let Some((path, _)) = owner.owned_dir(&name, StorageArea::Archived)? else {
                            return Ok(ArchiveFact::Missing);
                        };
                        let proof = owner.archived_time_proof(&path, &name)?;
                        let time =
                            archive_time_with_proof(&path, proof.as_ref(), candidate.as_ref())?;
                        Ok(ArchiveFact::Present(time))
                    })
                    .await;
                let time = match fact {
                    Ok(ArchiveFact::Present(time)) => time,
                    Ok(ArchiveFact::Missing) => {
                        dirty |= row.is_some();
                        continue;
                    }
                    Ok(ArchiveFact::Pending) => {
                        hidden.extend(row);
                        continue;
                    }
                    Err(error)
                        if matches!(
                            error.kind,
                            ErrorKind::WriteUncertain | ErrorKind::Conflict
                        ) =>
                    {
                        tracing::warn!(session_id = %id, %error, "unsettled archive omitted from listing");
                        hidden.extend(row);
                        continue;
                    }
                    Err(error) => return Err(error),
                };
                if row.as_ref().is_some_and(|row| row.archived_at == time) {
                    entries.extend(row);
                    continue;
                }
                match self
                    .summary_id(&id, StorageArea::Archived, None, cancel)
                    .await
                {
                    Ok(Some(summary)) => {
                        let rebuilt = entry(
                            &summary.stored.metadata,
                            &id,
                            summary.stored.first_user_message,
                            time,
                        );
                        dirty |= row.as_ref() != Some(&rebuilt);
                        entries.push(rebuilt);
                    }
                    Ok(None) => {
                        dirty |= row.is_some();
                    }
                    Err(error)
                        if matches!(error.kind, ErrorKind::Cancelled | ErrorKind::Overloaded) =>
                    {
                        return Err(error);
                    }
                    Err(error) => {
                        tracing::warn!(session_id = %id, %error, "unreadable archive omitted from listing");
                        hidden.extend(row);
                    }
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
                    if dirty {
                        let current = read_for_listing(&directory).and_then(|index| index.bytes);
                        let unchanged = match (bytes.as_ref().and_then(Option::as_ref), current) {
                            (Some(bytes), Some(current)) => &current == bytes,
                            (None, None) => disk::optional(fs::symlink_metadata(directory.join("index.json")))?.is_none(),
                            _ => false,
                        };
                        if unchanged {
                            let mut persisted = entries.clone();
                            persisted.extend(hidden);
                            if let Err(error) = write(&directory, &persisted)
                                .and_then(|()| disk::sync_directory(&directory))
                            {
                                tracing::warn!(%error, "archive index healing could not be persisted");
                            }
                        } else if bytes.as_ref().is_some_and(Option::is_some) {
                            return Ok((entries, false));
                        }
                    }
                    Ok((entries, store.moves.unchanged(started)))
                })
                .await?;
            if settled {
                return Ok((entries, started));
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
        for _ in 0..4 {
            let (entries, revision) = self.archive_snapshot(&cancel).await?;
            let mut summaries = Vec::with_capacity(entries.len());
            for row in entries {
                let id = row.id.clone();
                let owner = self.clone();
                let summary = self
                    .at(&id, &cancel, move |state| {
                        if !owner.moves.unchanged(revision) {
                            return Ok(None);
                        }
                        let Some((_, info)) = owner.owned_dir(&row.id, StorageArea::Archived)?
                        else {
                            return Ok(None);
                        };
                        let session = owner.stamp(
                            state,
                            &row.id,
                            StorageArea::Archived,
                            disk::entry_id(&info),
                        );
                        Ok(Some(row.into_summary(session)))
                    })
                    .await?;
                if let Some(summary) = summary {
                    summaries.push(summary);
                }
                if !self.moves.unchanged(revision) {
                    break;
                }
            }
            if self.moves.unchanged(revision) {
                return Ok(Box::pin(futures_util::stream::iter(
                    summaries.into_iter().map(Ok),
                )));
            }
        }
        Err(super::overloaded())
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
        self.at(&id, cancel, move |state| {
            let mut presence = absent;
            if state.stage.is_some() {
                return Ok(presence);
            }
            if owner.root.is_none() {
                presence.live = owner.resolved_at(state, &name)?;
                return Ok(presence);
            }
            if let Some((path, info)) = owner.owned_dir(&name, StorageArea::Live)? {
                let metadata = super::metadata::read(&path)?;
                presence.archivable = !super::publication::incomplete(state, &path, &name)?
                    && content_on_disk(&path, metadata.as_ref())?;
                presence.live =
                    Some(owner.stamp(state, &name, StorageArea::Live, disk::entry_id(&info)));
            }
            let root = owner.area(StorageArea::Archived).expect("file store");
            if disk::optional(fs::symlink_metadata(&root))?.is_some_and(|info| info.is_dir())
                && let Some((path, info)) = owner.owned_dir(&name, StorageArea::Archived)?
            {
                let actual = disk::actual_name(&path, &info)?;
                if actual != name {
                    return Err(disk::changed(
                        "archive alias has a different directory owner",
                    ));
                }
                presence.archived =
                    Some(owner.stamp(state, &actual, StorageArea::Archived, disk::entry_id(&info)));
            }
            Ok(presence)
        })
        .await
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
        self.with_metadata_cut(
            super::metadata::Query {
                id,
                area,
                generation,
                view: super::metadata::View::Summary,
                cancel,
            },
            self.summary_on_lane(id, area, generation, cancel),
            |stored| SessionSummary {
                stored,
                archived_at: None,
            },
        )
        .await
    }

    async fn summary_on_lane(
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
                if !owner.move_catalog_visible(state, &name)?
                    || super::publication::incomplete(state, &path, &name)?
                {
                    return Ok(None);
                }
                let session = owner.stamp(state, &name, area, disk::entry_id(&info));
                check_generation(generation, &session)?;
                let metadata = super::metadata::read(&path)?.unwrap_or_default();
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
                    .then(|| {
                        (
                            disk::entry_id(&info),
                            owner.moves.revision.load(super::Ordering::SeqCst),
                        )
                    });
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
        let archived_at = if let Some((identity, revision)) = archived_identity {
            let owner = self.clone();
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
                    let proof = owner.archived_time_proof(&path, &name)?;
                    let mut time = archive_time_with_proof(&path, proof.as_ref(), None)?;
                    if let Some(index) = read_for_listing(&root) {
                        for row in &index.entries {
                            if row.id == name
                                || canonical(&root, &row.id)?.as_deref() == Some(name.as_str())
                            {
                                time = archive_time_with_proof(&path, proof.as_ref(), Some(row))?;
                                break;
                            }
                        }
                    }
                    if !owner.moves.unchanged(revision) {
                        return Err(disk::changed("archive changed during summary"));
                    }
                    Ok(time)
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

pub(super) fn check_generation(expected: Option<u64>, session: &StoredSession) -> Result<()> {
    if expected.is_some_and(|generation| session.generation != generation) {
        return Err(disk::changed("stale summary generation"));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
