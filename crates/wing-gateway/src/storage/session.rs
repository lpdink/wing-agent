mod append;
mod archive_index;
mod fork;
mod metadata;
mod movement;
mod publication;
pub(super) use append::check_cutback_append;
pub(super) use archive_index::{check_cutback_index, check_cutback_stamp};
pub(super) use metadata::INTENT as METADATA_INTENT;
pub(super) use movement::check_cutback_moves;
pub use movement::{MoveDirection, MoveDisposition, MoveReceipt, MoveSettlement};
pub(super) use publication::check_cutback_publication;
pub use publication::{PublicationKind, PublicationReceipt};

mod version;
pub use version::HistoryBoundary;

pub use append::{
    AppendAttempt, AppendOutcome, AppendRecovery, AppendTicket, PendingAppend, TrackedHistory,
};
pub use archive_index::{ArchiveEntry, SessionPresence, SessionSummary};
pub(super) use fork::clean_startup;
pub use fork::{ForkPublishTicket, ForkStage};

use std::{
    collections::{HashMap, HashSet},
    fs::{self, Metadata},
    io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
};

use async_trait::async_trait;
use bytes::Bytes;
use futures_util::StreamExt;
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::sync::Mutex as AsyncMutex;

use crate::boundary::storage::{
    ArchiveBudget, FileRef, HistoryLog, HistoryRecord, MediaReader, SessionFiles, SessionStore,
    StorageArea, StoredSession, StoredSummary,
};
use crate::boundary::{CancellationToken, Document, ErrorKind, GatewayError, Result, ResultStream};

use super::{
    archive,
    disk::{self, GZIP, HISTORY, METADATA},
    executor::{Jobs, cancelled},
    scan,
};

#[derive(Clone)]
pub(super) struct Store {
    pub root: Option<PathBuf>,
    pub jobs: Arc<Jobs>,
    lanes: Arc<Mutex<HashMap<String, LaneEntry>>>,
    sequence: Arc<AtomicU64>,
    visibility_epoch: uuid::Uuid,
    history_visibility: Arc<AtomicU64>,
    moves: Arc<NamespaceMoves>,
    move_journal_ready: Arc<AtomicBool>,
    archive_index: Arc<AsyncMutex<()>>,
    namespace: Arc<Namespace>,
}

#[derive(Default)]
struct NamespaceMoves {
    active: AtomicUsize,
    revision: AtomicU64,
    acknowledgments: Mutex<HashSet<String>>,
    #[cfg(test)]
    archive_scan_ready: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}

impl NamespaceMoves {
    fn rename_locked(&self, source: &Path, target: &Path) -> Result<()> {
        self.active.fetch_add(1, Ordering::SeqCst);
        let result = disk::rename_new(source, target);
        self.revision.fetch_add(1, Ordering::SeqCst);
        self.active.fetch_sub(1, Ordering::SeqCst);
        result
    }

    fn unchanged(&self, revision: u64) -> bool {
        self.active.load(Ordering::SeqCst) == 0 && self.revision.load(Ordering::SeqCst) == revision
    }
}

struct Namespace {
    file_root: Option<PathBuf>,
    gate: Mutex<HashSet<String>>,
    orders: Mutex<HashMap<String, std::sync::Weak<AsyncMutex<()>>>>,
}

impl Namespace {
    fn order(&self, id: &str) -> Result<Arc<AsyncMutex<()>>> {
        let mut orders = lock(&self.orders)?;
        if let Some(order) = orders.get(id).and_then(std::sync::Weak::upgrade) {
            return Ok(order);
        }
        if orders.len() >= 1024 && orders.len().is_multiple_of(256) {
            orders.retain(|_, order| order.strong_count() > 0);
        }
        let order = Arc::new(AsyncMutex::new(()));
        orders.insert(id.to_owned(), Arc::downgrade(&order));
        Ok(order)
    }

    fn memory_contains(&self, id: &str) -> Result<bool> {
        Ok(lock(&self.gate)?.contains(id))
    }

    fn claim_memory(&self, id: &str) -> Result<()> {
        lock(&self.gate)?.insert(id.to_owned());
        Ok(())
    }

    fn archive_exists(&self, id: &str) -> Result<bool> {
        let Some(root) = &self.file_root else {
            return Ok(false);
        };
        let archive = disk::archive_root(root);
        if !disk::optional(fs::symlink_metadata(&archive))?
            .is_some_and(|metadata| metadata.is_dir())
        {
            return Ok(false);
        }
        Ok(disk::directory(&archive.join(id))?.is_some())
    }

    fn reservation(&self, id: &str) -> Option<PathBuf> {
        self.file_root
            .as_ref()
            .map(|root| root.join(".fork-staging/names").join(id))
    }

    fn reserved(&self, id: &str) -> Result<bool> {
        let Some(path) = self.reservation(id) else {
            return Ok(false);
        };
        match fs::symlink_metadata(path) {
            Ok(_) => Ok(true),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
                ) =>
            {
                Ok(false)
            }
            Err(error) => Err(disk::io(error)),
        }
    }
}

struct Lane {
    order: Arc<AsyncMutex<()>>,
    data: Mutex<State>,
    metadata_cut: metadata::Slot,
    retained: AtomicBool,
}

struct LaneEntry {
    lane: Arc<Lane>,
    leases: usize,
}

