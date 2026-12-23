mod append;
mod archive_index;
mod fork;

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
use tokio::sync::{Mutex as AsyncMutex, Semaphore};

use crate::boundary::storage::{
    ArchiveBudget, FileRef, HistoryLog, MediaReader, SessionFiles, SessionStore, StorageArea,
    StoredSession, StoredSummary,
};
use crate::boundary::{CancellationToken, Document, ErrorKind, GatewayError, Result, ResultStream};

use super::{
    archive,
    disk::{self, GZIP, HISTORY, METADATA},
    executor::{Jobs, cancelled, overloaded},
    scan,
};

const SESSION_ADMITTED: usize = 8;

#[derive(Clone)]
pub(super) struct Store {
    pub root: Option<PathBuf>,
    pub jobs: Arc<Jobs>,
    lanes: Arc<Mutex<HashMap<String, LaneEntry>>>,
    sequence: Arc<AtomicU64>,
    moves: Arc<NamespaceMoves>,
    forks: Arc<Semaphore>,
    archive_index: Arc<AsyncMutex<()>>,
    index_slots: Arc<Semaphore>,
    namespace: Arc<Namespace>,
}

#[derive(Default)]
struct NamespaceMoves {
    active: AtomicUsize,
    revision: AtomicU64,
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
}

impl Namespace {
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
    queue: Arc<Semaphore>,
    order: Arc<AsyncMutex<()>>,
    data: Mutex<State>,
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
    pub confirmed: Option<u64>,
    pub lineage: Option<(String, String)>,
    memory: Memory,
    stage: Option<fork::Stage>,
    fork_sync: Option<u64>,
    move_sync: bool,
    intent: Option<append::Proof>,
}

impl State {
    fn retained(&self) -> bool {
        self.stage.is_some() || self.entries.iter().any(Option::is_some)
    }
}

struct Generation {
    identity: String,
    number: u64,
}

