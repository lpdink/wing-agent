use std::{
    collections::HashSet,
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU8, Ordering},
    },
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::boundary::storage::{HistoryLog, StorageArea, StoredSession};
use crate::boundary::{CancellationToken, Document, ErrorKind, GatewayError, Result};

use super::{
    Capability, HistoryBoundary, Log, State, Store, check_sealed, disk, lock, scan, version,
};

pub(super) const INTENT: &str = ".append-pending.json";
const FIRST: &str = ".wing-first-append";
const FIRST_MARK: &[u8] = b"wing-first-append-v1\n";

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PersistedProof {
    version: u8,
    digest: [u8; 32],
    proof: Box<serde_json::value::RawValue>,
}

const MAX_PROOF: u64 = 1024 * 1024;
const MAX_RECORDS: usize = 4096;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum AppendOutcome {
    RolledBack,
    Committed,
    Uncertain,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AppendRecovery {
    /// Sync the exact candidate, or prove that the file is already at the recorded boundary.
    Confirm,
    /// Discard an exact candidate or a proven prefix on the original inode.
    RollBack,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PendingAppend {
    transaction: Uuid,
    uuids: Vec<String>,
    #[serde(skip)]
    receipt: Arc<Mutex<Option<(u64, AppendOutcome)>>>,
}

impl PendingAppend {
    fn new(uuids: Vec<String>) -> Self {
        Self {
            transaction: Uuid::new_v4(),
            uuids,
            receipt: Arc::default(),
        }
    }

    pub fn transaction(&self) -> Uuid {
        self.transaction
    }
    pub fn uuids(&self) -> &[String] {
        &self.uuids
    }
}

impl PartialEq for PendingAppend {
    fn eq(&self, other: &Self) -> bool {
        self.transaction == other.transaction && self.uuids == other.uuids
    }
}

impl Eq for PendingAppend {}

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct Proof {
    candidate: PendingAppend,
    inode: String,
    offset: u64,
    length: u64,
    digest: [u8; 32],
    first: bool,
    #[serde(skip)]
    prefix: Option<(Arc<disk::EncodedHistory>, bool)>,
    #[serde(skip)]
    ticket: Option<Arc<AtomicU8>>,
}

#[derive(Clone)]
pub struct AppendTicket {
    candidate: PendingAppend,
    capability: Capability,
    outcome: Arc<AtomicU8>,
}

impl AppendTicket {
    pub fn candidate(&self) -> &PendingAppend {
        &self.candidate
    }

    fn outcome(&self) -> AppendOutcome {
        match self.outcome.load(Ordering::Acquire) {
            value if value == AppendOutcome::RolledBack as u8 => AppendOutcome::RolledBack,
            value if value == AppendOutcome::Committed as u8 => AppendOutcome::Committed,
            _ => AppendOutcome::Uncertain,
        }
    }
}

pub struct TrackedHistory {
    pub history: Arc<dyn HistoryLog>,
    log: Arc<Log>,
}

pub struct AppendAttempt {
    ticket: AppendTicket,
    records: Vec<Document>,
    log: Arc<Log>,
    guard: AttemptGuard,
}

struct AttemptGuard {
    outcome: Arc<AtomicU8>,
    io_started: bool,
}

impl Drop for AttemptGuard {
    fn drop(&mut self) {
        if !self.io_started {
            self.outcome
                .store(AppendOutcome::RolledBack as u8, Ordering::Release);
        }
    }
}

impl TrackedHistory {
    pub fn prepare(&self, records: Vec<Document>) -> Result<AppendAttempt> {
        check_sealed(&self.log.sealed)?;
        let uuids = records
            .iter()
            .filter_map(|record| record.get("uuid").and_then(|value| value.as_str()))
            .collect::<Vec<_>>();
        if uuids.len() != records.len() || !valid_uuids(&uuids) {
            return Err(disk::invalid(
                "tracked history needs a bounded batch of unique record UUIDs",
            ));
        }
        let outcome = Arc::new(AtomicU8::new(AppendOutcome::Uncertain as u8));
        let ticket = AppendTicket {
            candidate: PendingAppend::new(uuids.into_iter().map(str::to_owned).collect()),
            capability: self.log.cap.clone(),
            outcome: outcome.clone(),
        };
        Ok(AppendAttempt {
            ticket,
            records,
            log: self.log.clone(),
            guard: AttemptGuard {
                outcome,
                io_started: false,
            },
        })
    }
}

impl AppendAttempt {
    pub fn ticket(&self) -> AppendTicket {
        self.ticket.clone()
    }

    pub async fn commit(self, cancel: &CancellationToken) -> Result<()> {
        self.commit_checked(None, cancel, write_marked).await
    }

    pub async fn commit_if(
        self,
        expected: &HistoryBoundary,
        cancel: &CancellationToken,
    ) -> Result<()> {
        expected.check_scope(&self.log.cap)?;
        self.commit_checked(Some(expected.clone()), cancel, write_marked)
            .await
    }

    #[cfg(test)]
    async fn commit_with(
        self,
        cancel: &CancellationToken,
        write: impl FnOnce(&mut State, &Path, &mut File, Proof, &[u8]) -> Result<()> + Send + 'static,
    ) -> Result<()> {
        self.commit_checked(None, cancel, write).await
    }

    async fn commit_checked(
        self,
        expected: Option<HistoryBoundary>,
        cancel: &CancellationToken,
        write: impl FnOnce(&mut State, &Path, &mut File, Proof, &[u8]) -> Result<()> + Send + 'static,
    ) -> Result<()> {
        let Self {
            ticket,
            records,
            log,
            mut guard,
        } = self;
        let jobs = log.cap.store.jobs.clone();
        let admission = jobs.charge_history(&records, cancel).await?;
        log.write(cancel, move |state, path| {
            let _bytes = admission;
            version::check_available(state, path)?;
            for record in &records {
                crate::storage::json::check_depth(record)?;
            }
            if let Some(path) = path {
                let payload = Arc::new(disk::encode_history(
                    &records,
                    Some(jobs.append_bytes.clone()),
                )?);
                let mut file = match &expected {
                    Some(boundary) => boundary.open_checked(path)?,
                    None => open_history(path)?,
                };
                let mut proof = Proof::with_payload(
                    ticket.candidate,
                    &mut file,
                    payload.clone(),
                    first_marker(path)?,
                )?;
                proof.ticket = Some(ticket.outcome);
                guard.io_started = true;
                let attempted = write(state, path, &mut file, proof, &payload);
                if state.intent.is_some() {
                    return attempted;
                }
                let outcome = if attempted.is_ok() {
                    AppendOutcome::Committed
                } else {
                    AppendOutcome::RolledBack
                };
                guard.outcome.store(outcome as u8, Ordering::Release);
                attempted
            } else {
                if let Some(boundary) = expected {
                    boundary.check_memory(state)?;
                }
                state.memory.append(records, &jobs)?;
                guard.io_started = true;
                guard
                    .outcome
                    .store(AppendOutcome::Committed as u8, Ordering::Release);
                Ok(())
            }
        })
        .await
    }
}

fn write_marked(
    state: &mut State,
    path: &Path,
    file: &mut impl disk::HistoryFile,
    proof: Proof,
    payload: &[u8],
) -> Result<()> {
    state.intent = Some(proof);
    install_proof(
        path,
        state.intent.as_ref().expect("in-memory intent attached"),
    )?;
    let before = file.version_metadata().ok();
    let attempted = disk::append(file, payload, &mut state.confirmed);
    if attempted.is_ok() {
        advance_lineage(state, before, file);
    } else {
        state.lineage = None;
    }
    if state.confirmed.is_some() {
        return attempted.map_err(|error| GatewayError {
            kind: ErrorKind::WriteUncertain,
            detail: "history write outcome unknown; append recovery is required".into(),
            source: Some(error.into()),
        });
    }
    let proof = state.intent.as_ref().expect("append intent attached");
    if attempted.is_err() {
        remove_first(path, proof)?;
    }
    clear_proof(path, proof.first)?;
    state.history_became_visible |= proof.first && attempted.is_ok();
    state.intent = None;
    attempted
}

pub(super) fn write_live(
    state: &mut State,
    path: &Path,
    records: &[Document],
    bytes: disk::EncodedHistory,
    file: &mut File,
) -> Result<()> {
    write_live_inner(state, path, records, Arc::new(bytes), file, write_marked)
}

#[cfg(test)]
fn write_live_with(
    state: &mut State,
    path: &Path,
    records: &[Document],
    bytes: &[u8],
    file: &mut File,
    write: impl FnOnce(&mut State, &Path, &mut File, Proof, &[u8]) -> Result<()>,
) -> Result<()> {
    write_live_inner(
        state,
        path,
        records,
        Arc::new(disk::EncodedHistory::for_test(bytes.to_vec())),
        file,
        write,
    )
}

fn write_live_inner(
    state: &mut State,
    path: &Path,
    records: &[Document],
    bytes: Arc<disk::EncodedHistory>,
    file: &mut File,
    write: impl FnOnce(&mut State, &Path, &mut File, Proof, &[u8]) -> Result<()>,
) -> Result<()> {
    let ids: Vec<_> = records
        .iter()
        .filter_map(|row| row.get("uuid")?.as_str())
        .collect();
    let uuids = if ids.len() == records.len() && valid_uuids(&ids) {
        ids.into_iter().map(str::to_owned).collect()
    } else {
        Vec::new()
    };
    let proof = Proof::with_payload(
        PendingAppend::new(uuids),
        file,
        bytes.clone(),
        first_marker(path)?,
    )?;
    write(state, path, file, proof, &bytes)
}

pub(super) fn advance_lineage(
    state: &mut State,
    before: Option<std::fs::Metadata>,
    file: &impl disk::HistoryFile,
) {
    if let Some((key, _)) = state.lineage.as_mut() {
        if before.is_some_and(|meta| *key == scan::version_key(false, false, &meta))
            && let Ok(meta) = file.version_metadata()
        {
            *key = scan::version_key(false, false, &meta);
        } else {
            state.lineage = None;
        }
    }
}

fn valid_uuids<T: AsRef<str>>(uuids: &[T]) -> bool {
    if uuids.is_empty() || uuids.len() > MAX_RECORDS {
        return false;
    }
    let mut seen = HashSet::new();
    uuids.iter().all(|value| {
        let id = value.as_ref();
        !id.is_empty()
            && id.len() <= 128
            && id
                .bytes()
                .all(|byte| byte.is_ascii_graphic() && !matches!(byte, b'"' | b'\\'))
            && seen.insert(id)
    })
}

impl Store {
    pub async fn tracked_history(
        &self,
        session: &StoredSession,
        cancel: &CancellationToken,
    ) -> Result<TrackedHistory> {
        let cap = self.cap(session)?;
        cap.run(cancel, true, |_, _| Ok(())).await?;
        let log = Arc::new(Log {
            cap,
            sealed: Arc::default(),
        });
        Ok(TrackedHistory {
            history: log.clone(),
            log,
        })
    }

    pub async fn verify_append(
        &self,
        session: &StoredSession,
        ticket: &AppendTicket,
        cancel: &CancellationToken,
    ) -> Result<AppendOutcome> {
        if session.generation != ticket.capability.generation
            || session.id != ticket.capability.id
            || session.area != StorageArea::Live
            || !Arc::ptr_eq(&self.lanes, &ticket.capability.store.lanes)
        {
            return Ok(AppendOutcome::Uncertain);
        }
        let ticket = ticket.clone();
        let result = self
            .cap(session)?
            .run(cancel, false, move |_, _| Ok(ticket.outcome()))
            .await;
        match result {
            Err(error)
                if matches!(
                    error.kind,
                    ErrorKind::NotFound | ErrorKind::Conflict | ErrorKind::SessionArchived
                ) =>
            {
                Ok(AppendOutcome::Uncertain)
            }
            other => other,
        }
    }

    pub async fn pending_append(
        &self,
        session: &StoredSession,
        cancel: &CancellationToken,
    ) -> Result<Option<PendingAppend>> {
        self.cap(session)?
            .run(cancel, false, |state, path| {
                if let Some(path) = path
                    && state.intent.is_none()
                {
                    state.intent = read_proof(path)?;
                }
                Ok(state.intent.as_ref().map(|proof| proof.candidate.clone()))
            })
            .await
    }

    pub async fn recover_append(
        &self,
        session: &StoredSession,
        candidate: &PendingAppend,
        action: AppendRecovery,
        cancel: &CancellationToken,
    ) -> Result<AppendOutcome> {
        let candidate = candidate.clone();
        let generation = session.generation;
        self.cap(session)?
            .run(cancel, true, move |state, path| {
                let Some(path) = path else {
                    return Ok(AppendOutcome::Uncertain);
                };
                recover(state, path, candidate, generation, action)
            })
            .await
    }
}

fn recover(
    state: &mut State,
    path: &Path,
    candidate: PendingAppend,
    generation: u64,
    action: AppendRecovery,
) -> Result<AppendOutcome> {
    if let Some((saved_generation, outcome)) = *lock(&candidate.receipt)?
        && generation == saved_generation
    {
        return Ok(outcome);
    }
    if state.intent.is_none() {
        state.intent = read_proof(path)?;
    }
    let Some(proof) = state
        .intent
        .clone()
        .filter(|proof| proof.candidate == candidate)
    else {
        return Ok(AppendOutcome::Uncertain);
    };
    let history = path.join(disk::HISTORY);
    let outcome = if let Some(mut file) = disk::append_at(&history, false)? {
        let meta = file.metadata().map_err(disk::io)?;
        if disk::entry_id(&meta) != proof.inode || meta.len() < proof.offset {
            return Ok(AppendOutcome::Uncertain);
        }
        let length = meta.len() - proof.offset;
        let outcome = if length == 0 {
            AppendOutcome::RolledBack
        } else {
            let exact = length == proof.length && proof.matches(&mut file)?;
            match action {
                AppendRecovery::Confirm if exact => AppendOutcome::Committed,
                AppendRecovery::RollBack if exact || proof.matches_prefix(&mut file, length)? => {
                    file.set_len(proof.offset).map_err(disk::uncertain)?;
                    AppendOutcome::RolledBack
                }
                _ => return Ok(AppendOutcome::Uncertain),
            }
        };
        file.sync_all().map_err(disk::uncertain)?;
        if outcome == AppendOutcome::RolledBack {
            remove_first(path, &proof)?;
        }
        outcome
    } else if proof.first && proof.offset == 0 {
        AppendOutcome::RolledBack
    } else {
        return Ok(AppendOutcome::Uncertain);
    };
    clear_proof(path, proof.first)?;
    state.history_became_visible |= proof.first && outcome == AppendOutcome::Committed;
    state.intent = None;
    state.confirmed = None;
    state.lineage = None;
    *lock(&proof.candidate.receipt)? = Some((generation, outcome));
    *lock(&candidate.receipt)? = Some((generation, outcome));
    if let Some(ticket) = proof.ticket {
        ticket.store(outcome as u8, Ordering::Release);
    }
    Ok(outcome)
}

impl Proof {
    #[cfg(test)]
    fn new(candidate: PendingAppend, file: &mut File, bytes: &[u8]) -> Result<Self> {
        Self::with_payload(
            candidate,
            file,
            Arc::new(disk::EncodedHistory::for_test(bytes.to_vec())),
            false,
        )
    }

    fn with_payload(
        candidate: PendingAppend,
        file: &mut File,
        bytes: Arc<disk::EncodedHistory>,
        first: bool,
    ) -> Result<Self> {
        let meta = file.metadata().map_err(disk::io)?;
        let offset = meta.len();
        let separator = disk::needs_separator(file, offset)?;
        let mut hash = Sha256::new();
        if separator {
            hash.update(b"\n");
        }
        hash.update(&**bytes);
        Ok(Self {
            candidate,
            inode: disk::entry_id(&meta),
            offset,
            length: bytes.len() as u64 + u64::from(separator),
            digest: hash.finalize().into(),
            first: first && offset == 0,
            prefix: Some((bytes, separator)),
            ticket: None,
        })
    }

    fn matches_prefix(&self, file: &mut File, length: u64) -> Result<bool> {
        let Some((bytes, separator)) = &self.prefix else {
            return Ok(false);
        };
        if length >= self.length {
            return Ok(false);
        }
        file.seek(SeekFrom::Start(self.offset)).map_err(disk::io)?;
        let mut source = separator
            .then_some(b'\n')
            .into_iter()
            .chain(bytes.iter().copied());
        let mut remaining = file.take(length);
        let mut buffer = [0; 16 * 1024];
        while remaining.limit() != 0 {
            let n = remaining.read(&mut buffer).map_err(disk::io)?;
            if n == 0 || !buffer[..n].iter().copied().eq(source.by_ref().take(n)) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn matches(&self, file: &mut File) -> Result<bool> {
        file.seek(SeekFrom::Start(self.offset)).map_err(disk::io)?;
        let mut bytes = file.take(self.length);
        let mut buffer = [0; 16 * 1024];
        let mut hash = Sha256::new();
        loop {
            let count = bytes.read(&mut buffer).map_err(disk::io)?;
            if count == 0 {
                break;
            }
            hash.update(&buffer[..count]);
        }
        Ok(bytes.limit() == 0 && <[u8; 32]>::from(hash.finalize()) == self.digest)
    }
}

fn read_proof(path: &Path) -> Result<Option<Proof>> {
    let Some(file) = disk::regular(&path.join(INTENT), false).map_err(as_uncertain)? else {
        return Ok(None);
    };
    let mut raw = Vec::new();
    file.take(MAX_PROOF + 1)
        .read_to_end(&mut raw)
        .map_err(disk::uncertain)?;
    if raw.len() as u64 > MAX_PROOF {
        return Err(fenced("history append intent is oversized"));
    }
    let envelope: PersistedProof = serde_json::from_slice(&raw).map_err(|error| GatewayError {
        kind: ErrorKind::WriteUncertain,
        detail: "history append intent has no verifiable versioned evidence".into(),
        source: Some(error.into()),
    })?;
    if envelope.version != 1
        || <[u8; 32]>::from(Sha256::digest(envelope.proof.get())) != envelope.digest
    {
        return Err(fenced("history append intent integrity check failed"));
    }
    let proof: Proof = serde_json::from_str(envelope.proof.get())
        .map_err(|_| fenced("invalid history append evidence"))?;
    if (!proof.candidate.uuids.is_empty() && !valid_uuids(&proof.candidate.uuids))
        || (proof.first && proof.offset != 0)
        || proof.length == 0
        || proof.offset.checked_add(proof.length).is_none()
    {
        return Err(fenced(
            "history append intent has invalid candidate evidence",
        ));
    }
    Ok(Some(proof))
}

fn install_proof(path: &Path, proof: &Proof) -> Result<()> {
    let raw = serde_json::value::to_raw_value(proof)
        .map_err(|_| fenced("could not encode history append intent"))?;
    let envelope = PersistedProof {
        version: 1,
        digest: Sha256::digest(raw.get()).into(),
        proof: raw,
    };
    let bytes = serde_json::to_vec(&envelope)
        .map_err(|_| fenced("could not encode history append evidence"))?;
    disk::atomic(&path.join(INTENT), &bytes).map_err(as_uncertain)?;
    disk::sync_directory(path).map_err(as_uncertain)
}

pub(in crate::storage) fn check_cutback_append(path: &Path) -> anyhow::Result<()> {
    anyhow::ensure!(
        read_proof(path)?.is_none(),
        "history append proof requires settlement"
    );
    anyhow::ensure!(
        !first_marker(path)?,
        "first history append requires settlement"
    );
    Ok(())
}

fn first_marker(path: &Path) -> Result<bool> {
    let Some(file) = disk::regular(&path.join(FIRST), false).map_err(as_uncertain)? else {
        return Ok(false);
    };
    let mut bytes = Vec::new();
    file.take((FIRST_MARK.len() + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(disk::uncertain)?;
    if bytes != FIRST_MARK {
        return Err(fenced("invalid initial history marker"));
    }
    Ok(true)
}

pub(super) fn initial_hidden(path: &Path) -> Result<bool> {
    if !first_marker(path)? {
        return Ok(false);
    }
    if read_proof(path)?.is_some_and(|proof| proof.first) {
        return Ok(true);
    }
    Ok(disk::regular(&path.join(disk::HISTORY), false)?
        .map(|file| file.metadata().map(|info| info.len()).map_err(disk::io))
        .transpose()?
        .unwrap_or(0)
        == 0)
}

pub(super) fn open_history(path: &Path) -> Result<File> {
    let history = path.join(disk::HISTORY);
    if let Some(file) = disk::append_at(&history, false)? {
        return Ok(file);
    }
    create_initial(path)
}

pub(super) fn create_initial(path: &Path) -> Result<File> {
    let history = path.join(disk::HISTORY);
    if !first_marker(path)? {
        disk::atomic(&path.join(FIRST), FIRST_MARK).map_err(as_uncertain)?;
    }
    disk::sync_directory(path).map_err(as_uncertain)?;
    disk::append_at(&history, true)?.ok_or_else(|| fenced("new history file was not created"))
}

fn remove_first(path: &Path, proof: &Proof) -> Result<()> {
    if proof.first {
        let history = path.join(disk::HISTORY);
        if let Some(info) = disk::optional(fs::symlink_metadata(&history)).map_err(as_uncertain)? {
            if !info.is_file() || disk::entry_id(&info) != proof.inode || info.len() != 0 {
                return Err(fenced("initial history changed before rollback cleanup"));
            }
            fs::remove_file(history)
                .map_err(disk::io)
                .map_err(as_uncertain)?;
        }
    }
    Ok(())
}

fn clear_proof(path: &Path, first: bool) -> Result<()> {
    disk::optional(fs::remove_file(path.join(INTENT))).map_err(as_uncertain)?;
    disk::sync_directory(path).map_err(as_uncertain)?;
    if first {
        disk::optional(fs::remove_file(path.join(FIRST))).map_err(as_uncertain)?;
        disk::sync_directory(path).map_err(as_uncertain)?;
    }
    Ok(())
}

fn as_uncertain(error: GatewayError) -> GatewayError {
    GatewayError {
        kind: ErrorKind::WriteUncertain,
        detail: "history append intent could not be confirmed".into(),
        source: Some(error.into()),
    }
}

pub(super) fn fenced(detail: &str) -> GatewayError {
    GatewayError::new(ErrorKind::WriteUncertain, detail)
}

fn load_proof(state: &State, path: &Path) -> Result<Option<Proof>> {
    match &state.intent {
        Some(proof) => Ok(Some(proof.clone())),
        None => read_proof(path),
    }
}

pub(super) fn check_writable(state: &State, path: Option<&Path>) -> Result<()> {
    if state.intent.is_some() {
        return Err(fenced("history has an unresolved append intent"));
    }
    if let Some(path) = path
        && disk::optional(fs::symlink_metadata(path.join(INTENT)))
            .map_err(as_uncertain)?
            .is_some()
    {
        return Err(fenced("history has an unresolved append intent"));
    }
    Ok(())
}

pub(super) fn confirmed_limit(state: &State, path: &Path) -> Result<Option<u64>> {
    let Some(proof) = load_proof(state, path)? else {
        return Ok(None);
    };
    let Some(history) = disk::regular(&path.join(disk::HISTORY), false).map_err(as_uncertain)?
    else {
        if proof.first {
            return Ok(None);
        }
        return Err(fenced("history inode is missing during append recovery"));
    };
    let metadata = history.metadata().map_err(disk::uncertain)?;
    if disk::entry_id(&metadata) != proof.inode {
        return Err(fenced("history inode changed during append recovery"));
    }
    if metadata.len() < proof.offset {
        return Err(fenced(
            "history is shorter than its confirmed append boundary",
        ));
    }
    Ok(Some(proof.offset))
}

#[cfg(test)]
mod tests;