struct LaneLease {
    lanes: Arc<Mutex<HashMap<String, LaneEntry>>>,
    id: String,
    lane: Arc<Lane>,
}

impl Drop for LaneLease {
    fn drop(&mut self) {
        if let Ok(mut lanes) = self.lanes.lock()
            && let Some(entry) = lanes.get_mut(&self.id)
        {
            entry.leases -= 1;
            if entry.leases == 0 && !self.lane.retained.load(Ordering::Acquire) {
                lanes.remove(&self.id);
            }
        }
    }
}

#[derive(Default)]
pub(super) struct State {
    entries: [Option<Generation>; 2],
    metadata_cut: metadata::Slot,
    pub confirmed: Option<u64>,
    pub lineage: Option<(String, String)>,
    memory: Memory,
    stage: Option<fork::Stage>,
    fork_sync: Option<u64>,
    synced_aux: HashSet<String>,
    publication: Option<PublicationReceipt>,
    move_sync: bool,
    move_read_checked: bool,
    archive_revision: u64,
    prepared_move: Option<uuid::Uuid>,
    history_became_visible: bool,
    aborting_move: Option<MoveReceipt>,
    acknowledging_move: Option<MoveReceipt>,
    intent: Option<append::Proof>,
}

impl State {
    fn retained(&self) -> bool {
        self.move_sync
            || self.acknowledging_move.is_some()
            || self.publication.is_some()
            || self.stage.is_some()
            || self.entries.iter().any(Option::is_some)
    }
}

struct Generation {
    identity: String,
    number: u64,
}

#[derive(Default)]
struct Memory {
    metadata: Option<Document>,
    log: Vec<Arc<HistoryRecord>>,
    aux: HashMap<String, crate::boundary::json::OwnedDocument>,
    media: HashMap<String, Bytes>,
    files: HashMap<String, Bytes>,
}

impl Memory {
    fn append(&mut self, records: Vec<HistoryRecord>) {
        self.log.extend(records.into_iter().map(Arc::new));
    }
}

#[derive(Clone)]
struct Capability {
    store: Store,
    id: String,
    area: StorageArea,
    generation: u64,
    staging: bool,
}

enum Claimed {
    Session(StoredSession),
    Alias(String),
}

struct Log {
    cap: Capability,
    sealed: Arc<AtomicBool>,
}

fn index(area: StorageArea) -> usize {
    usize::from(area == StorageArea::Archived)
}

fn missing() -> GatewayError {
    GatewayError::new(ErrorKind::NotFound, "session not found")
}

pub(super) fn write_uncertain(error: GatewayError) -> GatewayError {
    GatewayError {
        kind: ErrorKind::WriteUncertain,
        detail: "session directory installed but its durability is unconfirmed".into(),
        source: Some(error.into()),
    }
}

fn archived() -> GatewayError {
    GatewayError::new(ErrorKind::SessionArchived, "session is archived")
}

fn lock<T>(mutex: &Mutex<T>) -> Result<std::sync::MutexGuard<'_, T>> {
    mutex
        .lock()
        .map_err(|_| GatewayError::new(ErrorKind::Internal, "storage state is poisoned"))
}

impl Store {
    pub fn new(root: Option<PathBuf>, jobs: Arc<Jobs>) -> Self {
        Self {
            namespace: Arc::new(Namespace {
                file_root: root.clone(),
                gate: Mutex::default(),
                orders: Mutex::default(),
            }),
            root,
            jobs,
            lanes: Arc::default(),
            sequence: Arc::new(AtomicU64::new(uuid::Uuid::new_v4().as_u128() as u64)),
            visibility_epoch: uuid::Uuid::new_v4(),
            history_visibility: Arc::default(),
            moves: Arc::default(),
            move_journal_ready: Arc::default(),
            archive_index: Arc::default(),
        }
    }

    pub(super) fn memory_peer(&self) -> Self {
        let mut memory = Self::new(None, self.jobs.clone());
        memory.namespace = self.namespace.clone();
        memory
    }

    pub(super) fn visibility_key(&self, metadata: &Metadata) -> String {
        format!(
            "{}:{}:{}:{}",
            self.visibility_epoch,
            self.history_visibility.load(Ordering::SeqCst),
            self.moves.revision.load(Ordering::SeqCst),
            disk::file_key(metadata)
        )
    }

    pub fn area(&self, area: StorageArea) -> Option<PathBuf> {
        self.root.as_ref().map(|root| match area {
            StorageArea::Live => root.clone(),
            StorageArea::Archived => disk::archive_root(root),
        })
    }

    fn lane(&self, id: &str) -> Result<LaneLease> {
        let mut lanes = lock(&self.lanes)?;
        let entry = match lanes.entry(id.into()) {
            std::collections::hash_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::hash_map::Entry::Vacant(entry) => {
                let state = State::default();
                entry.insert(LaneEntry {
                    lane: Arc::new(Lane {
                        order: self.namespace.order(id)?,
                        metadata_cut: state.metadata_cut.clone(),
                        data: Mutex::new(state),
                        retained: AtomicBool::default(),
                    }),
                    leases: 0,
                })
            }
        };
        entry.leases += 1;
        Ok(LaneLease {
            lanes: self.lanes.clone(),
            id: id.into(),
            lane: entry.lane.clone(),
        })
    }