#[derive(Default)]
struct Memory {
    metadata: Option<Document>,
    log: Vec<Arc<Document>>,
    aux: HashMap<String, Document>,
    media: HashMap<String, Bytes>,
    files: HashMap<String, Bytes>,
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

fn write_uncertain(error: GatewayError) -> GatewayError {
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
            }),
            root,
            jobs,
            lanes: Arc::default(),
            sequence: Arc::new(AtomicU64::new(uuid::Uuid::new_v4().as_u128() as u64)),
            moves: Arc::default(),
            forks: Arc::new(Semaphore::new(16)),
            archive_index: Arc::default(),
            index_slots: Arc::new(Semaphore::new(8)),
        }
    }

    pub(super) fn memory_peer(&self) -> Self {
        let mut memory = Self::new(None, self.jobs.clone());
        memory.namespace = self.namespace.clone();
        memory.forks = self.forks.clone();
        memory
    }

    pub fn area(&self, area: StorageArea) -> Option<PathBuf> {
        self.root.as_ref().map(|root| match area {
            StorageArea::Live => root.clone(),
            StorageArea::Archived => disk::archive_root(root),
        })
    }

    fn lane(&self, id: &str) -> Result<LaneLease> {
        let mut lanes = lock(&self.lanes)?;
        let entry = lanes.entry(id.into()).or_insert_with(|| LaneEntry {
            lane: Arc::new(Lane {
                queue: Arc::new(Semaphore::new(SESSION_ADMITTED)),
                order: Arc::default(),
                data: Mutex::default(),
                retained: AtomicBool::default(),
            }),
            leases: 0,
        });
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
        let admission = self.jobs.admit(cancel)?;
        let lease = self.lane(id)?;
        let queued = lease
            .lane
            .queue
            .clone()
            .try_acquire_owned()
            .map_err(|_| overloaded())?;
        let order = tokio::select! {
            biased;
            _ = self.jobs.stop.cancelled() => return Err(cancelled()),
            _ = cancel.cancelled() => return Err(cancelled()),
            guard = lease.lane.order.clone().lock_owned() => guard,
        };
        self.jobs
            .accepted(cancel, admission, false, move || {
                let (_order, _queued) = (order, queued);
                let mut state = lock(&lease.lane.data)?;
                let result = operation(&mut state);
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
        let store = self.clone();
        let name = id.to_owned();
        let root = root.clone();
        self.at(id, cancel, move |_| {
            for _ in 0..4 {
                let revision = store.moves.revision.load(Ordering::SeqCst);
                let result = canonical_on_disk(&root, &name);
                match result {
                    Ok(Some(actual)) => return Ok(Some(actual)),
                    Err(error) if error.kind != ErrorKind::Conflict => return Err(error),
                    other if store.moves.unchanged(revision) => return other,
                    _ => {}
                }
            }
            Err(disk::changed(
                "session directories moved during alias resolution",
            ))
        })
        .await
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

    fn move_session(
        &self,
        state: &mut State,
        id: &str,
        from: StorageArea,
        cancel: &CancellationToken,
    ) -> Result<Option<Option<ArchiveEntry>>> {
        let to = if from == StorageArea::Live {
            StorageArea::Archived
        } else {
            StorageArea::Live
        };
        let Some(root) = &self.root else {
            return Err(disk::changed("memory sessions cannot be archived"));
        };
        let existing = self
            .owned_dir(id, from)
            .map_err(|error| archive_move_error(id, from, error))?;
        let target_parent = self.area(to).expect("file store");
        let destination = (|| {
            if disk::directory(&target_parent)?.is_none() {
                return Ok(None);
            }
            disk::optional(fs::symlink_metadata(target_parent.join(id)))
        })()
        .map_err(|error| archive_move_error(id, from, error))?;
        if existing.is_some() && destination.is_some() {
            return Err(disk::changed(&format!(
                "session '{id}' exists in both live and archive dirs"
            )));
        }
        let destination = destination.filter(Metadata::is_dir);
        match (&existing, &destination) {
            (None, Some(_)) => {
                if state.move_sync {
                    self.sync_move(root)?;
                    state.move_sync = false;
                }
                return Ok(None);
            }
            (None, None) => return Err(missing()),
            _ => {}
        }
        if state.move_sync {
            return Err(append::fenced(
                "previous archive move requires directory sync",
            ));
        }
        let (path, _) = existing.expect("matched an existing session");
        let archive = disk::archive_root(root);
        let info = if from == StorageArea::Live {
            append::check_writable(state, Some(&path))?;
            if state.confirmed.is_some() || state.fork_sync.is_some() {
                return Err(append::fenced("pending tail repair before archive"));
            }
            let metadata = disk::json_object(&path.join(METADATA))?.unwrap_or_default();
            if !content_on_disk(&path, Some(&metadata))? {
                return Ok(None);
            }
            disk::mkdir(&archive).map_err(|error| archive_move_error(id, from, error))?;
            let title = if metadata
                .get("session_name")
                .and_then(Value::as_str)
                .is_none_or(str::is_empty)
            {
                let snapshot = archive_title(
                    scan::Snapshot::open(&path, None, from),
                    StorageArea::Archived,
                    id,
                )?;
                match snapshot {
                    Some(snapshot) => archive_title(
                        scan::snapshot_title(snapshot, cancel, &self.jobs.stop),
                        StorageArea::Archived,
                        id,
                    )?,
                    None => None,
                }
            } else {
                None
            };
            Some((metadata, title))
        } else {
            archive::unpack(&path, &self.jobs.stop, cancel)
                .map_err(|error| archive_move_error(id, from, error))?;
            None
        };
        self.jobs.check(cancel)?;
        let target = target_parent.join(id);
        let entry = if let Some((metadata, title)) = info {
            let timestamp = chrono::Local::now()
                .format("%Y-%m-%dT%H:%M:%S%.6f")
                .to_string();
            archive_index::put_stamp(&path, &timestamp)?;
            Some(archive_index::entry(&metadata, id, title, Some(timestamp)))
        } else {
            None
        };
        {
            let memory = lock(&self.namespace.gate)?;
            if to == StorageArea::Live && (memory.contains(id) || self.namespace.reserved(id)?) {
                return Err(disk::changed("live destination has a different owner"));
            }
            self.jobs.check(cancel)?;
            self.moves
                .rename_locked(&path, &target)
                .map_err(|error| archive_move_error(id, from, error))?;
        }
        state.entries = [None, None];
        state.lineage = None;
        state.move_sync = true;
        self.sync_move(root)?;
        state.move_sync = false;
        Ok(Some(entry))
    }

    fn sync_move(&self, root: &Path) -> Result<()> {
        for directory in [root.to_owned(), disk::archive_root(root)] {
            disk::sync_directory(&directory).map_err(write_uncertain)?;
        }
        Ok(())
    }

    pub(super) fn history_snapshot(
        &self,
        state: &mut State,
        id: &str,
        area: StorageArea,
    ) -> Result<Option<scan::Snapshot>> {
        let Some((path, metadata)) = self.owned_dir(id, area)? else {
            return Ok(None);
        };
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
                if write && state.move_sync {
                    return Err(append::fenced("archive move requires directory sync"));
                }
                if write && state.fork_sync == Some(cap.generation) {
                    return Err(append::fenced("fork publication requires directory sync"));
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

async fn save_metadata(
    cap: &Capability,
    mut data: Document,
    cancel: &CancellationToken,
) -> Result<()> {
    cap.run(cancel, true, move |state, path| {
        data.retain(|_, value| !value.is_null());
        if let Some(path) = path {
            let target = path.join(METADATA);
            if data.is_empty() && disk::regular(&target, false)?.is_none() {
                return Ok(());
            }
            disk::write_object(&target, &data)
        } else {
            if !data.is_empty() || state.memory.metadata.is_some() {
                state.memory.metadata = Some(data);
            }
            Ok(())
        }
    })
    .await
}

fn canonical_on_disk(root: &Path, id: &str) -> Result<Option<String>> {
    for parent in [root.to_owned(), disk::archive_root(root)] {
        if !disk::optional(fs::symlink_metadata(&parent))?.is_some_and(|info| info.is_dir()) {
            continue;
        }
        let path = parent.join(id);
        if let Some(metadata) = disk::optional(fs::symlink_metadata(&path))? {
            if metadata.is_dir() {
                return disk::actual_name(&path, &metadata).map(Some);
            }
            if metadata.is_symlink() {
                return Err(disk::changed(
                    "storage directory is occupied by a symbolic link",
                ));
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

fn content_on_disk(path: &Path, metadata: Option<&Document>) -> Result<bool> {
    Ok(listed(metadata)
        || disk::regular(&path.join(HISTORY), false)?.is_some()
        || disk::regular(&path.join(GZIP), false)?.is_some())
}

#[async_trait]
impl SessionStore for Store {
    async fn resolve(&self, id: &str, cancel: &CancellationToken) -> Result<Option<StoredSession>> {
        let Some(id) = self.canonical(id, cancel).await? else {
            return Ok(None);
        };
        let store = self.clone();
        let name = id.clone();
        self.at(&id, cancel, move |state| store.resolved_at(state, &name))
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
                    if state.fork_sync.is_some() || state.move_sync {
                        return Err(append::fenced("session directory requires sync"));
                    }
                    let mut memory = lock(&store.namespace.gate)?;
                    if store.namespace.reserved(&name)? {
                        return Err(disk::changed("session is reserved by a fork"));
                    }
                    if store.namespace.archive_exists(&name)? {
                        return Err(archived());
                    }
                    let Some(root) = &store.root else {
                        if let Some(file) = &store.namespace.file_root
                            && disk::directory(&file.join(&name))?.is_some()
                        {
                            return Err(disk::changed("session is owned by file storage"));
                        }
                        memory.insert(name.clone());
                        return Ok(Claimed::Session(store.stamp(
                            state,
                            &name,
                            StorageArea::Live,
                            String::new(),
                        )));
                    };
                    if memory.contains(&name) {
                        return Err(disk::changed("session is owned by memory storage"));
                    }
                    let path = root.join(&name);
                    let mut created = false;
                    if disk::directory(&path)?.is_none() {
                        disk::mkdir(&path)?;
                        created = true;
                    }
                    drop(memory);
                    if created || state.entries[0].is_none() {
                        disk::sync_directory(root).map_err(write_uncertain)?;
                    }
                    let metadata = fs::symlink_metadata(&path).map_err(disk::io)?;
                    let actual = disk::actual_name(&path, &metadata)?;
                    if actual != name {
                        return Ok(Claimed::Alias(actual));
                    }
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
                Some(path) => disk::json_object(&path.join(METADATA)),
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
        self.move_by_id(id, StorageArea::Live, cancel).await
    }

    async fn restore(&self, id: &str, cancel: &CancellationToken) -> Result<()> {
        self.move_by_id(id, StorageArea::Archived, cancel).await
    }

    async fn compress_archived(
        &self,
        budget: ArchiveBudget,
        cancel: &CancellationToken,
    ) -> Result<usize> {
        archive::compress(self, budget, cancel).await
    }
}

impl Store {
    async fn move_by_id(
        &self,
        id: &str,
        area: StorageArea,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let id = self.canonical(id, cancel).await?.ok_or_else(missing)?;
        let store = self.clone();
        let name = id.clone();
        let request = cancel.clone();
        let moved = self
            .at(&id, cancel, move |state| {
                store.move_session(state, &name, area, &request)
            })
            .await?;
        if let Some(entry) = moved {
            self.update_archive_index(&id, entry, cancel).await;
        }
        Ok(())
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

fn check_sealed(sealed: &AtomicBool) -> Result<()> {
    if sealed.load(Ordering::Acquire) {
        return Err(disk::changed("history handle is sealed"));
    }
    Ok(())
}

#[async_trait]
impl HistoryLog for Log {
    async fn records(&self, cancel: CancellationToken) -> Result<ResultStream<Document>> {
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
            return Ok(scan::records(self.cap.store.jobs.clone(), snapshot, cancel));
        }
        let cap = self.cap.clone();
        Ok(Box::pin(async_stream::try_stream! {
            let mut offset = 0;
            while offset < memory_limit {
                let end = (offset + 32).min(memory_limit);
                let chunk = cap.run(&cancel, false, move |state, _| Ok(state.memory.log[offset..end].to_vec())).await?;
                for row in chunk { yield (*row).clone(); }
                offset = end;
            }
        }))
    }

    async fn append(&self, records: Vec<Document>, cancel: &CancellationToken) -> Result<()> {
        let staging = self.cap.staging;
        self.write(cancel, move |state, path| {
            if records.is_empty() {
                return Ok(());
            }
            for record in &records {
                super::json::check_depth(record)?;
            }
            if let Some(path) = path {
                append::check_writable(state, Some(path))?;
                let bytes = disk::history_payload(&records)?;
                let session_path = path;
                let path = path.join(HISTORY);
                if !staging || state.stage.is_none() {
                    if state.confirmed.is_some() {
                        return Err(append::fenced("earlier history write requires recovery"));
                    }
                    let mut file =
                        disk::regular(&path, true)?.expect("create option returns a file");
                    append::write_live(state, session_path, &records, &bytes, &mut file)?;
                } else {
                    let mut file =
                        disk::regular(&path, true)?.expect("create option returns a file");
                    disk::append(&mut file, &bytes, &mut state.confirmed)?;
                }
            } else {
                state.memory.log.extend(records.into_iter().map(Arc::new));
            }
            Ok(())
        })
        .await
    }

    async fn read_aux(&self, key: &str, cancel: &CancellationToken) -> Result<Option<Document>> {
        let name = disk::aux_name(key)?;
        let strict = key == crate::boundary::storage::INBOX_CHECKPOINT;
        let sealed = self.sealed.clone();
        let live = self.cap.area == StorageArea::Live;
        self.cap
            .run(cancel, false, move |state, path| match path {
                Some(path) => disk::read_aux(
                    &path.join(name),
                    live && !sealed.load(Ordering::Acquire),
                    strict,
                ),
                None => Ok(state.memory.aux.get(&name).cloned()),
            })
            .await
    }

    async fn write_aux(&self, key: &str, data: Document, cancel: &CancellationToken) -> Result<()> {
        let name = disk::aux_name(key)?;
        let durable = key == crate::boundary::storage::INBOX_CHECKPOINT;
        self.write(cancel, move |state, path| match path {
            Some(path) => {
                disk::write_object(&path.join(name), &data)?;
                if durable {
                    disk::sync_directory(path)?;
                }
                Ok(())
            }
            None => {
                state.memory.aux.insert(name, data);
                Ok(())
            }
        })
        .await
    }

    async fn delete_aux(&self, key: &str, cancel: &CancellationToken) -> Result<()> {
        let name = disk::aux_name(key)?;
        let durable = key == crate::boundary::storage::INBOX_CHECKPOINT;
        self.write(cancel, move |state, path| {
            if let Some(path) = path {
                let removed = disk::optional(fs::remove_file(path.join(name)))?;
                if durable && removed.is_some() {
                    disk::sync_directory(path)?;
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
        if self.store.root.is_some() {
            return Ok(self.path(id, cancel).await?.is_some());
        }
        disk::media_id(id)?;
        let id = id.to_owned();
        self.run(cancel, false, move |state, _| {
            Ok(state.memory.media.contains_key(&id))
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
                return Ok(());
            }
            if !digest_matches(&id, &bytes) {
                return Err(disk::invalid("media content-address mismatch"));
            }
            if let Some(path) = path {
                let dir = bucket(path, "media", true)?.ok_or_else(missing)?;
                disk::atomic(&dir.join(&id), &bytes)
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
            let dir = path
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
                            disk::atomic(&path, &bytes)?;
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