    pub async fn at<T: Send + 'static>(
        &self,
        id: &str,
        cancel: &CancellationToken,
        operation: impl FnOnce(&mut State) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        self.jobs.check(cancel)?;
        let lease = self.lane(id)?;
        let order = tokio::select! {
            biased;
            _ = self.jobs.stop.cancelled() => return Err(cancelled()),
            _ = cancel.cancelled() => return Err(cancelled()),
            guard = lease.lane.order.clone().lock_owned() => guard,
        };
        let history_visibility = self.history_visibility.clone();
        self.jobs
            .run(cancel, move || {
                let _order = order;
                let mut state = lock(&lease.lane.data)?;
                let result = operation(&mut state);
                if std::mem::take(&mut state.history_became_visible) {
                    history_visibility.fetch_add(1, Ordering::SeqCst);
                }
                lease
                    .lane
                    .retained
                    .store(state.retained(), Ordering::Release);
                result
            })
            .await
    }

    #[cfg(test)]
    pub(super) fn lane_count(&self) -> usize {
        self.lanes.lock().unwrap().len()
    }

    pub async fn canonical(&self, id: &str, cancel: &CancellationToken) -> Result<Option<String>> {
        if !disk::valid_id(id) {
            return Ok(None);
        }
        let Some(root) = &self.root else {
            self.jobs.check(cancel)?;
            return Ok(lock(&self.lanes)?.contains_key(id).then(|| id.to_owned()));
        };
        let name = id.to_owned();
        let root = root.clone();
        self.at(id, cancel, move |state| {
            canonical_on_disk(&root, &name, state)
        })
        .await
    }

    pub(super) async fn at_lookup<T: Send + 'static>(
        &self,
        id: &str,
        cancel: &CancellationToken,
        operation: impl FnOnce(&mut State, &str, bool) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        enum Lookup<T, F> {
            Done(T),
            Alias(String, F),
        }
        let store = self.clone();
        let name = id.to_owned();
        let lookup = self
            .at(id, cancel, move |state| {
                let Some(root) = &store.root else {
                    return operation(state, &name, true).map(Lookup::Done);
                };
                match canonical_on_disk(root, &name, state)? {
                    Some(actual) if actual != name => Ok(Lookup::Alias(actual, operation)),
                    found => operation(state, &name, found.is_some()).map(Lookup::Done),
                }
            })
            .await?;
        match lookup {
            Lookup::Done(result) => Ok(result),
            Lookup::Alias(id, operation) => {
                let name = id.clone();
                self.at(&id, cancel, move |state| operation(state, &name, true))
                    .await
            }
        }
    }

    fn stamp(
        &self,
        state: &mut State,
        id: &str,
        area: StorageArea,
        identity: String,
    ) -> StoredSession {
        let slot = &mut state.entries[index(area)];
        if slot.as_ref().is_none_or(|entry| entry.identity != identity) {
            if area == StorageArea::Live {
                state.confirmed = None;
                state.lineage = None;
                state.intent = None;
                state.fork_sync = None;
                state.synced_aux.clear();
            }
            *slot = Some(Generation {
                identity,
                number: self.sequence.fetch_add(1, Ordering::Relaxed),
            });
        }
        StoredSession {
            id: id.into(),
            area,
            generation: slot.as_ref().expect("entry just initialized").number,
        }
    }

    fn owned_dir(&self, id: &str, area: StorageArea) -> Result<Option<(PathBuf, Metadata)>> {
        let Some(parent) = self.area(area) else {
            return Ok(None);
        };
        if disk::directory(&parent)?.is_none() {
            return Ok(None);
        }
        let path = parent.join(id);
        Ok(disk::directory(&path)?.map(|metadata| (path, metadata)))
    }

    fn clean_private_writes(&self, state: &State, path: &Path, area: StorageArea) {
        if state.entries[index(area)].is_some() {
            return;
        }
        for directory in [path.to_owned(), path.join("media"), path.join("files")] {
            if let Err(error) = disk::clean_atomic_temps(&directory) {
                tracing::warn!(?directory, %error, "could not clean interrupted atomic writes");
            }
        }
    }

    fn resolved_at(&self, state: &mut State, id: &str) -> Result<Option<StoredSession>> {
        if state.stage.is_some() {
            return Ok(None);
        }
        if self.root.is_none() {
            return Ok(
                (state.memory.metadata.is_some() || !state.memory.log.is_empty())
                    .then(|| self.stamp(state, id, StorageArea::Live, String::new())),
            );
        }
        for area in [StorageArea::Live, StorageArea::Archived] {
            let Some(parent) = self.area(area) else {
                continue;
            };
            if !disk::optional(fs::symlink_metadata(&parent))?.is_some_and(|info| info.is_dir()) {
                continue;
            }
            let path = parent.join(id);
            if let Some(metadata) =
                disk::optional(fs::symlink_metadata(&path))?.filter(Metadata::is_dir)
                && (disk::regular(&path.join(METADATA), false)?.is_some()
                    || disk::regular(&path.join(HISTORY), false)?.is_some()
                    || disk::regular(&path.join(GZIP), false)?.is_some())
            {
                if publication::incomplete(state, &path, id)?
                    || (area == StorageArea::Live
                        && disk::regular(&path.join(METADATA), false)?.is_none()
                        && append::initial_hidden(&path)?)
                {
                    return Ok(None);
                }
                self.clean_private_writes(state, &path, area);
                return Ok(Some(self.stamp(state, id, area, disk::entry_id(&metadata))));
            }
        }
        Ok(None)
    }

    fn cap(&self, session: &StoredSession) -> Result<Capability> {
        if !disk::valid_id(&session.id) {
            return Err(missing());
        }
        Ok(Capability {
            store: self.clone(),
            id: session.id.clone(),
            area: session.area,
            generation: session.generation,
            staging: false,
        })
    }

    pub(super) fn history_visible(
        &self,
        state: &mut State,
        id: &str,
        directory: &Path,
    ) -> Result<bool> {
        Ok(self.check_move_read(state, id)?
            && !publication::incomplete(state, directory, id)?
            && (disk::regular(&directory.join(METADATA), false)?.is_some()
                || !append::initial_hidden(directory)?))
    }

    pub(super) fn history_snapshot(
        &self,
        state: &mut State,
        id: &str,
        area: StorageArea,
    ) -> Result<Option<scan::Snapshot>> {
        if !self.check_move_read(state, id)? {
            return Ok(None);
        }
        let Some((path, metadata)) = self.owned_dir(id, area)? else {
            return Ok(None);
        };
        if publication::incomplete(state, &path, id)? {
            return Ok(None);
        }
        self.stamp(state, id, area, disk::entry_id(&metadata));
        let boundary = if area == StorageArea::Live {
            append::confirmed_limit(state, &path)?.or(state.confirmed)
        } else {
            None
        };
        let mut snapshot = scan::Snapshot::open(&path, boundary, area)?;
        if let Some(snapshot) = snapshot.as_mut()
            && area == StorageArea::Live
            && !snapshot.version.compressed
            && boundary.is_none()
        {
            let key = snapshot.version.key.clone();
            if state.lineage.as_ref().is_none_or(|entry| entry.0 != key) {
                state.lineage = Some((key, uuid::Uuid::new_v4().to_string()));
            }
            snapshot.version.lineage = state.lineage.as_ref().map(|entry| entry.1.clone());
        }
        Ok(snapshot)
    }
}

impl Capability {
    async fn run<T: Send + 'static>(
        &self,
        cancel: &CancellationToken,
        write: bool,
        operation: impl FnOnce(&mut State, Option<&Path>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let cap = self.clone();
        self.store
            .at(&self.id, cancel, move |state| {
                if cap.staging
                    && let Some(stage) = state
                        .stage
                        .as_ref()
                        .filter(|stage| stage.generation == cap.generation)
                {
                    let path = stage.directory.as_ref().map(|dir| dir.path().to_owned());
                    return operation(state, path.as_deref());
                }
                if write {
                    cap.store.check_move_write(state, &cap.id)?;
                } else if !cap.store.check_move_read(state, &cap.id)? {
                    return Err(append::fenced(
                        "archive move requires settlement before reading",
                    ));
                }
                if write
                    && cap.store.root.is_some()
                    && cap.store.namespace.memory_contains(&cap.id)?
                {
                    return Err(disk::changed("session is owned by memory storage"));
                }
                if cap.area == StorageArea::Archived && write {
                    return Err(archived());
                }
                let disk = cap.store.owned_dir(&cap.id, cap.area)?;
                if cap.store.root.is_some() && disk.is_none() {
                    if cap
                        .store
                        .owned_dir(&cap.id, StorageArea::Archived)?
                        .is_some()
                    {
                        return Err(archived());
                    }
                    return Err(disk::changed("stale session generation"));
                }
                if let Some((path, _)) = &disk {
                    cap.store
                        .check_incomplete_publication(state, &cap.id, path)?;
                }
                let identity = disk
                    .as_ref()
                    .map(|(_, metadata)| disk::entry_id(metadata))
                    .unwrap_or_default();
                let entry = &state.entries[index(cap.area)];
                if !entry.as_ref().is_some_and(|entry| {
                    entry.number == cap.generation && entry.identity == identity
                }) {
                    return Err(disk::changed("stale session generation"));
                }
                operation(state, disk.as_ref().map(|(path, _)| path.as_path()))
            })
            .await
    }
}

async fn save_metadata(cap: &Capability, data: Document, cancel: &CancellationToken) -> Result<()> {
    let scope = cap.clone();
    let data = crate::boundary::json::OwnedDocument::from(data);
    cap.run(cancel, true, move |state, path| {
        let mut data = super::json::metadata_fields(&data)
            .ok_or_else(|| disk::invalid("invalid session metadata fields"))?;
        data.retain(|_, value| !value.is_null());
        if let Some(path) = path {
            if !scope.staging || state.stage.is_none() {
                return metadata::save(&scope, state, path, data);
            }
            let target = path.join(METADATA);
            let previous = disk::read_metadata(&target)?;
            publication::preserve_creation(previous.as_ref(), &mut data);
            if previous.is_none() && data.is_empty() {
                return Ok(());
            }
            disk::atomic_visible(&target, &disk::encode_metadata(&data)?)?;
            disk::sync_directory(path).map_err(write_uncertain)
        } else {
            publication::preserve_creation(state.memory.metadata.as_ref(), &mut data);
            if !data.is_empty() || state.memory.metadata.is_some() {
                state.memory.metadata = Some(data);
            }
            Ok(())
        }
    })
    .await
}

fn canonical_on_disk(root: &Path, id: &str, state: &State) -> Result<Option<String>> {
    for (slot, parent) in [root.to_owned(), disk::archive_root(root)]
        .into_iter()
        .enumerate()
    {
        if !disk::optional(fs::symlink_metadata(&parent))?.is_some_and(|info| info.is_dir()) {
            continue;
        }
        let path = parent.join(id);
        if let Some(metadata) = disk::optional(fs::symlink_metadata(&path))? {
            if metadata.is_dir() {
                if state.entries[slot]
                    .as_ref()
                    .is_some_and(|entry| entry.identity == disk::entry_id(&metadata))
                {
                    return Ok(Some(id.to_owned()));
                }
                return disk::actual_name(&path, &metadata).map(Some);
            }
            if metadata.is_symlink() {
                return Err(disk::changed(
                    "storage directory is occupied by a symbolic link",
                ));
            }
        }
    }
    // A native alias can miss both parents during restore. The journal precedes the rename.
    let journal = root.join(movement::JOURNAL);
    if disk::optional(fs::symlink_metadata(&journal))?.is_some_and(|info| info.is_dir()) {
        let path = journal.join(id);
        if let Some(info) = disk::optional(fs::symlink_metadata(&path))?.filter(Metadata::is_file) {
            let actual = disk::actual_name(&path, &info)?;
            if actual != id {
                return Ok(Some(actual));
            }
        }
    }
    Ok(None)
}

fn archive_move_error(id: &str, from: StorageArea, error: GatewayError) -> GatewayError {
    if !matches!(error.kind, ErrorKind::Conflict | ErrorKind::Unavailable) {
        return error;
    }
    let movement = match from {
        StorageArea::Live => "to the archive",
        StorageArea::Archived => "back from the archive",
    };
    GatewayError {
        kind: ErrorKind::Conflict,
        detail: format!(
            "session '{id}' could not be moved {movement}: {}",
            error.detail
        ),
        source: Some(error.into()),
    }
}

fn archive_title<T>(result: Result<Option<T>>, area: StorageArea, id: &str) -> Result<Option<T>> {
    match result {
        Err(error)
            if area == StorageArea::Archived
                && matches!(
                    error.kind,
                    ErrorKind::Unavailable
                        | ErrorKind::HistoryChanged
                        | ErrorKind::HistoryShrank
                        | ErrorKind::HistoryTooLarge
                        | ErrorKind::WriteUncertain
                ) =>
        {
            tracing::warn!(session_id = %id, %error, "could not read archived history for title fallback");
            Ok(None)
        }
        other => other,
    }
}

fn listed(metadata: Option<&Document>) -> bool {
    metadata.is_some_and(|data| {
        data.get("session_name")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.is_empty())
            || data
                .get("tags")
                .and_then(Value::as_array)
                .is_some_and(|a| !a.is_empty())
    })
}

fn has_file_history_or_metadata(path: &Path) -> Result<bool> {
    Ok(disk::regular(&path.join(METADATA), false)?.is_some()
        || disk::regular(&path.join(HISTORY), false)?.is_some()
        || disk::regular(&path.join(GZIP), false)?.is_some())
}

fn content_on_disk(path: &Path, metadata: Option<&Document>) -> Result<bool> {
    if listed(metadata) {
        return Ok(true);
    }
    if append::initial_hidden(path)? {
        return Ok(false);
    }
    Ok(disk::regular(&path.join(HISTORY), false)?.is_some()
        || disk::regular(&path.join(GZIP), false)?.is_some())
}

#[async_trait]
impl SessionStore for Store {
    async fn resolve(&self, id: &str, cancel: &CancellationToken) -> Result<Option<StoredSession>> {
        if !disk::valid_id(id) {
            return Ok(None);
        }
        let store = self.clone();
        self.at_lookup(id, cancel, move |state, name, found| {
            if found {
                store.resolved_at(state, name)
            } else {
                Ok(None)
            }
        })
        .await
    }

    async fn claim(&self, id: &str, cancel: &CancellationToken) -> Result<StoredSession> {
        if !disk::valid_id(id) {
            return Err(disk::invalid("invalid session id"));
        }
        let mut id = self
            .canonical(id, cancel)
            .await?
            .unwrap_or_else(|| id.to_owned());
        loop {
            let store = self.clone();
            let name = id.clone();
            let claimed = self
                .at(&id, cancel, move |state| {
                    if state.stage.is_some() {
                        return Err(disk::changed("session is reserved by a fork"));
                    }
                    store.check_move_write(state, &name)?;
                    if state.fork_sync.is_some() {
                        return Err(append::fenced("session directory requires sync"));
                    }
                    if store.namespace.reserved(&name)? {
                        return Err(disk::changed("session is reserved by a fork"));
                    }
                    if store.namespace.archive_exists(&name)? {
                        return Err(archived());
                    }
                    let Some(root) = &store.root else {
                        if let Some(file) = &store.namespace.file_root {
                            let path = file.join(&name);
                            if let Some(info) = disk::directory(&path)? {
                                let actual = disk::actual_name(&path, &info)?;
                                if has_file_history_or_metadata(&path)?
                                    || publication::read(&path, &actual)?.is_some()
                                    || disk::optional(fs::symlink_metadata(
                                        path.join(append::INTENT),
                                    ))?
                                    .is_some()
                                    || store.namespace.reserved(&actual)?
                                {
                                    return Err(disk::changed("session is owned by file storage"));
                                }
                                if actual != name {
                                    return Ok(Claimed::Alias(actual));
                                }
                            }
                        }
                        store.namespace.claim_memory(&name)?;
                        return Ok(Claimed::Session(store.stamp(
                            state,
                            &name,
                            StorageArea::Live,
                            String::new(),
                        )));
                    };
                    if store.namespace.memory_contains(&name)? {
                        return Err(disk::changed("session is owned by memory storage"));
                    }
                    let path = root.join(&name);
                    let existing = disk::directory(&path)?;
                    let created = existing.is_none();
                    let metadata = if let Some(existing) = existing {
                        existing
                    } else {
                        disk::mkdir(&path)?;
                        disk::directory(&path)?.ok_or_else(missing)?
                    };
                    let actual = disk::actual_name(&path, &metadata)?;
                    if actual != name {
                        return Ok(Claimed::Alias(actual));
                    }
                    store.check_incomplete_publication(state, &name, &path)?;
                    if created || state.entries[0].is_none() {
                        disk::sync_directory(root).map_err(write_uncertain)?;
                    }
                    store.clean_private_writes(state, &path, StorageArea::Live);
                    Ok(Claimed::Session(store.stamp(
                        state,
                        &name,
                        StorageArea::Live,
                        disk::entry_id(&metadata),
                    )))
                })
                .await?;
            match claimed {
                Claimed::Session(session) => return Ok(session),
                Claimed::Alias(actual) => id = actual,
            }
        }
    }

    async fn metadata(
        &self,
        session: &StoredSession,
        cancel: &CancellationToken,
    ) -> Result<Option<Document>> {
        self.cap(session)?
            .run(cancel, false, |state, path| match path {
                Some(path) => metadata::read(path),
                None => Ok(state.memory.metadata.clone()),
            })
            .await
    }

    async fn save_metadata(
        &self,
        session: &StoredSession,
        data: Document,
        cancel: &CancellationToken,
    ) -> Result<()> {
        save_metadata(&self.cap(session)?, data, cancel).await
    }

    async fn summaries(
        &self,
        area: StorageArea,
        cancel: CancellationToken,
    ) -> Result<ResultStream<StoredSummary>> {
        if area == StorageArea::Archived && self.root.is_some() {
            return self.archived_summaries(cancel).await;
        }
        let store = self.clone();
        let mut names = if let Some(path) = self.area(area) {
            scan::directories(self.jobs.clone(), path, cancel.clone()).await?
        } else {
            self.jobs.check(&cancel)?;
            let names = if area == StorageArea::Live {
                lock(&self.lanes)?.keys().cloned().collect()
            } else {
                Vec::new()
            };
            Box::pin(futures_util::stream::iter(names.into_iter().map(Ok)))
        };
        Ok(Box::pin(async_stream::try_stream! {
            while let Some(id) = names.next().await {
                if let Some(summary) = store.summary_id(&id?, area, None, &cancel).await? {
                    yield summary.stored;
                }
            }
        }))
    }

    async fn open_log(
        &self,
        session: &StoredSession,
        cancel: &CancellationToken,
    ) -> Result<Arc<dyn HistoryLog>> {
        let cap = self.cap(session)?;
        cap.run(cancel, false, |_, _| Ok(())).await?;
        Ok(Arc::new(Log {
            cap,
            sealed: Arc::default(),
        }))
    }

    async fn files(
        &self,
        session: &StoredSession,
        cancel: &CancellationToken,
    ) -> Result<Arc<dyn SessionFiles>> {
        let cap = self.cap(session)?;
        cap.run(cancel, false, |_, _| Ok(())).await?;
        Ok(Arc::new(cap))
    }

    async fn archive(&self, id: &str, cancel: &CancellationToken) -> Result<()> {
        self.move_by_id(id, MoveDirection::Archive, cancel).await
    }

    async fn restore(&self, id: &str, cancel: &CancellationToken) -> Result<()> {
        self.move_by_id(id, MoveDirection::Restore, cancel).await
    }

    async fn compress_archived(
        &self,
        budget: ArchiveBudget,
        cancel: &CancellationToken,
    ) -> Result<usize> {
        archive::compress(self, budget, cancel).await
    }
}

impl Log {
    async fn write<T: Send + 'static>(
        &self,
        cancel: &CancellationToken,
        operation: impl FnOnce(&mut State, Option<&Path>) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let sealed = self.sealed.clone();
        check_sealed(&sealed)?;
        self.cap
            .run(cancel, true, move |state, path| {
                check_sealed(&sealed)?;
                operation(state, path)
            })
            .await
    }
}

fn recovery_aux(key: &str) -> bool {
    matches!(
        key,
        crate::boundary::storage::INBOX_CHECKPOINT
            | "owner_history_uncertain"
            | "owner_metadata_uncertain"
            | "owner_tool_settings"
            | "pending_compact"
            | "pending_compact_write"
            | "pending_compact_apply"
    )
}

fn check_sealed(sealed: &AtomicBool) -> Result<()> {
    if sealed.load(Ordering::Acquire) {
        return Err(disk::changed("history handle is sealed"));
    }
    Ok(())
}

impl Log {
    async fn capture_records(
        &self,
        cancel: CancellationToken,
        for_catalog: bool,
    ) -> Result<ResultStream<HistoryRecord>> {
        let cap = self.cap.clone();
        let scope = cap.clone();
        let (snapshot, memory_limit) = scope
            .run(&cancel, false, move |state, path| {
                let snapshot = if cap.staging && state.stage.is_some() {
                    path.map(|path| scan::Snapshot::open(path, state.confirmed, cap.area))
                        .transpose()?
                        .flatten()
                } else {
                    cap.store.history_snapshot(state, &cap.id, cap.area)?
                };
                Ok((snapshot, state.memory.log.len()))
            })
            .await?;
        if let Some(snapshot) = snapshot {
            return Ok(scan::records(
                self.cap.store.jobs.clone(),
                snapshot,
                cancel,
                for_catalog,
            ));
        }
        let cap = self.cap.clone();
        Ok(Box::pin(async_stream::try_stream! {
            let mut offset = 0;
            while offset < memory_limit {
                let end = (offset + 32).min(memory_limit);
                let chunk = cap.run(&cancel, false, move |state, _| Ok(state.memory.log[offset..end].iter().map(|row| (**row).clone()).collect::<Vec<_>>())).await?;
                for row in chunk { yield row; }
                offset = end;
            }
        }))
    }
}

#[async_trait]
impl HistoryLog for Log {
    async fn records(&self, cancel: CancellationToken) -> Result<ResultStream<HistoryRecord>> {
        self.capture_records(cancel, false).await
    }

    async fn first_record_for_catalog(
        &self,
        cancel: CancellationToken,
    ) -> Result<Option<HistoryRecord>> {
        self.capture_records(cancel, true)
            .await?
            .next()
            .await
            .transpose()
    }

    async fn append_records(
        &self,
        records: Vec<HistoryRecord>,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let staging = self.cap.staging;
        self.write(cancel, move |state, path| {
            if records.is_empty() {
                return Ok(());
            }
            if let Some(path) = path {
                append::check_writable(state, Some(path))?;
                let bytes = disk::encode_history(&records)?;
                let session_path = path;
                let path = path.join(HISTORY);
                if !staging || state.stage.is_none() {
                    if state.confirmed.is_some() {
                        return Err(append::fenced("earlier history write requires recovery"));
                    }
                    let mut file = append::open_history(session_path)?;
                    append::write_live(state, session_path, &records, bytes, &mut file)?;
                } else {
                    let mut file =
                        disk::regular(&path, true)?.expect("create option returns a file");
                    disk::append(&mut file, &bytes, &mut state.confirmed)?;
                }
            } else {
                state.memory.append(records);
            }
            Ok(())
        })
        .await
    }

    async fn read_aux(
        &self,
        key: &str,
        cancel: &CancellationToken,
    ) -> Result<Option<crate::boundary::json::OwnedDocument>> {
        let name = disk::aux_name(key)?;
        let strict = key != "pending_compact" && recovery_aux(key);
        let sealed = self.sealed.clone();
        let live = self.cap.area == StorageArea::Live;
        self.cap
            .run(cancel, false, move |state, path| match path {
                Some(path) => {
                    let value = disk::read_aux(
                        &path.join(&name),
                        live && !sealed.load(Ordering::Acquire),
                        strict,
                    )?;
                    if strict && !state.synced_aux.contains(&name) {
                        disk::sync_directory(path).map_err(write_uncertain)?;
                        state.synced_aux.insert(name);
                    }
                    Ok(value)
                }
                None => Ok(state.memory.aux.get(&name).cloned()),
            })
            .await
    }

    async fn write_aux_owned(
        &self,
        key: &str,
        data: crate::boundary::json::OwnedDocument,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let name = disk::aux_name(key)?;
        let durable = recovery_aux(key);
        self.write(cancel, move |state, path| match path {
            Some(path) => {
                state.synced_aux.remove(&name);
                disk::write_aux(&path.join(&name), &data, durable)?;
                if durable {
                    disk::sync_directory(path).map_err(write_uncertain)?;
                    state.synced_aux.insert(name);
                }
                Ok(())
            }
            None => {
                let data = if name == "pending_compact.json" {
                    super::json::memory_pending(&data).into()
                } else {
                    data
                };
                state.memory.aux.insert(name, data);
                Ok(())
            }
        })
        .await
    }

    async fn delete_aux(&self, key: &str, cancel: &CancellationToken) -> Result<()> {
        let name = disk::aux_name(key)?;
        let durable = recovery_aux(key);
        self.write(cancel, move |state, path| {
            if let Some(path) = path {
                state.synced_aux.remove(&name);
                disk::optional(fs::remove_file(path.join(&name)))?;
                if durable {
                    disk::sync_directory(path).map_err(write_uncertain)?;
                    state.synced_aux.insert(name);
                }
            } else {
                state.memory.aux.remove(&name);
            }
            Ok(())
        })
        .await
    }

    async fn seal(&self) -> Result<()> {
        self.sealed.store(true, Ordering::Release);
        let lane = self.cap.store.lane(&self.cap.id)?;
        let _settled = lane.lane.order.lock().await;
        Ok(())
    }
}

fn digest_matches(id: &str, data: &[u8]) -> bool {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    Sha256::digest(data)
        .iter()
        .zip(id.as_bytes().as_chunks::<2>().0)
        .all(|(&byte, pair)| *pair == [HEX[(byte >> 4) as usize], HEX[(byte & 15) as usize]])
}

fn sync_bucket(session: &Path, bucket: &Path) -> Result<()> {
    disk::sync_directory(bucket)
        .and_then(|()| disk::sync_directory(session))
        .map_err(write_uncertain)
}

fn bucket(path: &Path, name: &str, create: bool) -> Result<Option<PathBuf>> {
    let path = path.join(name);
    if create {
        disk::mkdir(&path)?;
    }
    Ok(disk::directory(&path)?.map(|_| path))
}

#[async_trait]
impl MediaReader for Capability {
    async fn read(&self, id: &str, cancel: &CancellationToken) -> Result<Option<Bytes>> {
        disk::media_id(id)?;
        let id = id.to_owned();
        self.run(cancel, false, move |state, path| match path {
            Some(path) => match bucket(path, "media", false)? {
                Some(dir) => Ok(disk::read_bytes(&dir.join(id))?.map(Bytes::from)),
                None => Ok(None),
            },
            None => Ok(state.memory.media.get(&id).cloned()),
        })
        .await
    }

    async fn path(&self, id: &str, cancel: &CancellationToken) -> Result<Option<PathBuf>> {
        disk::media_id(id)?;
        let id = id.to_owned();
        self.run(cancel, false, move |_, path| {
            let Some(path) = path else { return Ok(None) };
            let Some(dir) = bucket(path, "media", false)? else {
                return Ok(None);
            };
            let asset = dir.join(id);
            Ok(disk::regular(&asset, false)?.map(|_| asset))
        })
        .await
    }
}

#[async_trait]
impl SessionFiles for Capability {
    async fn media_exists(&self, id: &str, cancel: &CancellationToken) -> Result<bool> {
        disk::media_id(id)?;
        let id = id.to_owned();
        self.run(cancel, false, move |state, path| {
            let Some(path) = path else {
                return Ok(state.memory.media.contains_key(&id));
            };
            let Some(dir) = bucket(path, "media", false)? else {
                return Ok(false);
            };
            match disk::optional(fs::symlink_metadata(dir.join(id)))? {
                None => Ok(false),
                Some(info) if info.is_file() => Ok(true),
                Some(_) => Err(disk::changed("media entry is not a regular file")),
            }
        })
        .await
    }

    async fn write_media(&self, id: &str, bytes: Bytes, cancel: &CancellationToken) -> Result<()> {
        disk::media_id(id)?;
        let id = id.to_owned();
        self.run(cancel, true, move |state, path| {
            let existing = match path {
                Some(path) => bucket(path, "media", false)?
                    .map(|p| disk::regular(&p.join(&id), false))
                    .transpose()?
                    .flatten()
                    .is_some(),
                None => state.memory.media.contains_key(&id),
            };
            if existing {
                return path.map_or(Ok(()), |path| sync_bucket(path, &path.join("media")));
            }
            if !digest_matches(&id, &bytes) {
                return Err(disk::invalid("media content-address mismatch"));
            }
            if let Some(path) = path {
                let dir = bucket(path, "media", true)?.ok_or_else(missing)?;
                disk::atomic_visible(&dir.join(&id), &bytes)?;
                sync_bucket(path, &dir)
            } else {
                state.memory.media.insert(id, bytes);
                Ok(())
            }
        })
        .await
    }

    async fn write_file(
        &self,
        name: &str,
        bytes: Bytes,
        cancel: &CancellationToken,
    ) -> Result<FileRef> {
        disk::file_name(name)?;
        let name = name.to_owned();
        self.run(cancel, true, move |state, path| {
            let session = path;
            let dir = session
                .map(|path| bucket(path, "files", true))
                .transpose()?
                .flatten();
            let mut candidate = name.clone();
            for number in 2.. {
                let len = bytes.len() as u64;
                if let Some(dir) = dir.as_ref() {
                    let path = dir.join(&candidate);
                    match disk::optional(fs::symlink_metadata(&path))? {
                        None => {
                            disk::atomic_visible(&path, &bytes)?;
                            sync_bucket(session.expect("file storage"), dir)?;
                            let real = disk::actual_name(
                                &path,
                                &fs::symlink_metadata(&path).map_err(disk::io)?,
                            )?;
                            return Ok(FileRef {
                                path: Some(dir.join(&real)),
                                name: real,
                                bytes: len,
                            });
                        }
                        Some(info)
                            if info.is_file()
                                && info.len() == len
                                && disk::read_bytes(&path)?.as_deref() == Some(&bytes) =>
                        {
                            sync_bucket(session.expect("file storage"), dir)?;
                            let real = disk::actual_name(&path, &info)?;
                            return Ok(FileRef {
                                path: Some(dir.join(&real)),
                                name: real,
                                bytes: len,
                            });
                        }
                        _ => {}
                    }
                } else if let Some(existing) = state.memory.files.get(&candidate) {
                    if *existing == bytes {
                        return Ok(FileRef {
                            path: None,
                            name: candidate,
                            bytes: len,
                        });
                    }
                } else {
                    state.memory.files.insert(candidate.clone(), bytes);
                    return Ok(FileRef {
                        path: None,
                        name: candidate,
                        bytes: len,
                    });
                }
                candidate = match name.rsplit_once('.') {
                    Some((stem, suffix)) => format!("{stem}-{number}.{suffix}"),
                    None => format!("{name}-{number}"),
                };
                disk::file_name(&candidate)?;
            }
            unreachable!("file name disambiguation is bounded by maximum name length")
        })
        .await
    }
}
